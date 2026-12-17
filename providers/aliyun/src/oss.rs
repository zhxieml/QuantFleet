//! Content-addressed Docker image & `sandboxd` artifact publishing to Aliyun OSS.
//!
//! Controller uploads once (skipping when `HEAD` finds the digest already stored in OSS);
//! ECS GPU sandboxes pull over Aliyun internal OSS (`oss-<region>-internal.aliyuncs.com`)
//! using short-lived pre-signed GET URLs — zero AccessKey credentials ever touch the GPU host.

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};
use ureq::tls::{RootCerts, TlsConfig};

use crate::sign::{Credentials, sign_oss_url};

const HEAD_TIMEOUT: Duration = Duration::from_secs(20);
const PUT_TIMEOUT: Duration = Duration::from_secs(1800);

#[derive(Debug, Clone)]
pub struct OssPublisher {
    bucket: String,
    upload_endpoint: String,
    internal_endpoint: String,
    prefix: String,
    creds: Credentials,
    agent: ureq::Agent,
}

impl OssPublisher {
    pub fn new(
        region: &str,
        bucket: String,
        upload_endpoint: Option<String>,
        internal_endpoint: Option<String>,
        prefix: String,
        creds: Credentials,
    ) -> Self {
        let up = upload_endpoint.unwrap_or_else(|| format!("oss-{region}.aliyuncs.com"));
        let internal =
            internal_endpoint.unwrap_or_else(|| format!("oss-{region}-internal.aliyuncs.com"));
        let agent = ureq::Agent::config_builder()
            .tls_config(TlsConfig::builder().root_certs(RootCerts::WebPki).build())
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            bucket,
            upload_endpoint: up,
            internal_endpoint: internal,
            prefix: prefix.trim_matches('/').to_owned(),
            creds,
            agent,
        }
    }

    pub fn object_key(&self, kind: &str, name: &str) -> String {
        if self.prefix.is_empty() {
            format!("{kind}/{name}")
        } else {
            format!("{}/{kind}/{name}", self.prefix)
        }
    }

    pub fn exists(&self, object_key: &str) -> Result<bool, String> {
        let exp = now_unix() + 300;
        let url = sign_oss_url(
            &self.creds,
            "https",
            &self.bucket,
            &self.upload_endpoint,
            object_key,
            "HEAD",
            exp,
            "",
        );
        let resp = self
            .agent
            .head(&url)
            .config()
            .timeout_global(Some(HEAD_TIMEOUT))
            .build()
            .call()
            .map_err(|e| format!("OSS HEAD `{object_key}` failed: {e}"))?;
        let code = resp.status().as_u16();
        if code == 200 {
            Ok(true)
        } else if code == 404 {
            Ok(false)
        } else {
            Err(format!("OSS HEAD `{object_key}` returned unexpected HTTP {code}"))
        }
    }

    pub fn upload_file(&self, object_key: &str, local_path: &Path) -> Result<(), String> {
        let exp = now_unix() + 3600;
        let url = sign_oss_url(
            &self.creds,
            "https",
            &self.bucket,
            &self.upload_endpoint,
            object_key,
            "PUT",
            exp,
            "application/octet-stream",
        );
        let file = File::open(local_path)
            .map_err(|e| format!("opening {} for OSS upload failed: {e}", local_path.display()))?;
        let file_len = file
            .metadata()
            .map_err(|e| format!("stating {} for OSS upload failed: {e}", local_path.display()))?
            .len();
        let mut resp = self
            .agent
            .put(&url)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", &file_len.to_string())
            .config()
            .timeout_global(Some(PUT_TIMEOUT))
            .build()
            .send(file)
            .map_err(|e| format!("OSS PUT `{object_key}` failed: {e}"))?;
        let code = resp.status().as_u16();
        if !(200..300).contains(&code) {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(format!("OSS PUT `{object_key}` failed (HTTP {code}): {body}"));
        }
        Ok(())
    }

    pub fn upload_bytes(&self, object_key: &str, bytes: &[u8]) -> Result<(), String> {
        let exp = now_unix() + 3600;
        let url = sign_oss_url(
            &self.creds,
            "https",
            &self.bucket,
            &self.upload_endpoint,
            object_key,
            "PUT",
            exp,
            "application/octet-stream",
        );
        let mut resp = self
            .agent
            .put(&url)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", &bytes.len().to_string())
            .config()
            .timeout_global(Some(HEAD_TIMEOUT))
            .build()
            .send(bytes)
            .map_err(|e| format!("OSS PUT `{object_key}` failed: {e}"))?;
        let code = resp.status().as_u16();
        if !(200..300).contains(&code) {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(format!("OSS PUT `{object_key}` failed (HTTP {code}): {body}"));
        }
        Ok(())
    }

    /// Generates an internal-endpoint pre-signed GET URL for the ECS instance to pull from OSS.
    pub fn sign_internal_get(&self, object_key: &str, ttl_secs: u64) -> String {
        let exp = now_unix() + ttl_secs;
        sign_oss_url(
            &self.creds,
            "https",
            &self.bucket,
            &self.internal_endpoint,
            object_key,
            "GET",
            exp,
            "",
        )
    }

    /// Saves a local Docker image to a gzipped tarball and uploads it once under its content digest.
    pub fn publish_docker_image(
        &self,
        docker_context: &str,
        image_id: &str,
        scratch_dir: &Path,
    ) -> Result<String, String> {
        let digest_hex = image_id.strip_prefix("sha256:").unwrap_or(image_id);
        let key = self.object_key("images", &format!("{digest_hex}.tar.gz"));
        if self.exists(&key)? {
            return Ok(key);
        }
        fs::create_dir_all(scratch_dir)
            .map_err(|e| format!("creating {} failed: {e}", scratch_dir.display()))?;
        let tar_path = scratch_dir.join(format!("{digest_hex}.tar.gz"));

        let mut save = Command::new("docker")
            .args(["--context", docker_context, "save", image_id])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawning `docker save {image_id}` failed: {e}"))?;
        let save_stdout = save
            .stdout
            .take()
            .ok_or_else(|| "docker save had no stdout".to_owned())?;

        let out_file = File::create(&tar_path)
            .map_err(|e| format!("creating {} failed: {e}", tar_path.display()))?;
        let gz_status = Command::new("gzip")
            .arg("-1")
            .stdin(Stdio::from(save_stdout))
            .stdout(Stdio::from(out_file))
            .status()
            .map_err(|e| format!("running gzip for docker image failed: {e}"))?;
        let save_out = save
            .wait_with_output()
            .map_err(|e| format!("waiting on docker save failed: {e}"))?;
        if !save_out.status.success() || !gz_status.success() {
            let _ = fs::remove_file(&tar_path);
            return Err(format!(
                "`docker save | gzip` failed for {image_id}: {}",
                String::from_utf8_lossy(&save_out.stderr)
            ));
        }

        let res = self.upload_file(&key, &tar_path);
        let _ = fs::remove_file(&tar_path);
        res?;
        Ok(key)
    }

    /// Uploads the static `sandboxd` binary once under its SHA-256 digest.
    pub fn publish_sandboxd_file(&self, path: &Path) -> Result<(String, String), String> {
        let sha = sha256_file(path)?;
        let key = self.object_key("sandboxd", &sha);
        if !self.exists(&key)? {
            self.upload_file(&key, path)?;
        }
        Ok((key, sha))
    }
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("opening {} failed: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("reading {} failed: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let digest = h.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
