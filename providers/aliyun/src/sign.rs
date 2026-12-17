//! Aliyun credentials loading, ECS V2 RPC HMAC-SHA1 signing, and OSS V1 URL pre-signing.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ring::hmac;
use serde::Deserialize;

/// AccessKey pair kept strictly on the controller host (never sent to sandboxes).
#[derive(Clone)]
pub struct Credentials {
    pub access_key_id: String,
    access_key_secret: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("access_key_secret", &"<redacted>")
            .finish()
    }
}

#[derive(Deserialize)]
struct TomlCredentials {
    access_key_id: String,
    access_key_secret: String,
}

#[derive(Deserialize)]
struct AliyunCliConfig {
    current: String,
    profiles: Vec<AliyunCliProfile>,
}

#[derive(Deserialize)]
struct AliyunCliProfile {
    name: String,
    access_key_id: Option<String>,
    access_key_secret: Option<String>,
}

impl Credentials {
    pub fn new(access_key_id: String, access_key_secret: String) -> Result<Self, String> {
        let id = access_key_id.trim().to_owned();
        let secret = access_key_secret.trim().to_owned();
        if id.is_empty() || secret.is_empty() {
            return Err("Aliyun credentials must contain non-empty access_key_id and access_key_secret".to_owned());
        }
        Ok(Self {
            access_key_id: id,
            access_key_secret: secret,
        })
    }

    /// Loads credentials from an explicit TOML/JSON file, env vars (`ALIYUN_ACCESS_KEY_ID` /
    /// `ALIYUN_ACCESS_KEY_SECRET`), or the active profile in `~/.aliyun/config.json`.
    pub fn load(credentials_file: Option<&Path>) -> Result<Self, String> {
        if let Some(path) = credentials_file {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("reading Aliyun credentials {} failed: {e}", path.display()))?;
            if let Ok(parsed) = toml::from_str::<TomlCredentials>(&text) {
                return Self::new(parsed.access_key_id, parsed.access_key_secret);
            }
            if let Ok(parsed) = serde_json::from_str::<TomlCredentials>(&text) {
                return Self::new(parsed.access_key_id, parsed.access_key_secret);
            }
            return Err(format!(
                "parsing Aliyun credentials {} failed: expected TOML or JSON with `access_key_id` and `access_key_secret`",
                path.display()
            ));
        }

        if let (Ok(id), Ok(secret)) = (
            std::env::var("ALIYUN_ACCESS_KEY_ID"),
            std::env::var("ALIYUN_ACCESS_KEY_SECRET"),
        ) && !id.trim().is_empty()
            && !secret.trim().is_empty()
        {
            return Self::new(id, secret);
        }

        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "HOME is unset and no Aliyun credentials_file or env vars were provided".to_owned())?;
        let cli_cfg = home.join(".aliyun").join("config.json");
        let text = fs::read_to_string(&cli_cfg).map_err(|e| {
            format!(
                "reading {} failed ({e}): set `credentials_file` or ALIYUN_ACCESS_KEY_ID/ALIYUN_ACCESS_KEY_SECRET",
                cli_cfg.display()
            )
        })?;
        let parsed: AliyunCliConfig = serde_json::from_str(&text)
            .map_err(|e| format!("parsing {} failed: {e}", cli_cfg.display()))?;
        let profile = parsed
            .profiles
            .into_iter()
            .find(|p| p.name == parsed.current)
            .ok_or_else(|| format!("active profile `{}` not found in {}", parsed.current, cli_cfg.display()))?;
        let id = profile.access_key_id.unwrap_or_default();
        let secret = profile.access_key_secret.unwrap_or_default();
        Self::new(id, secret)
    }

    pub fn access_key_secret(&self) -> &str {
        &self.access_key_secret
    }
}

/// RFC 3986 percent-encoding required by Aliyun RPC Signature 1.0 (`~` unencoded, space as `%20`).
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for &b in input.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(hex_upper(b >> 4));
            out.push(hex_upper(b & 0x0f));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        10..=15 => char::from(b'A' + (nibble - 10)),
        _ => unreachable!(),
    }
}

/// Signs an Aliyun ECS V2 RPC query parameter map and returns the full URL-encoded query string
/// including `Signature=...`.
pub fn sign_rpc_query(
    creds: &Credentials,
    method: &str,
    params: &BTreeMap<String, String>,
) -> String {
    let mut pairs = Vec::with_capacity(params.len());
    for (k, v) in params {
        pairs.push(format!("{}={}", percent_encode(k), percent_encode(v)));
    }
    let canonical_query = pairs.join("&");
    let string_to_sign = format!(
        "{}&%2F&{}",
        method.to_ascii_uppercase(),
        percent_encode(&canonical_query)
    );
    let key_bytes = format!("{}&", creds.access_key_secret());
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key_bytes.as_bytes());
    let sig = B64.encode(hmac::sign(&key, string_to_sign.as_bytes()).as_ref());
    format!("{canonical_query}&Signature={}", percent_encode(&sig))
}

/// Generates an Aliyun OSS V1 pre-signed URL (`GET`, `PUT`, or `HEAD`).
pub fn sign_oss_url(
    creds: &Credentials,
    scheme: &str,
    bucket: &str,
    endpoint_host: &str,
    object_key: &str,
    method: &str,
    expires_unix_sec: u64,
    content_type: &str,
) -> String {
    let clean_key = object_key.trim_start_matches('/');
    let canonical_resource = format!("/{bucket}/{clean_key}");
    let string_to_sign = format!(
        "{}\n\n{content_type}\n{expires_unix_sec}\n{canonical_resource}",
        method.to_ascii_uppercase()
    );
    let key = hmac::Key::new(
        hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        creds.access_key_secret().as_bytes(),
    );
    let sig = B64.encode(hmac::sign(&key, string_to_sign.as_bytes()).as_ref());
    let encoded_key: String = clean_key
        .split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/");
    format!(
        "{scheme}://{bucket}.{endpoint_host}/{encoded_key}?OSSAccessKeyId={}&Expires={expires_unix_sec}&Signature={}",
        percent_encode(&creds.access_key_id),
        percent_encode(&sig)
    )
}

/// Generates `n` cryptographically random bytes encoded as lowercase hex.
pub fn random_hex(n_bytes: usize) -> Result<String, String> {
    let rng = ring::rand::SystemRandom::new();
    let mut buf = vec![0u8; n_bytes];
    ring::rand::SecureRandom::fill(&rng, &mut buf)
        .map_err(|_| "generating random bytes via SystemRandom failed".to_owned())?;
    let mut out = String::with_capacity(n_bytes * 2);
    for b in buf {
        out.push(hex_lower(b >> 4));
        out.push(hex_lower(b & 0x0f));
    }
    Ok(out)
}

fn hex_lower(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        10..=15 => char::from(b'a' + (nibble - 10)),
        _ => unreachable!(),
    }
}
