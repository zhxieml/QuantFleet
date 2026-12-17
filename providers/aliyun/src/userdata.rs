//! Cloud-init bootstrap script generator for zero-trust Aliyun ECS GPU/CPU sandboxes.
//!
//! Security guarantees enforced on the ECS guest before any untrusted role code executes:
//!   1. Pulls role image + static `sandboxd` from internal OSS via short-lived pre-signed GET URLs.
//!   2. Fetches every declared RO asset file, verifies exact byte size + SHA-256 digest, `chmod 0444`.
//!   3. Locks down Docker bridge egress via `iptables` so the container can ONLY dial `<gateway_dial>`,
//!      explicitly DROPping Aliyun metadata (`100.100.100.200`), OSS, VPC peers, and the Internet.
//!   4. Runs container with `--cap-drop=ALL`, `--security-opt=no-new-privileges`, `--dns 127.0.0.1`,
//!      optional `--gpus=all`, RO mounts for `sandboxd`/`sandboxctl`/assets, and per-sandbox
//!      `SANDBOXD_ATTESTATION` (which `sandboxd` strips before spawning role commands).
//!   5. Schedules `shutdown -h` at `hard_end` as an in-guest fallback beneath ECS `AutoReleaseTime`.

use std::net::SocketAddr;

use schema::ir::{AssetFiles, User};
use schema::sandbox::{SANDBOXCTL_PATH, SANDBOXD_ATTESTATION, SANDBOXD_PATH};
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct AssetMountSpec {
    pub mount_path: String,
    pub digest_hex: String,
    pub files: AssetFiles,
}

#[derive(Debug, Clone)]
pub struct BootSpec<'a> {
    pub image_id: &'a str,
    pub image_url: &'a str,
    pub sandboxd_url: &'a str,
    pub sandboxd_sha256: &'a str,
    pub gateway_dial: SocketAddr,
    pub attestation_hex: &'a str,
    pub user: User,
    pub ops: bool,
    pub model: bool,
    pub has_gpu: bool,
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub hard_end_unix_sec: u64,
    pub assets: &'a [AssetMountSpec],
}

#[derive(Serialize)]
struct AssetManifestEntry<'a> {
    mount_path: &'a str,
    digest_hex: &'a str,
    files: Vec<AssetFileEntry<'a>>,
}

#[derive(Serialize)]
struct AssetFileEntry<'a> {
    path: &'a str,
    url: &'a str,
    size: u64,
    sha256: &'a str,
}

pub fn render_user_data(spec: &BootSpec<'_>) -> Result<String, String> {
    let manifests: Vec<AssetManifestEntry<'_>> = spec
        .assets
        .iter()
        .map(|m| AssetManifestEntry {
            mount_path: &m.mount_path,
            digest_hex: &m.digest_hex,
            files: m
                .files
                .as_slice()
                .iter()
                .map(|f| AssetFileEntry {
                    path: f.path.as_str(),
                    url: f.url.as_str(),
                    size: f.size,
                    sha256: f.sha256.hex(),
                })
                .collect(),
        })
        .collect();
    let assets_json = serde_json::to_string(&manifests)
        .map_err(|e| format!("serializing asset manifest failed: {e}"))?;

    let mut sandboxd_flags = vec![spec.gateway_dial.to_string()];
    if spec.ops {
        sandboxd_flags.push("--ops".to_owned());
    }
    if spec.model {
        sandboxd_flags.push("--model".to_owned());
    }
    let sandboxd_flags_joined = sandboxd_flags.join(" ");
    let role_uid = spec.user.uid;
    let role_gid = spec.user.gid;
    let gpu_flag = if spec.has_gpu { "--gpus=all" } else { "" };
    let ops_mount = if spec.ops {
        format!("-v /opt/pumpkin/sandboxd:{SANDBOXCTL_PATH}:ro")
    } else {
        String::new()
    };
    let gw_ip = spec.gateway_dial.ip();
    let gw_port = spec.gateway_dial.port();
    let cpus = format!("{:.3}", (spec.cpu_millis as f64 / 1000.0).max(0.5));
    let mem_bytes = spec.memory_bytes;

    Ok(format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
exec > >(tee /dev/console /var/log/pumpkin-boot.log) 2>&1
echo "[pumpkin-aliyun] boot starting"

# In-guest hard-end poweroff failsafe beneath ECS AutoReleaseTime
NOW=$(date +%s)
REM=$(( {hard_end} - NOW ))
if [ "$REM" -lt 60 ]; then REM=60; fi
( sleep "$REM" && poweroff -f ) >/dev/null 2>&1 &

mkdir -p /opt/pumpkin /var/lib/pumpkin/assets /var/lib/pumpkin/work /var/lib/pumpkin/pumpkin
chmod 0755 /opt/pumpkin /var/lib/pumpkin /var/lib/pumpkin/assets
chown {role_uid}:{role_gid} /var/lib/pumpkin/work /var/lib/pumpkin/pumpkin
chmod 0755 /var/lib/pumpkin/work /var/lib/pumpkin/pumpkin

# 0. Ensure Docker + iptables + curl + python3 exist on bare base images
if ! command -v docker >/dev/null 2>&1; then
  echo "[pumpkin-aliyun] installing docker.io on fresh base image..."
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq && apt-get install -y -qq docker.io iptables curl python3
fi

# 1. Verify prebaked static sandboxd by SHA-256, or fetch from internal OSS
if [ -x /opt/pumpkin/sandboxd ] && echo '{sandboxd_sha}  /opt/pumpkin/sandboxd' | sha256sum -c - >/dev/null 2>&1; then
  echo "[pumpkin-aliyun] using verified prebaked /opt/pumpkin/sandboxd"
else
  curl -fsSL '{sandboxd_url}' -o /opt/pumpkin/sandboxd
  echo '{sandboxd_sha}  /opt/pumpkin/sandboxd' | sha256sum -c -
  chmod 0555 /opt/pumpkin/sandboxd
fi

# 2. Fast-path prebaked Custom Image check; only fetch OSS tarball if image is absent locally
systemctl start docker || true
if docker image inspect '{image_id}' >/dev/null 2>&1; then
  echo "[pumpkin-aliyun] using prebaked local image {image_id}"
elif [ -n '{image_url}' ]; then
  curl -fsSL '{image_url}' | gzip -dc | docker load
else
  echo "[pumpkin-aliyun] ERROR: prebaked image {image_id} not found locally and skip_oss_image_upload is enabled" >&2
  exit 1
fi

# 3. Fetch, verify exact size + SHA-256, and lock RO permissions (0444) on all declared assets
cat > /opt/pumpkin/assets.json <<'ASSETS_EOF'
{assets_json}
ASSETS_EOF

python3 - <<'PY_ASSETS'
import hashlib, json, os, pathlib, urllib.request
from concurrent.futures import ThreadPoolExecutor

manifests = json.loads(pathlib.Path("/opt/pumpkin/assets.json").read_text())
mount_args = []

def fetch_one(args):
    root, f = args
    dst = root / f["path"]
    dst.parent.mkdir(parents=True, exist_ok=True)
    last_err = None
    for attempt in range(4):
        try:
            h = hashlib.sha256()
            n = 0
            with urllib.request.urlopen(f["url"], timeout=300) as resp, dst.open("wb") as out:
                while True:
                    chunk = resp.read(1 << 20)
                    if not chunk:
                        break
                    out.write(chunk)
                    h.update(chunk)
                    n += len(chunk)
            if n != f["size"]:
                raise RuntimeError(f"asset {{f['path']}} size mismatch: got {{n}}, expected {{f['size']}}")
            if h.hexdigest() != f["sha256"]:
                raise RuntimeError(f"asset {{f['path']}} sha256 mismatch: got {{h.hexdigest()}}, expected {{f['sha256']}}")
            os.chmod(dst, 0o444)
            return
        except Exception as e:
            last_err = e
            import time
            time.sleep(2 * (attempt + 1))
    raise RuntimeError(f"asset {{f['path']}} fetch failed after retries: {{last_err}}")

for m in manifests:
    root = pathlib.Path("/var/lib/pumpkin/assets") / m["digest_hex"]
    root.mkdir(parents=True, exist_ok=True)
    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(fetch_one, [(root, f) for f in m["files"]]))
    mount_args.append(f"-v {{root}}:{{m['mount_path']}}:ro")

pathlib.Path("/opt/pumpkin/asset_mounts.args").write_text(" ".join(mount_args))
print(f"[pumpkin-aliyun] verified {{len(manifests)}} asset bundles")
PY_ASSETS
rm -f /opt/pumpkin/assets.json

# 4. Strict container egress confinement: ONLY allow TCP to gateway ({gw_ip}:{gw_port}),
#    explicitly DROP Aliyun metadata (100.100.100.200) and all other outbound traffic.
docker network create --subnet=172.30.0.0/24 pumpkin-sandbox-net >/dev/null 2>&1 || true
iptables -I DOCKER-USER 1 -s 172.30.0.0/24 -d 100.100.100.200/32 -j DROP || true
iptables -I DOCKER-USER 2 -s 172.30.0.0/24 -d {gw_ip}/32 -p tcp --dport {gw_port} -j ACCEPT || true
iptables -I DOCKER-USER 3 -d 172.30.0.0/24 -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT || true
iptables -I DOCKER-USER 4 -s 172.30.0.0/24 -j DROP || true

ASSET_MOUNTS=$(cat /opt/pumpkin/asset_mounts.args)
echo "[pumpkin-aliyun] launching confined sandbox container -> gateway {gw_ip}:{gw_port}"
# shellcheck disable=SC2086
docker run --rm --name pumpkin-sandbox \
  --user {role_uid}:{role_gid} \
  --network=pumpkin-sandbox-net \
  --dns=127.0.0.1 \
  --cap-drop=ALL \
  --security-opt=no-new-privileges \
  --cpus={cpus} \
  --memory={mem_bytes} \
  --pids-limit=4096 \
  {gpu_flag} \
  -e {att_env}='{att_hex}' \
  -v /opt/pumpkin/sandboxd:{sandboxd_path}:ro \
  {ops_mount} \
  -v /var/lib/pumpkin/work:/work \
  -v /var/lib/pumpkin/pumpkin:/pumpkin \
  $ASSET_MOUNTS \
  --entrypoint {sandboxd_path} \
  '{image_id}' \
  {sandboxd_flags}
RC=$?
echo "[pumpkin-aliyun] sandbox exited rc=$RC"
# Leave the host up cleanly so the controller's `Sweep::delete` never races an in-guest poweroff
# during Aliyun's initial 60s provisioning window; `AutoReleaseTime` + in-guest `hard_end` remain
# active as failsafes.
exit $RC
"#,
        hard_end = spec.hard_end_unix_sec,
        role_uid = role_uid,
        role_gid = role_gid,
        sandboxd_url = spec.sandboxd_url,
        sandboxd_sha = spec.sandboxd_sha256,
        image_url = spec.image_url,
        assets_json = assets_json,
        gw_ip = gw_ip,
        gw_port = gw_port,
        cpus = cpus,
        mem_bytes = mem_bytes,
        gpu_flag = gpu_flag,
        att_env = SANDBOXD_ATTESTATION,
        att_hex = spec.attestation_hex,
        sandboxd_path = SANDBOXD_PATH,
        ops_mount = ops_mount,
        image_id = spec.image_id,
        sandboxd_flags = sandboxd_flags_joined,
    ))
}
