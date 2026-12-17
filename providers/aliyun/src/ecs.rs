//! Pure-Rust Aliyun ECS V2 RPC HTTPS client (`RunInstances`, `DescribeInstances`,
//! `DeleteInstance`, `GetInstanceConsoleOutput`).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use jiff::Timestamp;
use serde::Deserialize;
use ureq::tls::{RootCerts, TlsConfig};

use crate::sign::{Credentials, random_hex, sign_rpc_query};

const API_VERSION: &str = "2014-05-26";
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Tag key stamped onto every ECS instance created by QuantFleet for strict run isolation.
pub const RUN_TAG_KEY: &str = "pumpkin-run";
/// Tag key naming the workflow role of each ECS sandbox instance.
pub const ROLE_TAG_KEY: &str = "pumpkin-role";

#[derive(Debug, Clone)]
pub struct EcsClient {
    region: String,
    base_url: String,
    creds: Credentials,
    agent: ureq::Agent,
}

#[derive(Debug, Clone)]
pub struct LaunchSpec<'a> {
    pub zone_id: &'a str,
    pub instance_type: &'a str,
    pub image_id: &'a str,
    pub security_group_id: &'a str,
    pub vswitch_id: &'a str,
    pub instance_name: &'a str,
    pub spot_strategy: &'a str,
    pub system_disk_category: &'a str,
    pub system_disk_size_gib: u32,
    pub assign_public_ip: bool,
    pub internet_max_bandwidth_out: u32,
    pub auto_release_unix_sec: u64,
    pub user_data_plain: &'a str,
    pub run_tag: &'a str,
    pub role_name: &'a str,
}

#[derive(Debug, Clone)]
pub struct EcsInstance {
    pub instance_id: String,
    pub status: String,
    pub public_ip: Option<IpAddr>,
    pub private_ip: Option<IpAddr>,
    pub tags: BTreeMap<String, String>,
}

impl EcsInstance {
    pub fn is_ended(&self) -> bool {
        matches!(self.status.as_str(), "Stopped" | "Stopping")
    }

    pub fn is_running(&self) -> bool {
        self.status == "Running"
    }

    pub fn dial_ip(&self) -> Option<IpAddr> {
        self.public_ip.or(self.private_ip)
    }
}

impl EcsClient {
    pub fn new(region: String, endpoint_override: Option<String>, creds: Credentials) -> Self {
        let base_url = endpoint_override
            .unwrap_or_else(|| format!("https://ecs.{region}.aliyuncs.com"))
            .trim_end_matches('/')
            .to_owned();
        let agent = ureq::Agent::config_builder()
            .tls_config(TlsConfig::builder().root_certs(RootCerts::WebPki).build())
            .http_status_as_error(false)
            .timeout_global(Some(CALL_TIMEOUT))
            .build()
            .into();
        Self {
            region,
            base_url,
            creds,
            agent,
        }
    }

    fn call(&self, action: &str, extra: BTreeMap<String, String>) -> Result<serde_json::Value, String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let ts = Timestamp::from_second(i64::try_from(now).unwrap_or(0))
            .map_err(|e| format!("formatting UTC timestamp failed: {e}"))?
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let nonce = random_hex(12)?;

        let mut params = BTreeMap::new();
        params.insert("Action".to_owned(), action.to_owned());
        params.insert("Format".to_owned(), "JSON".to_owned());
        params.insert("Version".to_owned(), API_VERSION.to_owned());
        params.insert("AccessKeyId".to_owned(), self.creds.access_key_id.clone());
        params.insert("SignatureMethod".to_owned(), "HMAC-SHA1".to_owned());
        params.insert("Timestamp".to_owned(), ts);
        params.insert("SignatureVersion".to_owned(), "1.0".to_owned());
        params.insert("SignatureNonce".to_owned(), nonce);
        params.insert("RegionId".to_owned(), self.region.clone());
        params.extend(extra);

        let body = sign_rpc_query(&self.creds, "POST", &params);
        let url = format!("{}/", self.base_url);
        let mut resp = self
            .agent
            .post(&url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body.as_bytes())
            .map_err(|e| format!("Aliyun ECS `{action}` transport error: {e}"))?;

        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("reading Aliyun ECS `{action}` response failed: {e}"))?;
        let val: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("Aliyun ECS `{action}` returned non-JSON (HTTP {status}): {e}: {text}"))?;

        if !(200..300).contains(&status) {
            let code = val.get("Code").and_then(|v| v.as_str()).unwrap_or("Unknown");
            let msg = val.get("Message").and_then(|v| v.as_str()).unwrap_or(&text);
            return Err(format!("Aliyun ECS `{action}` failed (HTTP {status}, {code}): {msg}"));
        }
        Ok(val)
    }

    pub fn run_instance(&self, spec: &LaunchSpec<'_>) -> Result<String, String> {
        let auto_release = Timestamp::from_second(i64::try_from(spec.auto_release_unix_sec).unwrap_or(0))
            .map_err(|e| format!("invalid AutoReleaseTime: {e}"))?
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string();

        let mut p = BTreeMap::new();
        p.insert("ZoneId".to_owned(), spec.zone_id.to_owned());
        p.insert("InstanceType".to_owned(), spec.instance_type.to_owned());
        p.insert("ImageId".to_owned(), spec.image_id.to_owned());
        p.insert("SecurityGroupId".to_owned(), spec.security_group_id.to_owned());
        p.insert("VSwitchId".to_owned(), spec.vswitch_id.to_owned());
        p.insert("InstanceName".to_owned(), spec.instance_name.to_owned());
        p.insert("InstanceChargeType".to_owned(), "PostPaid".to_owned());
        p.insert("SpotStrategy".to_owned(), spec.spot_strategy.to_owned());
        p.insert("SystemDisk.Category".to_owned(), spec.system_disk_category.to_owned());
        p.insert("SystemDisk.Size".to_owned(), spec.system_disk_size_gib.to_string());
        p.insert("Amount".to_owned(), "1".to_owned());
        p.insert("AutoReleaseTime".to_owned(), auto_release);
        p.insert("UserData".to_owned(), B64.encode(spec.user_data_plain.as_bytes()));
        p.insert("Tag.1.Key".to_owned(), RUN_TAG_KEY.to_owned());
        p.insert("Tag.1.Value".to_owned(), spec.run_tag.to_owned());
        p.insert("Tag.2.Key".to_owned(), ROLE_TAG_KEY.to_owned());
        p.insert("Tag.2.Value".to_owned(), spec.role_name.to_owned());
        if spec.assign_public_ip && spec.internet_max_bandwidth_out > 0 {
            p.insert("InternetChargeType".to_owned(), "PayByTraffic".to_owned());
            p.insert(
                "InternetMaxBandwidthOut".to_owned(),
                spec.internet_max_bandwidth_out.to_string(),
            );
        }

        let val = self.call("RunInstances", p)?;
        let id = val
            .pointer("/InstanceIdSets/InstanceIdSet/0")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("RunInstances returned no InstanceId: {val}"))?;
        Ok(id.to_owned())
    }

    pub fn describe_by_run(&self, run_tag: &str) -> Result<Vec<EcsInstance>, String> {
        let mut p = BTreeMap::new();
        p.insert("PageSize".to_owned(), "100".to_owned());
        p.insert("Tag.1.Key".to_owned(), RUN_TAG_KEY.to_owned());
        p.insert("Tag.1.Value".to_owned(), run_tag.to_owned());
        let val = self.call("DescribeInstances", p)?;
        parse_instances(&val)
    }

    pub fn describe_by_id(&self, instance_id: &str) -> Result<Option<EcsInstance>, String> {
        let mut p = BTreeMap::new();
        let ids_json = serde_json::to_string(&[instance_id])
            .map_err(|e| format!("serializing InstanceIds failed: {e}"))?;
        p.insert("InstanceIds".to_owned(), ids_json);
        let val = self.call("DescribeInstances", p)?;
        let mut list = parse_instances(&val)?;
        Ok(list.pop())
    }

    pub fn delete_instance(&self, instance_id: &str) -> Result<(), String> {
        let mut p = BTreeMap::new();
        p.insert("InstanceId".to_owned(), instance_id.to_owned());
        p.insert("Force".to_owned(), "true".to_owned());
        match self.call("DeleteInstance", p) {
            Ok(_) => Ok(()),
            // Already deleted counts as deleted per `Sweep::delete`.
            Err(err) if err.contains("InvalidInstanceId.NotFound") => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub fn console_output(&self, instance_id: &str) -> Result<String, String> {
        let mut p = BTreeMap::new();
        p.insert("InstanceId".to_owned(), instance_id.to_owned());
        p.insert("RemoveSymbols".to_owned(), "true".to_owned());
        let val = self.call("GetInstanceConsoleOutput", p)?;
        let encoded = val
            .get("ConsoleOutput")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if encoded.is_empty() {
            return Ok(String::new());
        }
        let bytes = B64
            .decode(encoded.trim())
            .map_err(|e| format!("decoding GetInstanceConsoleOutput base64 failed: {e}"))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

#[derive(Deserialize)]
struct DescribeResp {
    #[serde(rename = "Instances")]
    instances: Option<InstancesWrap>,
}

#[derive(Deserialize)]
struct InstancesWrap {
    #[serde(rename = "Instance", default)]
    instance: Vec<RawInstance>,
}

#[derive(Deserialize)]
struct RawInstance {
    #[serde(rename = "InstanceId")]
    instance_id: String,
    #[serde(rename = "Status")]
    status: String,
    #[serde(rename = "PublicIpAddress")]
    public_ip: Option<IpWrap>,
    #[serde(rename = "VpcAttributes")]
    vpc: Option<VpcWrap>,
    #[serde(rename = "Tags")]
    tags: Option<TagsWrap>,
}

#[derive(Deserialize)]
struct IpWrap {
    #[serde(rename = "IpAddress", default)]
    ip_address: Vec<String>,
}

#[derive(Deserialize)]
struct VpcWrap {
    #[serde(rename = "PrivateIpAddress")]
    private_ip: Option<IpWrap>,
}

#[derive(Deserialize)]
struct TagsWrap {
    #[serde(rename = "Tag", default)]
    tag: Vec<RawTag>,
}

#[derive(Deserialize)]
struct RawTag {
    #[serde(rename = "TagKey")]
    key: String,
    #[serde(rename = "TagValue")]
    value: String,
}

fn parse_instances(val: &serde_json::Value) -> Result<Vec<EcsInstance>, String> {
    let resp: DescribeResp = serde_json::from_value(val.clone())
        .map_err(|e| format!("parsing DescribeInstances response failed: {e}"))?;
    let mut out = Vec::new();
    for raw in resp.instances.map(|w| w.instance).unwrap_or_default() {
        let public_ip = raw
            .public_ip
            .and_then(|w| w.ip_address.into_iter().next())
            .and_then(|s| s.parse::<IpAddr>().ok());
        let private_ip = raw
            .vpc
            .and_then(|v| v.private_ip)
            .and_then(|w| w.ip_address.into_iter().next())
            .and_then(|s| s.parse::<IpAddr>().ok());
        let mut tags = BTreeMap::new();
        if let Some(tw) = raw.tags {
            for t in tw.tag {
                tags.insert(t.key, t.value);
            }
        }
        out.push(EcsInstance {
            instance_id: raw.instance_id,
            status: raw.status,
            public_ip,
            private_ip,
            tags,
        });
    }
    Ok(out)
}
