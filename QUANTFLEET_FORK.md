# QuantFleet Fork Engineering Log (Based on FrontierCS/Pumpkin)

Branch `quantfleet` diverges cleanly from upstream `main` (`FrontierCS/Pumpkin`, base commit `4684848`) to provide a zero-trust, budget-gated multi-agent orchestration framework supporting local NVIDIA Docker GPUs and ephemeral Aliyun ECS compute sandboxes.

## Architectural Changes vs. Upstream `FrontierCS/Pumpkin`

### 1. Lean Fork Pruning
- **Agent harnesses (`library/harness/`):** Retained the 3 bundled coding-agent harnesses (`agy`, `claude_code`, `codex`); removed unused Node-dependent harnesses (`pi`, `qwen_code`, `zcode`, `node`) and their dedicated integration tests.
- **Examples (`examples/`):** Retained minimal smoke and read-only SHA-256 asset checks (`hello/`, `assets/`, `docker.toml`, `submit.star`, `budget.star`); migrated the reusable work-phase shared board (`board.star`, `board/`) into `quant_fleet/`.
- **Release plumbing:** Removed upstream `.github/` release workflows and `dist/` launcher binaries while keeping upstream test suites intact.

### 2. Local Docker NVIDIA GPU Passthrough (`providers/docker/src/lib.rs`)
- Probes host NVIDIA GPUs via `nvidia-smi` and advertises a `gpu` sandbox class alongside the CPU-only `container` class.
- Passes `--gpus=device=0` to `docker create` for GPU-scheduled roles while preserving `--network=none` isolation, cgroup limits, and SHA-256 verified read-only asset mounts.

### 3. Native Aliyun ECS Provider (`providers/aliyun/` + `crates/pumpkin/`)
- Added a pure-Rust Aliyun ECS provider (`ecs.rs`, `oss.rs`, `sign.rs`, `budget.rs`, `userdata.rs`, `lib.rs`, `tests/it.rs`) wired into `crates/pumpkin/` config, placement, run, and reaping paths:
  - **Hybrid placement (`crates/pumpkin/src/config.rs`):** Explicitly permits pairing a local `docker` control-plane provider with a remote `aliyun` compute provider so lightweight agents and the shared board stay local while heavy CPU/GPU jobs burst onto ephemeral Aliyun ECS.
  - **Hard RMB budget gate (`budget.rs`):** Enforces a per-run `budget_cny` spending limit before launching additional instances.
  - **Prebaked GPU image fast-path:** Supports `prebaked_image_id`, `prebaked_docker_image`, and `skip_oss_image_upload = true` to avoid re-uploading large Docker tarballs across regions on every worker start.
  - **OSS-hosted bootstrap stub:** Uploads large UserData bootstrap scripts to private OSS and boots via a compact stub so instances stay well within Aliyun's 16 KB UserData cap even with many SHA-256 assets.
  - **Spot & `NoSpot` support + network confinement:** Supports both Spot and On-Demand (`spot_strategy = "NoSpot"`) classes, locks down worker egress via `iptables` strictly to `gateway_dial`, and cleans up instances via `Sweep` and `pumpkin reap`.

### 4. Extended-Thinking Model Route Timeout (`crates/route/src/upstream.rs`)
- Increased upstream model request timeout to `600s` to support long reasoning turns without premature proxy aborts.

### 5. QuantFleet L2 Governance Layer (`quant_fleet/`)
- Shared multi-agent research board (`board.star`, `board/`), using immutable `docker.io` base-image digests.
- Loopback OpenAI-compatible `agy` bridge (`scripts/agy_chat_bridge.py`), control-plane bootstrapper (`scripts/setup_control_plane.sh`), and prebaked GPU image builder (`scripts/bake_aliyun_gpu_image.py`).
- Generic three-tier zero-trust Starlark workflow template (`tasks/template/`) and sanitized TOML configuration templates (`aliyun_docker_gpu.toml.example`, `aliyun_hybrid_budget.toml.example`).

## Compatibility Note
Upstream `providers/ec2/`, `providers/modal/`, and `deploy/` remain intact so upstream `cargo xtask ci` checks remain merge-compatible with `FrontierCS/Pumpkin`; they add zero runtime overhead when using local Docker or Aliyun configurations.
