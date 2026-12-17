# QuantFleet L2 Workspace

This directory houses the reusable multi-agent governance layer, operational scripts, configuration templates, and generic Starlark workflow templates built on top of the Pumpkin L1 sandbox runtime.

## Core Infrastructure

- [PUMPKIN.star](PUMPKIN.star) — Starlark root marker for `//` labels in QuantFleet workflows.
- [board.star](board.star) + [board/](board/) — Work-phase shared research board (`post` / `send` / `read`) allowing parallel agent roles to coordinate hypotheses and share failure postmortems without touching holdout data.
- [aliyun_hybrid_budget.toml.example](aliyun_hybrid_budget.toml.example) — Hybrid configuration template pairing a local Docker control plane (`control_plane.docker`) with budget-gated ephemeral Aliyun ECS compute (`remote_compute.aliyun` supporting `cpu_worker`, `gpu_spot`, and `gpu_ondemand` classes).
- [aliyun_docker_gpu.toml.example](aliyun_docker_gpu.toml.example) — Single-host Linux x86-64 NVIDIA Docker configuration template.

## Operations Scripts (`scripts/`)

- [scripts/setup_control_plane.sh](scripts/setup_control_plane.sh) — One-shot Ubuntu 24.04 bootstrap for the control-plane host (Docker CE with `containerd-snapshotter`, cgroup verification, `.pumpkin/bin`, gateway IPs).
- [scripts/agy_chat_bridge.py](scripts/agy_chat_bridge.py) — Loopback OpenAI-compatible `/v1/chat/completions` bridge (`127.0.0.1:8000`) translating Pumpkin model route calls into `antigravity --print` with structured tool calling and automatic prompt compaction.
- [scripts/bake_aliyun_gpu_image.py](scripts/bake_aliyun_gpu_image.py) — Snapshots a configured Aliyun GPU ECS instance (`CreateImage`) for `providers/aliyun`'s `prebaked_image_id` fast-path.

## Workflow Templates (`tasks/`)

- [tasks/template/](tasks/template/README.md) — Reference three-tier zero-trust Starlark workflow separating zero-data control-plane agents (`researcher` + `board`), a call-budgeted Tier-1 Dev GPU worker (`dev_worker`), and an unreachable Tier-2 Holdout auditor (`final_auditor`).

## Secret & Data Hygiene

The root [.gitignore](../.gitignore) excludes live configurations, credentials, presigned manifests, and raw data files:
- `quant_fleet/*.toml` (keeping `*.toml.example` tracked) and `quant_fleet/*.key`
- `quant_fleet/tasks/*/assets_manifest.star` and `*_overlay_manifest.star`
- `*.parquet`
