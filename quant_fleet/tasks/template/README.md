# Three-Tier Isolated Research Workflow Template

This template demonstrates the core **QuantFleet** isolation pattern for autonomous ML / quantitative research workflows:

1. **Tier 0 — Control-Plane Agents (`agent` + `board`)**: Run on lightweight local CPU sandboxes with `--network=none` and **zero dataset mounts**. Multiple specialist agents coordinate via [//board.star](../../board.star) and submit candidate artifacts through Starlark grants.
2. **Tier 1 — Budgeted Dev Evaluator (`dev_worker`)**: Launches on-demand GPU sandboxes (local NVIDIA Docker or ephemeral Aliyun ECS) mounting only the **Tier-1 Dev** read-only SHA-256 asset split (`/opt/data_dev`), capped by a hard `calls` budget (`--arg budget=6`).
3. **Tier 2 — Unreachable Holdout Auditor (`final_auditor`)**: Mounts the **Tier-2 Holdout** read-only SHA-256 asset split (`/opt/data_holdout`) and has **no agent grant**. It executes exclusively via Pumpkin's `final` hook after all agents exit.

## Adapting This Template to Your Own Dataset

1. Copy `assets_manifest.star.example` to `assets_manifest.star` (gitignored) and populate `DEV_FILES` / `HOLDOUT_FILES` with SHA-256 pinned read-only URLs (e.g., private OSS presigned URLs).
2. Provide your own `Dockerfile.agent` and `Dockerfile.gpu` containing your agent driver, evaluation script (`/opt/scripts/eval_dev.py`), and holdout auditor (`/opt/scripts/audit_holdout.py`).
3. Validate and run:
   ```console
   $ pumpkin check quant_fleet/tasks/template/task.star --config quant_fleet/aliyun_hybrid_budget.toml
   $ pumpkin run quant_fleet/tasks/template/task.star --config quant_fleet/aliyun_hybrid_budget.toml --arg budget=6 --wait
   ```
