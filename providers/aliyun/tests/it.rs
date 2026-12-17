//! Unit and mock-ECS integration tests for the QuantFleet Aliyun ECS provider.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::thread;

use aliyun::budget::{BudgetLedger, ClassRate};
use aliyun::ecs::{EcsClient, LaunchSpec, RUN_TAG_KEY};
use aliyun::sign::{Credentials, percent_encode, sign_oss_url, sign_rpc_query};
use aliyun::userdata::{AssetMountSpec, BootSpec, render_user_data};
use aliyun::{Aliyun, Settings};
use provider::{RunTag, SandboxId, Sweep};
use schema::ir::{Name, User};

#[test]
fn rpc_signature_and_oss_url_are_deterministic() {
    let creds = Credentials::new("LTAI5tTestKeyId".to_owned(), "TestSecret123!".to_owned()).unwrap();
    assert_eq!(percent_encode("a b~c/d"), "a%20b~c%2Fd");

    let mut params = BTreeMap::new();
    params.insert("Action".to_owned(), "DescribeInstances".to_owned());
    params.insert("RegionId".to_owned(), "cn-shanghai".to_owned());
    params.insert("Timestamp".to_owned(), "2026-12-14T00:00:00Z".to_owned());
    let q1 = sign_rpc_query(&creds, "POST", &params);
    let q2 = sign_rpc_query(&creds, "POST", &params);
    assert_eq!(q1, q2);
    assert!(q1.contains("&Signature="));

    let url = sign_oss_url(
        &creds,
        "https",
        "quantfleet-sh-test",
        "oss-cn-shanghai-internal.aliyuncs.com",
        "qf_aliyun/images/abc.tar.gz",
        "GET",
        1800000000,
        "",
    );
    assert!(url.starts_with("https://quantfleet-sh-test.oss-cn-shanghai-internal.aliyuncs.com/qf_aliyun/images/abc.tar.gz?"));
    assert!(url.contains("OSSAccessKeyId=LTAI5tTestKeyId"));
    assert!(url.contains("Expires=1800000000"));
    assert!(url.contains("&Signature="));
}

#[test]
fn settings_parse_gpu_and_cpu_classes_with_assets_enabled() {
    let raw = r#"
region = "cn-shanghai"
zone = "cn-shanghai-m"
vswitch_id = "vsw-test123"
security_group_id = "sg-test123"
image_id = "ubuntu_24_04_x64_gpu.vhd"
oss_bucket = "quantfleet-sh-test"
gateway_dial = "198.51.100.18:7433"

[classes.a10]
instance_type = "ecs.gn7i-c8g1.2xlarge"
spot_strategy = "SpotAsPriceGo"
vcpus = 8
memory_mib = 30720
gpu_model = "NVIDIA A10"
gpu_count = 1
usd_per_hour = 0.46

[classes.cpu]
instance_type = "ecs.e-c1m2.xlarge"
spot_strategy = "NoSpot"
vcpus = 4
memory_mib = 8192
"#;
    let settings: Settings = toml::from_str(raw).unwrap();
    let classes = settings.classes().unwrap();
    assert_eq!(classes.len(), 2);

    let a10 = &classes[&Name::try_from("a10".to_owned()).unwrap()];
    assert!(a10.offers.assets);
    assert_eq!(a10.offers.cpu_millis.get(), 8000);
    let gpu = a10.offers.gpu.as_ref().expect("a10 should offer GPU");
    assert_eq!(gpu.count.get(), 1);
    assert_eq!(gpu.model.as_str(), "NVIDIA A10");

    let cpu = &classes[&Name::try_from("cpu".to_owned()).unwrap()];
    assert!(cpu.offers.assets);
    assert!(cpu.offers.gpu.is_none());
}

#[test]
fn user_data_enforces_metadata_block_and_gpu_confinement() {
    let gw = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 18)), 7433);
    let empty_assets: Vec<AssetMountSpec> = Vec::new();
    let script = render_user_data(&BootSpec {
        image_id: "sha256:deadbeef",
        image_url: "https://bucket.oss-cn-shanghai-internal.aliyuncs.com/img.tar.gz",
        sandboxd_url: "https://bucket.oss-cn-shanghai-internal.aliyuncs.com/sandboxd",
        sandboxd_sha256: "0000000000000000000000000000000000000000000000000000000000000000",
        gateway_dial: gw,
        attestation_hex: "abcd1234",
        user: User {
            uid: NonZeroU32::new(65532).unwrap(),
            gid: NonZeroU32::new(65532).unwrap(),
        },
        ops: false,
        model: false,
        has_gpu: true,
        cpu_millis: 2000,
        memory_bytes: 24 * (1 << 30),
        hard_end_unix_sec: 1800000000,
        assets: &empty_assets,
    })
    .unwrap();

    assert!(script.contains("100.100.100.200/32 -j DROP"));
    assert!(script.contains("-d 198.51.100.18/32 -p tcp --dport 7433 -j ACCEPT"));
    assert!(script.contains("--cap-drop=ALL"));
    assert!(script.contains("--gpus=all"));
    assert!(script.contains("SANDBOXD_ATTESTATION='abcd1234'"));
    assert!(script.contains("--user 65532:65532"));
}

#[test]
fn mock_ecs_run_list_and_strict_run_tag_delete() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    #[derive(Default)]
    struct MockState {
        instances: BTreeMap<String, (String, String)>, // id -> (run_tag, status)
    }
    let state = Arc::new(Mutex::new(MockState::default()));
    // Seed an unrelated ECS instance belonging to another workload!
    state.lock().unwrap().instances.insert(
        "i-other-workload".to_owned(),
        ("other-run".to_owned(), "Running".to_owned()),
    );

    let st_srv = Arc::clone(&state);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdrs = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdrs.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().ok();
                        }
                    }
                }
                if let (Some(he), Some(cl)) = (header_end, content_len)
                    && raw.len() >= he + cl
                {
                    break;
                }
            }
            let body = match header_end {
                Some(he) => String::from_utf8_lossy(&raw[he..]).into_owned(),
                None => String::new(),
            };
            let mut kv = BTreeMap::new();
            for pair in body.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    kv.insert(k.to_owned(), v.replace("%22", "\"").replace("%5B", "[").replace("%5D", "]"));
                }
            }
            let action = kv.get("Action").map(String::as_str).unwrap_or("");
            let mut st = st_srv.lock().unwrap();
            let resp_json = match action {
                "RunInstances" => {
                    let run_val = kv.get("Tag.1.Value").cloned().unwrap_or_default();
                    let id = "i-qf-test-001".to_owned();
                    st.instances.insert(id.clone(), (run_val, "Running".to_owned()));
                    format!(r#"{{"InstanceIdSets":{{"InstanceIdSet":["{id}"]}}}}"#)
                }
                "DescribeInstances" => {
                    let filter_run = kv.get("Tag.1.Value").cloned();
                    let filter_ids = kv.get("InstanceIds").cloned();
                    let mut items = Vec::new();
                    for (id, (rtag, status)) in &st.instances {
                        if let Some(ref fr) = filter_run
                            && fr != rtag
                        {
                            continue;
                        }
                        if let Some(ref fids) = filter_ids
                            && !fids.contains(id)
                        {
                            continue;
                        }
                        items.push(format!(
                            r#"{{"InstanceId":"{id}","Status":"{status}","PublicIpAddress":{{"IpAddress":["8.153.1.10"]}},"Tags":{{"Tag":[{{"TagKey":"{RUN_TAG_KEY}","TagValue":"{rtag}"}}]}}}}"#
                        ));
                    }
                    format!(r#"{{"Instances":{{"Instance":[{}]}}}}"#, items.join(","))
                }
                "DeleteInstance" => {
                    if let Some(id) = kv.get("InstanceId") {
                        st.instances.remove(id);
                    }
                    r#"{"RequestId":"req-del"}"#.to_owned()
                }
                _ => r#"{"Code":"Unsupported","Message":"unknown"}"#.to_owned(),
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_json.len(),
                resp_json
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let creds = Credentials::new("ak-test".to_owned(), "sk-test".to_owned()).unwrap();
    let client = EcsClient::new("cn-shanghai".to_owned(), Some(format!("http://{addr}")), creds);

    let id = client
        .run_instance(&LaunchSpec {
            zone_id: "cn-shanghai-m",
            instance_type: "ecs.gn7i-c8g1.2xlarge",
            image_id: "ubuntu.vhd",
            security_group_id: "sg-1",
            vswitch_id: "vsw-1",
            instance_name: "qf-test",
            spot_strategy: "SpotAsPriceGo",
            system_disk_category: "cloud_essd",
            system_disk_size_gib: 120,
            assign_public_ip: true,
            internet_max_bandwidth_out: 100,
            auto_release_unix_sec: 1800000000,
            user_data_plain: "#!/bin/bash\necho ok\n",
            run_tag: "run-alpha",
            role_name: "dev_evaluator",
        })
        .unwrap();
    assert_eq!(id, "i-qf-test-001");

    // Verify Sweep::reach enforces strict per-run tag isolation
    let cred_file = std::env::temp_dir().join("qf_aliyun_test_creds.toml");
    std::fs::write(&cred_file, "access_key_id = \"ak-test\"\naccess_key_secret = \"sk-test\"\n").unwrap();
    let settings: Settings = toml::from_str(&format!(
        r#"
region = "cn-shanghai"
zone = "cn-shanghai-m"
vswitch_id = "vsw-1"
security_group_id = "sg-1"
image_id = "ubuntu.vhd"
oss_bucket = "bkt"
ecs_endpoint = "http://{addr}"
credentials_file = "{}"
[classes.a10]
instance_type = "ecs.gn7i-c8g1.2xlarge"
vcpus = 8
memory_mib = 30720
gpu_model = "NVIDIA A10"
"#,
        cred_file.display()
    ))
    .unwrap();
    let reached = Aliyun::reach(&settings).unwrap();
    let run_tag = RunTag::try_from("run-alpha".to_owned()).unwrap();

    // List returns ONLY run-alpha's instance, NEVER i-other-workload!
    let listed = reached.list(&run_tag).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id.as_str(), "i-qf-test-001");

    // Attempting to delete i-other-workload under run-alpha MUST be refused!
    let other_id = SandboxId::from("i-other-workload".to_owned());
    let own_id = SandboxId::from("i-qf-test-001".to_owned());
    let err = reached
        .delete(&run_tag, &[other_id.clone(), own_id.clone()])
        .expect_err("deleting another run's ECS instance must fail");
    assert!(err.why(&other_id).unwrap().contains("refusing to delete"));
    assert!(err.why(&own_id).is_none(), "own instance should still be deleted");

    // Confirm i-other-workload is STILL untouched and i-qf-test-001 is gone
    let st = state.lock().unwrap();
    assert!(st.instances.contains_key("i-other-workload"));
    assert!(!st.instances.contains_key("i-qf-test-001"));
    let _ = std::fs::remove_file(cred_file);
}

#[test]
fn budget_gate_refuses_expensive_gpu_and_suggests_cheaper_classes() {
    let ledger_path = std::env::temp_dir().join("qf_aliyun_budget_test_ledger.json");
    let _ = std::fs::remove_file(&ledger_path);
    let classes = vec![
        ClassRate {
            class_name: "cpu_probe".to_owned(),
            instance_type: "ecs.c7.2xlarge".to_owned(),
            spot_strategy: "SpotAsPriceGo".to_owned(),
            cny_per_hour: 0.70,
            vcpus: 8,
            memory_mib: 16384,
            has_gpu: false,
        },
        ClassRate {
            class_name: "gpu_spot_a10".to_owned(),
            instance_type: "ecs.gn7i-c8g1.2xlarge".to_owned(),
            spot_strategy: "SpotAsPriceGo".to_owned(),
            cny_per_hour: 2.50,
            vcpus: 8,
            memory_mib: 30720,
            has_gpu: true,
        },
        ClassRate {
            class_name: "gpu_ondemand_a10".to_owned(),
            instance_type: "ecs.gn7i-c16g1.4xlarge".to_owned(),
            spot_strategy: "NoSpot".to_owned(),
            cny_per_hour: 10.30,
            vcpus: 16,
            memory_mib: 58368,
            has_gpu: true,
        },
    ];

    let mut ledger = BudgetLedger::new(Some(3.0), 60, ledger_path.clone(), classes).unwrap();
    let t0 = 1_700_000_000;

    // 30-min On-Demand A10 costs ¥5.15 > ¥3.00 cap -> MUST refuse and suggest cheaper classes!
    let err = ledger
        .check_launch("gpu_ondemand_a10", 10.30, 1800, t0)
        .expect_err("expensive GPU exceeding budget_cny must be refused");
    assert!(err.contains("budget gate refused `gpu_ondemand_a10`"));
    assert!(err.contains("cpu_probe"));
    assert!(err.contains("gpu_spot_a10"));

    // 10-min CPU probe (¥0.12) and 30-min Spot A10 (¥1.25) both fit inside ¥3.00 cap!
    ledger.check_launch("cpu_probe", 0.70, 600, t0).unwrap();
    ledger.record_started("i-cpu-1".to_owned(), "cpu_probe".to_owned(), 0.70, 600, t0);
    ledger.record_stopped("i-cpu-1", t0 + 600);

    ledger
        .check_launch("gpu_spot_a10", 2.50, 1800, t0 + 600)
        .unwrap();
    ledger.record_started(
        "i-gpu-spot-1".to_owned(),
        "gpu_spot_a10".to_owned(),
        2.50,
        1800,
        t0 + 600,
    );
    let snap = ledger.snapshot(t0 + 2400);
    assert_eq!(snap.completed_instances, 1);
    assert_eq!(snap.active_instances, 1);
    assert!((snap.completed_cny - (0.70 / 6.0)).abs() < 1e-6);
    assert!((snap.active_elapsed_cny - 1.25).abs() < 1e-6);
    assert!(ledger_path.exists());
    let persisted = std::fs::read_to_string(&ledger_path).unwrap();
    assert!(persisted.contains("\"budget_cny\": 3.0"));
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn prebaked_custom_image_fast_path_preserves_zero_trust_confinement() {
    let ud = render_user_data(&BootSpec {
        image_id: "qf_prewarm_gpu:v2",
        image_url: "http://bkt.oss-cn-shanghai-internal.aliyuncs.com/img.tar.gz",
        sandboxd_url: "http://bkt.oss-cn-shanghai-internal.aliyuncs.com/sandboxd",
        sandboxd_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        gateway_dial: "198.51.100.18:7433".parse::<SocketAddr>().unwrap(),
        attestation_hex: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        user: User {
            uid: std::num::NonZeroU32::new(65532).unwrap(),
            gid: std::num::NonZeroU32::new(65532).unwrap(),
        },
        ops: false,
        model: false,
        has_gpu: true,
        cpu_millis: 8000,
        memory_bytes: 24 * (1 << 30),
        hard_end_unix_sec: 1_900_000_000,
        assets: &[],
    })
    .unwrap();
    assert!(ud.contains("docker image inspect 'qf_prewarm_gpu:v2'"));
    assert!(ud.contains("using verified prebaked /opt/pumpkin/sandboxd"));
    assert!(ud.contains("-d 100.100.100.200/32 -j DROP"));
    assert!(ud.contains("--cap-drop=ALL"));
    assert!(ud.contains("--gpus=all"));
}

#[test]
fn cny_per_hour_derives_usd_per_hour_and_prebaked_empty_url_fails_fast() {
    let settings: Settings = toml::from_str(
        r#"
region = "cn-shanghai"
zone = "cn-shanghai-m"
vswitch_id = "vsw-1"
security_group_id = "sg-1"
image_id = "ubuntu.vhd"
oss_bucket = "bkt"
skip_oss_image_upload = true

[classes.gpu_spot]
instance_type = "ecs.gn7i-c8g1.2xlarge"
prebaked_image_id = "m-uf6prebaked"
prebaked_docker_image = "qf_prewarm_gpu:latest"
vcpus = 8
memory_mib = 30720
gpu_model = "NVIDIA A10"
cny_per_hour = 2.50
"#,
    )
    .unwrap();
    assert_eq!(
        settings.classes[&Name::try_from("gpu_spot".to_owned()).unwrap()]
            .prebaked_docker_image
            .as_deref(),
        Some("qf_prewarm_gpu:latest")
    );
    let classes = settings.classes().unwrap();
    let gpu = &classes[&Name::try_from("gpu_spot".to_owned()).unwrap()];
    let usd = f64::from(gpu.usd_per_hour.expect("usd_per_hour auto-derived from cny_per_hour"));
    assert!((usd - (2.50 / 7.25)).abs() < 1e-4);

    let ud = render_user_data(&BootSpec {
        image_id: "qf_prewarm_gpu:v2",
        image_url: "",
        sandboxd_url: "http://bkt.oss-cn-shanghai-internal.aliyuncs.com/sandboxd",
        sandboxd_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        gateway_dial: "198.51.100.18:7433".parse::<SocketAddr>().unwrap(),
        attestation_hex: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        user: User {
            uid: std::num::NonZeroU32::new(65532).unwrap(),
            gid: std::num::NonZeroU32::new(65532).unwrap(),
        },
        ops: false,
        model: false,
        has_gpu: true,
        cpu_millis: 8000,
        memory_bytes: 24 * (1 << 30),
        hard_end_unix_sec: 1_900_000_000,
        assets: &[],
    })
    .unwrap();
    assert!(ud.contains("elif [ -n '' ]; then"));
    assert!(ud.contains("prebaked image qf_prewarm_gpu:v2 not found locally"));
}
