# QuantFleet

**Zero-trust, budget-gated multi-agent orchestration for autonomous research**, forked from [FrontierCS/Pumpkin](https://github.com/FrontierCS/Pumpkin) (branch `quantfleet`; upstream `main` is preserved unmodified).

QuantFleet extends Pumpkin's Starlark sandbox runtime with local NVIDIA GPU passthrough, a native Aliyun ECS compute provider with hard RMB budget enforcement, prebaked GPU image fast-starts, and hybrid control-plane / compute-plane placement so autonomous coding agents can iterate on GPU workloads without ever accessing holdout datasets, cloud credentials, or unbounded compute budgets.

## Architecture: Hybrid Control / Compute Split

QuantFleet cleanly separates zero-data agent reasoning (control plane) from ephemeral GPU evaluation (compute plane) behind Pumpkin's authenticated Starlark grant boundary:

```text
  Control Plane (local Docker, 0 dataset bytes)
  ┌─────────────────────────────────────────────────────────────────────┐
  │  pumpkin driver  ──►  board.star (shared hypothesis & audit log)    │
  │        │                                                            │
  │        ├──► agent role A  ─┐                                        │
  │        ├──► agent role B  ─┼──► Model Route Proxy (0 keys in box)   │
  │        └──► agent role C  ─┘    (direct API or loopback agy bridge) │
  └─────────────────────────┬───────────────────────────────────────────┘
                            │ Starlark RPC grants (`dev_eval`, `final`)
                            ▼  (hard `budget_cny` gate + auto-Sweep)
  Compute Plane (local NVIDIA GPU Docker OR ephemeral Aliyun ECS)
  ┌─────────────────────────────────────────────────────────────────────┐
  │  Tier 1: dev_worker (Dev split only, SHA-256 RO OSS assets)         │
  │    • Ephemeral per-call or lease sandbox (`--network=none`)         │
  │    • Strict call-count and cumulative-time quotas                   │
  │                                                                     │
  │  Tier 2: final_auditor (Holdout split only, unreachable by agents)  │
  │    • Invoked ONLY by Pumpkin's `final` hook after all agents exit   │
  │    • Independent verification & immutable run record                │
  └─────────────────────────────────────────────────────────────────────┘
```

### Core Framework Capabilities

- **Three-tier physical data isolation.** Agent sandboxes run with `--network=none` and mount zero dataset partitions. Tier-1 evaluation sandboxes mount only read-only SHA-256 verified Dev assets; Tier-2 holdout auditors mount separate Holdout assets and have no agent-callable grant.
- **Native Aliyun ECS provider (`providers/aliyun/`).** Pure-Rust Aliyun ECS V2 RPC & OSS V1 pre-signing provider supporting:
  - **Hard RMB budget gate (`budget.rs`):** Refuses new ECS launches once cumulative estimated spend reaches `budget_cny`.
  - **Prebaked GPU image fast-path (`prebaked_image_id` + `prebaked_docker_image` + `skip_oss_image_upload`):** Launches prewarmed GPU workers in ~20–25 seconds with zero cross-region Docker tarball upload.
  - **OSS-hosted UserData bootstrap (`userdata.rs`, `oss.rs`):** Keeps ECS UserData compact even when mounting dozens of SHA-256 pinned read-only data assets.
  - **Spot + On-Demand (`NoSpot`) classes & guaranteed cleanup:** Confines worker egress via `iptables` strictly to the control-plane gateway IP:port and deletes instances automatically via Pumpkin `Sweep`.
- **Local NVIDIA GPU passthrough (`providers/docker/`).** Detects host GPUs via `nvidia-smi`, advertises a `gpu` sandbox class, and passes `--gpus=device=0` while preserving `--network=none` and SHA-256 read-only assets.
- **Extended-thinking route support & loopback bridge.** Raises model upstream timeout (`crates/route/`) to `600s` for deep-reasoning turns and includes `quant_fleet/scripts/agy_chat_bridge.py` for OpenAI-compatible loopback routing with automatic prompt compaction.
- **Shared multi-agent research board (`quant_fleet/board.star`).** Work-phase message board (`post` / `send` / `read`) allowing parallel agent roles to coordinate hypotheses and share postmortems.

## Quickstart

### 1. Build & Verify the Sandbox Runtime (`hello` smoke test)

On Linux x86-64 with Rust (`rust-toolchain.toml`) and Docker:

```console
$ git clone https://github.com/zhxieml/QuantFleet && cd QuantFleet
$ git checkout quantfleet
$ cargo build --release -p pumpkin
$ ./target/release/pumpkin run examples/hello/task.star --config examples/docker.toml --wait
```

An agent submits a greeting, and the final call returns its byte and line counts. The run's summary includes this line, where the ID and record path vary:

<!-- snapshot: hello-summary -->

<!-- prettier-ignore -->
```text
pumpkin: run <id> finished with a result (bytes=6 lines=1); its record is <path>
```

<!-- endsnapshot -->

Inspect any run record in a browser with `./target/release/pumpkin view --runs .pumpkin/runs`.

### 2. Deploy Hybrid Control-Plane + Ephemeral Aliyun GPU Compute

1. **Bootstrap the control-plane host** (Docker CE, containerd-snapshotter, `.pumpkin/bin`, gateway IPs):
   ```console
   $ bash quant_fleet/scripts/setup_control_plane.sh
   ```
2. **Optional — start the loopback model bridge** (`127.0.0.1:8000`, keeping credentials outside sandboxes):
   ```console
   $ python3 quant_fleet/scripts/agy_chat_bridge.py --port 8000 --key-file /opt/agy_bridge/bridge.key
   ```
3. **Optional — snapshot a prebaked Aliyun GPU image** for fast cold starts:
   ```console
   $ python3 quant_fleet/scripts/bake_aliyun_gpu_image.py --region cn-shanghai --instance-id i-xxxx --dry-run
   ```
4. **Configure your host TOML** from [quant_fleet/aliyun_hybrid_budget.toml.example](quant_fleet/aliyun_hybrid_budget.toml.example) (or [quant_fleet/aliyun_docker_gpu.toml.example](quant_fleet/aliyun_docker_gpu.toml.example) for single-host NVIDIA Docker).
5. **Adapt the 3-tier Starlark workflow template** in [quant_fleet/tasks/template/](quant_fleet/tasks/template/README.md) to your own datasets and evaluation scripts, then validate and run:
   ```console
   $ pumpkin check quant_fleet/tasks/template/task.star --config quant_fleet/aliyun_hybrid_budget.toml
   $ pumpkin run quant_fleet/tasks/template/task.star --config quant_fleet/aliyun_hybrid_budget.toml --arg budget=6 --wait
   ```

## Repository Layout

```text
QuantFleet/
├── providers/
│   ├── aliyun/          # Native Aliyun ECS provider (ECS/OSS signing, RMB budget gate, prebaked fast-path, Sweep)
│   └── docker/          # Local Docker provider with NVIDIA GPU detection & passthrough
├── crates/              # Core Pumpkin L1 runtime, Starlark compiler, 600s model route proxy, immutable record store
├── library/harness/     # Bundled coding-agent harnesses: agy, claude_code, codex
├── quant_fleet/         # QuantFleet L2 orchestration layer (see quant_fleet/README.md)
│   ├── board.star       # Shared multi-agent hypothesis & postmortem board
│   ├── scripts/         # agy_chat_bridge.py, bake_aliyun_gpu_image.py, setup_control_plane.sh
│   └── tasks/template/  # Generic three-tier zero-trust workflow template
├── examples/            # Minimal local Docker verification tasks (`hello/`, `assets/`)
├── QUANTFLEET_FORK.md   # Engineering changelog vs. upstream FrontierCS/Pumpkin
└── docs/                # Upstream Pumpkin Starlark, provider, workflow, and architecture guides
```

## Documentation & Attribution

- **Fork Engineering Log:** [QUANTFLEET_FORK.md](QUANTFLEET_FORK.md)
- **QuantFleet L2 Workspace Guide:** [quant_fleet/README.md](quant_fleet/README.md)
- **Three-Tier Workflow Template:** [quant_fleet/tasks/template/README.md](quant_fleet/tasks/template/README.md)
- **Upstream Pumpkin Guides:** [Starlark Language](docs/language.md), [Workflows](docs/workflows.md), [Providers](docs/providers.md), [Model Routes](docs/models.md), [Architecture](docs/architecture.md), and [Glossary](docs/glossary.md)

QuantFleet is forked from [FrontierCS/Pumpkin](https://github.com/FrontierCS/Pumpkin). All core sandbox confinement, Starlark IR, and immutable run-record mechanisms remain credited to the Pumpkin authors.
