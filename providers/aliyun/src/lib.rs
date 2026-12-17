//! The Aliyun ECS provider: runs each QuantFleet sandbox in an isolated Docker container on a
//! dedicated Aliyun ECS GPU/CPU instance with native `AutoReleaseTime`, OSS content-addressed
//! image/sandboxd delivery, SHA-256 verified read-only asset mounts, and per-sandbox attestation.
//!
//! Enables physically splitting lightweight CPU agent hosts (e.g., `ap-southeast-1`) from
//! on-demand / Spot GPU workers (e.g., `cn-shanghai`) under one QuantFleet control plane.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use engine::{Engine, Platform};
use provider::{
    Admits, Assets, Console, Create, Created, Creator, HeldAsset, ImageRef, Listed, Meeting,
    Provider, PublishError, PublishedAsset, Ready, Reservation, Role, RunTag, SandboxId,
    SandboxdRef, Sweep, Undeleted,
};
use schema::ir::{self, AssetFiles, AssetPath, CpuFlag, CpuModel, Gpu, GpuModel, Image, Name};
use schema::sandbox::{Attestation, PrivateDial};
use schema::workflow::{Class, Offers, UsdPerHour};
use serde::Deserialize;
use serde_json::json;

use crate::budget::{BudgetLedger, ClassRate, now_unix};
use crate::ecs::{EcsClient, LaunchSpec, RUN_TAG_KEY};
use crate::oss::OssPublisher;
use crate::sign::{Credentials, random_hex};
use crate::userdata::{AssetMountSpec, BootSpec, render_user_data};

pub mod budget;
pub mod ecs;
pub mod oss;
pub mod sign;
pub mod userdata;

const STARTUP_SECONDS: NonZeroU64 = NonZeroU64::new(600).unwrap();
const MILLIS_PER_CPU: NonZeroU64 = NonZeroU64::new(ir::MILLIS_PER_CPU).unwrap();
const MIB: NonZeroU64 = NonZeroU64::new(1 << 20).unwrap();
const AUTO_RELEASE_GRACE_SECS: u64 = 300;
const BOOT_POLL_INTERVAL: Duration = Duration::from_secs(3);
const DELETE_POLL_INTERVAL: Duration = Duration::from_secs(3);
const DELETE_TIMEOUT: Duration = Duration::from_secs(120);
const READ_ONLY_TMP: &str = "/tmp";

#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    /// Aliyun region ID, e.g. `cn-shanghai` or `ap-southeast-1`.
    pub region: String,
    /// Availability zone ID, e.g. `cn-shanghai-m`.
    pub zone: String,
    /// VSwitch ID inside the target zone.
    pub vswitch_id: String,
    /// Security group ID applied to every launched sandbox ECS.
    pub security_group_id: String,
    /// Base OS / GPU driver image ID, e.g. `ubuntu_24_04_x64_100G_with_gpu_driver_and_cuda_...`.
    pub image_id: String,
    /// Private Aliyun OSS bucket in `region` used for cached images & `sandboxd`.
    pub oss_bucket: String,
    /// Optional OSS key prefix (defaults to `qf_aliyun`).
    #[serde(default = "default_oss_prefix")]
    pub oss_prefix: String,
    /// Optional override for controller-side OSS upload endpoint (`oss-<region>.aliyuncs.com`).
    pub oss_upload_endpoint: Option<String>,
    /// Optional override for guest-side OSS internal endpoint (`oss-<region>-internal.aliyuncs.com`).
    pub oss_internal_endpoint: Option<String>,
    /// Optional override for ECS API endpoint (useful for VPC endpoints or local mock testing).
    pub ecs_endpoint: Option<String>,
    /// Optional path to TOML/JSON credentials file (`access_key_id`, `access_key_secret`).
    /// If omitted, loads from `ALIYUN_ACCESS_KEY_ID`/`ALIYUN_ACCESS_KEY_SECRET` or `~/.aliyun/config.json`.
    pub credentials_file: Option<PathBuf>,
    /// Optional address ECS sandboxes dial to reach this controller's `[gateway].private` listener
    /// (e.g. controller public EIP or WireGuard IP when controller and ECS are in different regions).
    /// If omitted, sandboxes dial `PrivateDial::gateway` directly.
    pub gateway_dial: Option<SocketAddr>,
    /// Whether launched ECS instances receive a PayByTraffic public IPv4 (default `true`).
    #[serde(default = "default_true")]
    pub assign_public_ip: bool,
    /// Outbound public bandwidth cap in Mbps when `assign_public_ip = true` (default `100`).
    #[serde(default = "default_bw")]
    pub internet_max_bandwidth_out: u32,
    /// System disk category (default `cloud_essd`).
    #[serde(default = "default_disk_category")]
    pub system_disk_category: String,
    /// System disk size in GiB (default `120`).
    #[serde(default = "default_disk_size")]
    pub system_disk_size_gib: u32,
    /// Optional hard RMB (`CNY`) budget ceiling enforced by this control plane BEFORE signing
    /// any `RunInstances` call. If exceeded, launches fail fast with cheaper class suggestions.
    pub budget_cny: Option<f64>,
    /// Optional path to write the live JSON budget ledger (defaults to `<scratch_dir>/budget_ledger.json`).
    pub budget_ledger_file: Option<PathBuf>,
    /// Conservative minimum billed seconds per ECS launch (default `60`).
    #[serde(default = "default_min_bill_seconds")]
    pub min_bill_seconds: u64,
    /// When `true`, `publish_image` skips `docker save` + cross-region OSS tarball upload
    /// (for prebaked Custom Images that already contain the role's Docker images locally).
    #[serde(default)]
    pub skip_oss_image_upload: bool,
    /// Sandbox classes offered by this Aliyun provider.
    pub classes: BTreeMap<Name, InstanceClass>,
}

fn default_min_bill_seconds() -> u64 {
    60
}

fn default_oss_prefix() -> String {
    "qf_aliyun".to_owned()
}
fn default_true() -> bool {
    true
}
fn default_bw() -> u32 {
    100
}
fn default_disk_category() -> String {
    "cloud_essd".to_owned()
}
fn default_disk_size() -> u32 {
    120
}
fn default_spot() -> String {
    "SpotAsPriceGo".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
pub struct InstanceClass {
    /// Aliyun ECS instance type, e.g. `ecs.gn7i-c8g1.2xlarge` or `ecs.e-c1m2.xlarge`.
    pub instance_type: String,
    /// `SpotAsPriceGo` (Spot) or `NoSpot` (PayAsYouGo On-Demand).
    #[serde(default = "default_spot")]
    pub spot_strategy: String,
    /// Optional per-class custom prebaked ECS image ID (e.g., `m-uf6...` with preloaded CUDA/PyTorch
    /// Docker image + `sandboxd`), overriding provider-level `image_id` for ~25s cold starts.
    pub prebaked_image_id: Option<String>,
    /// Optional local Docker image tag already baked inside `prebaked_image_id` (e.g. `qf_prewarm_gpu:latest`).
    /// When set, the remote ECS launches this exact prebaked Docker tag directly without uploading
    /// a 10 GB tarball across regions from Singapore!
    pub prebaked_docker_image: Option<String>,
    /// Indicative RMB (`CNY`) hourly price used by the control plane's hard `budget_cny` gate.
    pub cny_per_hour: Option<f64>,
    pub vcpus: NonZeroU64,
    pub memory_mib: NonZeroU64,
    pub gpu_model: Option<GpuModel>,
    pub gpu_count: Option<NonZeroU32>,
    #[serde(default)]
    pub cpu_features: BTreeSet<CpuFlag>,
    pub cpu_model: Option<CpuModel>,
    pub startup_seconds: Option<NonZeroU64>,
    pub usd_per_hour: Option<UsdPerHour>,
}

impl InstanceClass {
    fn to_class(&self) -> Result<Class, String> {
        let cpu_millis = NonZeroU64::new(self.vcpus.get().saturating_mul(MILLIS_PER_CPU.get()))
            .ok_or_else(|| "vcpus overflowed cpu_millis".to_owned())?;
        let memory_bytes = NonZeroU64::new(self.memory_mib.get().saturating_mul(MIB.get()))
            .ok_or_else(|| "memory_mib overflowed memory_bytes".to_owned())?;
        let gpu = match (&self.gpu_model, self.gpu_count) {
            (Some(model), count) => Some(Gpu {
                count: count.unwrap_or(NonZeroU32::MIN),
                model: model.clone(),
            }),
            (None, Some(_)) => {
                return Err(format!(
                    "instance class `{}` sets `gpu_count` without `gpu_model`",
                    self.instance_type
                ));
            }
            (None, None) => None,
        };
        let usd_per_hour = match (self.usd_per_hour, self.cny_per_hour) {
            (Some(usd), _) => Some(usd),
            (None, Some(cny)) => {
                if !cny.is_finite() || cny < 0.0 {
                    return Err(format!(
                        "invalid `cny_per_hour` ({cny}) on class `{}`",
                        self.instance_type
                    ));
                }
                Some(UsdPerHour::try_from(cny / 7.25)?)
            }
            (None, None) => None,
        };
        Ok(Class {
            offers: Offers {
                cpu_millis,
                memory_bytes,
                gpu,
                cpu_features: self.cpu_features.clone(),
                cpu_model: self.cpu_model.clone(),
                companions: false,
                assets: true,
            },
            startup_seconds: self.startup_seconds.unwrap_or(STARTUP_SECONDS),
            usd_per_hour,
        })
    }
}

impl Settings {
    pub fn classes(&self) -> Result<BTreeMap<Name, Class>, String> {
        let mut out = BTreeMap::new();
        for (name, ic) in &self.classes {
            out.insert(name.clone(), ic.to_class()?);
        }
        Ok(out)
    }
}

/// Sweep-only handle used by `pumpkin reap` without needing a local Docker engine.
#[derive(Debug)]
pub struct Reached {
    ecs: EcsClient,
}

impl Sweep for Reached {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        sweep_delete(&self.ecs, run, ids)
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        sweep_list(&self.ecs, run)
    }
}

/// Connected Aliyun ECS provider capable of publishing images/assets and creating GPU/CPU sandboxes.
pub struct Aliyun<'e> {
    settings: Settings,
    ready: Ready,
    ecs: EcsClient,
    oss: OssPublisher,
    engine: &'e Engine,
    scratch_dir: PathBuf,
    /// In-memory map of published asset digest hex -> verified `AssetFiles` list.
    published_assets: Mutex<BTreeMap<String, AssetFiles>>,
    /// In-memory map of published `ImageRef` -> `(image_id, oss_object_key)`.
    published_images: Mutex<BTreeMap<String, (String, String)>>,
    /// In-memory map of published `SandboxdRef` -> `(oss_object_key, sha256_hex)`.
    published_sandboxd: Mutex<BTreeMap<String, (String, String)>>,
    /// Hard RMB budget ledger & pre-launch gate.
    budget: Mutex<BudgetLedger>,
}

impl<'e> Aliyun<'e> {
    pub fn connect(
        settings: &Settings,
        engine: &'e Engine,
        scratch_dir: &Path,
    ) -> Result<Self, String> {
        let creds = Credentials::load(settings.credentials_file.as_deref())?;
        let classes = settings.classes()?;
        let ecs = EcsClient::new(
            settings.region.clone(),
            settings.ecs_endpoint.clone(),
            creds.clone(),
        );
        let oss = OssPublisher::new(
            &settings.region,
            settings.oss_bucket.clone(),
            settings.oss_upload_endpoint.clone(),
            settings.oss_internal_endpoint.clone(),
            settings.oss_prefix.clone(),
            creds,
        );
        let class_rates: Vec<ClassRate> = settings
            .classes
            .iter()
            .map(|(name, ic)| {
                let cny = ic
                    .cny_per_hour
                    .or_else(|| ic.usd_per_hour.map(|u| f64::from(u) * 7.25))
                    .unwrap_or(0.0);
                if !cny.is_finite() || cny < 0.0 {
                    return Err(format!(
                        "invalid `cny_per_hour` ({cny}) on Aliyun class `{name}`"
                    ));
                }
                Ok(ClassRate {
                    class_name: name.as_str().to_owned(),
                    instance_type: ic.instance_type.clone(),
                    spot_strategy: ic.spot_strategy.clone(),
                    cny_per_hour: cny,
                    vcpus: ic.vcpus.get(),
                    memory_mib: ic.memory_mib.get(),
                    has_gpu: ic.gpu_model.is_some(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let ledger_path = settings
            .budget_ledger_file
            .clone()
            .unwrap_or_else(|| scratch_dir.join("budget_ledger.json"));
        let budget = BudgetLedger::new(
            settings.budget_cny,
            settings.min_bill_seconds,
            ledger_path.clone(),
            class_rates,
        )?;
        let ready = Ready {
            report: json!({
                "kind": "aliyun",
                "region": settings.region,
                "zone": settings.zone,
                "oss_bucket": settings.oss_bucket,
                "budget_cny": settings.budget_cny,
                "budget_ledger": ledger_path.display().to_string(),
            }),
            classes,
        };
        Ok(Self {
            settings: settings.clone(),
            ready,
            ecs,
            oss,
            engine,
            scratch_dir: scratch_dir.to_owned(),
            published_assets: Mutex::new(BTreeMap::new()),
            published_images: Mutex::new(BTreeMap::new()),
            published_sandboxd: Mutex::new(BTreeMap::new()),
            budget: Mutex::new(budget),
        })
    }

    pub fn reach(settings: &Settings) -> Result<Reached, String> {
        let creds = Credentials::load(settings.credentials_file.as_deref())?;
        let ecs = EcsClient::new(
            settings.region.clone(),
            settings.ecs_endpoint.clone(),
            creds,
        );
        Ok(Reached { ecs })
    }
}

fn sweep_list(ecs: &EcsClient, run: &RunTag) -> Result<Vec<Listed>, String> {
    let insts = ecs.describe_by_run(run.as_str())?;
    let mut out = Vec::with_capacity(insts.len());
    for inst in insts {
        if inst.tags.get(RUN_TAG_KEY).map(String::as_str) != Some(run.as_str()) {
            continue;
        }
        let ended = inst.is_ended();
        let id = SandboxId::from(inst.instance_id);
        out.push(Listed { id, ended });
    }
    Ok(out)
}

fn sweep_delete(ecs: &EcsClient, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
    let mut failed: Vec<(SandboxId, String)> = Vec::new();
    for id in ids {
        match delete_one(ecs, run, id) {
            Ok(()) => {}
            Err(why) => failed.push((id.clone(), why)),
        }
    }
    Undeleted::of(failed)
}

fn delete_one(ecs: &EcsClient, run: &RunTag, id: &SandboxId) -> Result<(), String> {
    let Some(inst) = ecs.describe_by_id(id.as_str())? else {
        // Already deleted counts as deleted per `Sweep::delete`.
        return Ok(());
    };
    if inst.tags.get(RUN_TAG_KEY).map(String::as_str) != Some(run.as_str()) {
        return Err(format!(
            "refusing to delete ECS instance `{}`: missing matching tag `{RUN_TAG_KEY}={}`",
            id.as_str(),
            run.as_str()
        ));
    }
    let deadline = SystemTime::now() + DELETE_TIMEOUT;
    loop {
        match ecs.delete_instance(id.as_str()) {
            Ok(()) => break,
            Err(err) if err.contains("InvalidInstanceId.NotFound") => return Ok(()),
            Err(err)
                if err.contains("IncorrectInstanceStatus")
                    || err.contains("OperationConflict")
                    || err.contains("InstanceStatusNotSupport") =>
            {
                if SystemTime::now() >= deadline {
                    return Err(format!(
                        "ECS instance `{}` remained in transient status after {}s: {err}",
                        id.as_str(),
                        DELETE_TIMEOUT.as_secs()
                    ));
                }
                thread::sleep(DELETE_POLL_INTERVAL);
            }
            Err(err) => return Err(err),
        }
    }
    loop {
        match ecs.describe_by_id(id.as_str()) {
            Ok(None) => return Ok(()),
            Ok(Some(_)) => {
                if SystemTime::now() >= deadline {
                    return Err(format!(
                        "ECS instance `{}` still present after {}s following DeleteInstance",
                        id.as_str(),
                        DELETE_TIMEOUT.as_secs()
                    ));
                }
                thread::sleep(DELETE_POLL_INTERVAL);
            }
            Err(err) if err.contains("InvalidInstanceId.NotFound") => return Ok(()),
            Err(err) => return Err(err),
        }
    }
}

impl Sweep for Aliyun<'_> {
    fn delete(&self, run: &RunTag, ids: &[SandboxId]) -> Result<(), Undeleted> {
        let res = sweep_delete(&self.ecs, run, ids);
        let now = now_unix();
        if let Ok(mut guard) = self.budget.lock() {
            for id in ids {
                let failed = res.as_ref().err().and_then(|u| u.why(id)).is_some();
                if !failed {
                    guard.record_stopped(id.as_str(), now);
                }
            }
        }
        res
    }

    fn list(&self, run: &RunTag) -> Result<Vec<Listed>, String> {
        sweep_list(&self.ecs, run)
    }
}

impl Assets for Aliyun<'_> {
    fn holds(&self, path: &AssetPath) -> Result<(), String> {
        if path.as_str() == READ_ONLY_TMP {
            return Err(format!(
                "sandboxes keep `{READ_ONLY_TMP}` writable: place read-only assets at another path"
            ));
        }
        Ok(())
    }

    fn publish_asset(
        &self,
        _run: &RunTag,
        digest: &provider::AssetDigest,
        files: &AssetFiles,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<PublishedAsset, PublishError> {
        if interrupted() {
            return Err(PublishError::Interrupted);
        }
        let hex = digest.hex().to_owned();
        let mut guard = self
            .published_assets
            .lock()
            .map_err(|_| PublishError::Failed("asset map lock poisoned".to_owned()))?;
        let fetched = !guard.contains_key(&hex);
        guard.insert(hex.clone(), files.clone());
        Ok(PublishedAsset {
            reference: provider::AssetRef::from(hex),
            fetched,
        })
    }
}

impl Provider for Aliyun<'_> {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    fn reserve(&self, _run: &RunTag, _phases: &[Vec<Role>]) -> Result<Reservation, String> {
        // Each Aliyun ECS sandbox gets a dedicated cloud VM of its own.
        Ok(Reservation::new(()))
    }

    fn publish_image(
        &self,
        image: &Image,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError> {
        if interrupted() {
            return Err(PublishError::Interrupted);
        }
        self.engine
            .check_platform(image, &Platform::sandboxd(), "Aliyun ECS", interrupted)?;
        let all_prebaked = !self.settings.classes.is_empty()
            && self
                .settings
                .classes
                .values()
                .all(|c| c.prebaked_image_id.is_some() || c.prebaked_docker_image.is_some());
        let (reference, key) = if self.settings.skip_oss_image_upload || all_prebaked {
            (format!("prebaked://{}", image.as_str()), String::new())
        } else {
            let key = self
                .oss
                .publish_docker_image(
                    self.engine.report().context.as_str(),
                    image.as_str(),
                    &self.scratch_dir.join("images"),
                )
                .map_err(PublishError::Failed)?;
            (format!("oss://{}/{key}", self.settings.oss_bucket), key)
        };
        let mut guard = self
            .published_images
            .lock()
            .map_err(|_| PublishError::Failed("image map lock poisoned".to_owned()))?;
        guard.insert(reference.clone(), (image.as_str().to_owned(), key));
        Ok(ImageRef::from(reference))
    }

    fn publish_sandboxd(
        &self,
        path: &Path,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        if interrupted() {
            return Err(PublishError::Interrupted);
        }
        let (key, sha) = self
            .oss
            .publish_sandboxd_file(path)
            .map_err(PublishError::Failed)?;
        let reference = format!("oss://{}/{key}@sha256:{sha}", self.settings.oss_bucket);
        let mut guard = self
            .published_sandboxd
            .lock()
            .map_err(|_| PublishError::Failed("sandboxd map lock poisoned".to_owned()))?;
        guard.insert(reference.clone(), (key, sha));
        Ok(SandboxdRef::from(reference))
    }

    fn meeting(&self) -> Meeting<'_> {
        Meeting::Private(self)
    }

    fn assets(&self) -> Option<&dyn Assets> {
        Some(self)
    }

    fn console(&self, run: &RunTag, id: &SandboxId) -> Result<Console, String> {
        let Some(inst) = self.ecs.describe_by_id(id.as_str())? else {
            return Err(format!("ECS sandbox `{}` not found", id.as_str()));
        };
        if inst.tags.get(RUN_TAG_KEY).map(String::as_str) != Some(run.as_str()) {
            return Err(format!(
                "ECS sandbox `{}` does not belong to run `{}`",
                id.as_str(),
                run.as_str()
            ));
        }
        let text = self.ecs.console_output(id.as_str())?;
        Ok(Console { text })
    }
}

impl Creator<PrivateDial, (Created, Admits)> for Aliyun<'_> {
    fn create(&self, create: &Create, dial: PrivateDial) -> Result<(Created, Admits), String> {
        let class = self
            .settings
            .classes
            .get(&create.class)
            .ok_or_else(|| format!("unknown Aliyun instance class `{}`", create.class))?;

        let (image_id, image_key) = self
            .published_images
            .lock()
            .map_err(|_| "image map lock poisoned".to_owned())?
            .get(create.image.as_str())
            .cloned()
            .ok_or_else(|| format!("unpublished image reference `{}`", create.image.as_str()))?;

        let (sandboxd_key, sandboxd_sha) = self
            .published_sandboxd
            .lock()
            .map_err(|_| "sandboxd map lock poisoned".to_owned())?
            .get(create.sandboxd.as_str())
            .cloned()
            .ok_or_else(|| {
                format!(
                    "unpublished sandboxd reference `{}`",
                    create.sandboxd.as_str()
                )
            })?;

        let asset_specs: Vec<AssetMountSpec> = {
            let guard = self
                .published_assets
                .lock()
                .map_err(|_| "asset map lock poisoned".to_owned())?;
            let mut out = Vec::with_capacity(create.assets.len());
            for HeldAsset { path, reference } in &create.assets {
                let files = guard.get(reference.as_str()).cloned().ok_or_else(|| {
                    format!("unpublished asset reference `{}`", reference.as_str())
                })?;
                out.push(AssetMountSpec {
                    mount_path: path.as_str().to_owned(),
                    digest_hex: reference.as_str().to_owned(),
                    files,
                });
            }
            out
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let hard_end = create.hard_end.since_epoch().as_secs();
        let planned_secs = hard_end.saturating_sub(now).max(self.settings.min_bill_seconds);
        let class_cny_per_hour = class
            .cny_per_hour
            .or_else(|| class.usd_per_hour.map(|u| f64::from(u) * 7.25))
            .unwrap_or(0.0);

        // Hard pre-launch RMB budget gate (BEFORE signing RunInstances).
        {
            let guard = self
                .budget
                .lock()
                .map_err(|_| "budget ledger lock poisoned".to_owned())?;
            guard.check_launch(create.class.as_str(), class_cny_per_hour, planned_secs, now)?;
        }

        let auto_release = hard_end
            .saturating_add(AUTO_RELEASE_GRACE_SECS)
            .max(now + 1860);
        let url_ttl = hard_end.saturating_sub(now).saturating_add(1800).max(3600);

        let effective_image_id = class
            .prebaked_docker_image
            .as_deref()
            .unwrap_or(&image_id);
        let image_url = if class.prebaked_docker_image.is_some() || image_key.is_empty() {
            String::new()
        } else {
            self.oss.sign_internal_get(&image_key, url_ttl)
        };
        let sandboxd_url = self.oss.sign_internal_get(&sandboxd_key, url_ttl);
        let gateway_dial = self.settings.gateway_dial.unwrap_or(dial.gateway);
        let token_hex = random_hex(32)?;

        let full_user_data = render_user_data(&BootSpec {
            image_id: effective_image_id,
            image_url: &image_url,
            sandboxd_url: &sandboxd_url,
            sandboxd_sha256: &sandboxd_sha,
            gateway_dial,
            attestation_hex: &token_hex,
            user: create.role.user,
            ops: create.ops,
            model: create.model,
            has_gpu: class.gpu_model.is_some(),
            cpu_millis: create.role.resources.cpu_millis.get(),
            memory_bytes: create.role.resources.memory_bytes.get(),
            hard_end_unix_sec: hard_end,
            assets: &asset_specs,
        })?;

        // Aliyun ECS RunInstances caps base64-encoded UserData at 32 KiB (~24 KiB plain).
        // For large asset manifests, host the full bootstrap script in private OSS and pass a
        // tiny SHA-256-verified loader stub over internal OSS.
        let user_data = if full_user_data.len() > 12_000 {
            let boot_sha = crate::oss::sha256_bytes(full_user_data.as_bytes());
            let boot_key = self
                .oss
                .object_key("bootstrap", &format!("{}-{}.sh", create.run.as_str(), &token_hex[..16]));
            self.oss.upload_bytes(&boot_key, full_user_data.as_bytes())?;
            let boot_url = self.oss.sign_internal_get(&boot_key, url_ttl);
            format!(
                "#!/usr/bin/env bash\nset -euo pipefail\ncurl -fsSL --retry 5 --retry-delay 2 '{boot_url}' -o /tmp/qf_boot.sh\necho '{boot_sha}  /tmp/qf_boot.sh' | sha256sum -c -\nchmod 0700 /tmp/qf_boot.sh\nexec bash /tmp/qf_boot.sh\n"
            )
        } else {
            full_user_data
        };

        let inst_name = format!("qf-{}-{}", create.run.as_str(), create.name.as_str());
        let ecs_image_id = class
            .prebaked_image_id
            .as_deref()
            .unwrap_or(&self.settings.image_id);
        let instance_id = self.ecs.run_instance(&LaunchSpec {
            zone_id: &self.settings.zone,
            instance_type: &class.instance_type,
            image_id: ecs_image_id,
            security_group_id: &self.settings.security_group_id,
            vswitch_id: &self.settings.vswitch_id,
            instance_name: &inst_name,
            spot_strategy: &class.spot_strategy,
            system_disk_category: &self.settings.system_disk_category,
            system_disk_size_gib: self.settings.system_disk_size_gib,
            assign_public_ip: self.settings.assign_public_ip,
            internet_max_bandwidth_out: self.settings.internet_max_bandwidth_out,
            auto_release_unix_sec: auto_release,
            user_data_plain: &user_data,
            run_tag: create.run.as_str(),
            role_name: create.role.name.as_str(),
        })?;
        if let Ok(mut guard) = self.budget.lock() {
            guard.record_started(
                instance_id.clone(),
                create.class.as_str().to_owned(),
                class_cny_per_hour,
                planned_secs,
                now_unix(),
            );
        }

        // Poll until the ECS instance reaches Running and exposes its IP address.
        // Note: Aliyun `RunInstances` briefly transitions `Pending -> Stopped -> Starting -> Running`
        // during the initial OS/disk attachment phase, so we only treat `Stopped` as a boot failure
        // if it persists past a 45s startup grace window.
        let boot_started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let by_secs = create.by.since_epoch().as_secs();
        let expected_ip: IpAddr = loop {
            let cur = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            match self.ecs.describe_by_id(&instance_id)? {
                Some(inst) if inst.is_running() => {
                    if let Some(ip) = inst.dial_ip() {
                        break ip;
                    }
                }
                Some(inst) if inst.is_ended() && cur.saturating_sub(boot_started) >= 45 => {
                    let _ = delete_one(&self.ecs, &create.run, &SandboxId::from(instance_id.clone()));
                    if let Ok(mut guard) = self.budget.lock() {
                        guard.record_stopped(&instance_id, now_unix());
                    }
                    return Err(format!(
                        "ECS instance `{instance_id}` remained `{}` past 45s boot grace",
                        inst.status
                    ));
                }
                _ => {}
            }
            if cur >= by_secs {
                let _ = delete_one(&self.ecs, &create.run, &SandboxId::from(instance_id.clone()));
                if let Ok(mut guard) = self.budget.lock() {
                    guard.record_stopped(&instance_id, now_unix());
                }
                return Err(format!(
                    "ECS instance `{instance_id}` did not become Running with an IP before create deadline"
                ));
            }
            thread::sleep(BOOT_POLL_INTERVAL);
        };

        let sandbox_id = SandboxId::from(instance_id);
        let expected_token = token_hex.into_bytes();
        let admits: Admits = Box::new(move |att: &Attestation, peer: IpAddr| {
            let peer_canon = peer.to_canonical();
            let exp_canon = expected_ip.to_canonical();
            if peer_canon != exp_canon {
                return Err(format!(
                    "sandbox hello came from {peer_canon}, not ECS instance IP {exp_canon}"
                ));
            }
            if !ct_eq(att.bytes(), &expected_token) {
                return Err("sandbox attestation token did not match".to_owned());
            }
            Ok(())
        });

        Ok((
            Created {
                id: sandbox_id,
                phases: Vec::new(),
            },
            admits,
        ))
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
