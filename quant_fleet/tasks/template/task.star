"""Reference three-tier QuantFleet workflow template.

Demonstrates:
  - Tier 0: Zero-data agent container(s) on the control plane + shared `//board.star`
  - Tier 1: Budget-capped GPU `dev_worker` mounting read-only SHA-256 `DEV_FILES`
  - Tier 2: Unreachable `final_auditor` mounting read-only SHA-256 `HOLDOUT_FILES`

Copy `assets_manifest.star.example` -> `assets_manifest.star` and add your own
`Dockerfile.agent` / `Dockerfile.gpu` before running with `pumpkin check` / `pumpkin run`.
"""

load("//board.star", "BOARD_GRANTS", "board")
load("//tasks/template/assets_manifest.star", "DEV_FILES", "HOLDOUT_FILES")
load("//tasks/template/ops.star", "audit_holdout", "eval_dev", "submit")

BUDGET = arg("budget", int, default = 6)
MODEL = arg("model", str, default = "gemini-4-neon-xhigh")
GPU_MODEL = arg("gpu_model", str, default = "NVIDIA A10")

AGENT_USER = {"uid": 1000, "gid": 1000}
WORKER_USER = {"uid": 65532, "gid": 65532}

AGENT_IMAGE = image("Dockerfile.agent")
GPU_IMAGE = image("Dockerfile.gpu")

AGENT_GRANTS = BOARD_GRANTS + [
    {
        "name": "dev_eval",
        "help": "Evaluate one candidate on Tier-1 Dev GPU sandbox (capped at {} calls).".format(BUDGET),
        "job": {
            "target": "dev_worker",
            "body": eval_dev,
            "payload_max_bytes": 256 * KiB,
            "calls": BUDGET,
            "call_timeout_seconds": 1800,
            "cumulative_seconds": BUDGET * 1800,
        },
    },
    {
        "name": "submit",
        "help": "Submit candidate bundle for the unreachable Tier-2 Holdout audit.",
        "now": {"body": submit, "payload_max_bytes": 256 * KiB},
    },
]

workflow(
    name = "quant_fleet/template",
    deadline_seconds = 14400,
    roles = [
        board(["researcher"], WORKER_USER),
        {
            "name": "researcher",
            "image": AGENT_IMAGE,
            "user": AGENT_USER,
            "needs": {"cpu_millis": 2000, "memory_bytes": 4 * GiB},
            "runtime": {"agent": {
                "command": {
                    "argv": ["python3", "/opt/scripts/agent_loop.py", "--budget", str(BUDGET)],
                    "cwd": "/workspace",
                    "env": ["MODEL_NAME=" + MODEL, "MODEL_BASE_URL=" + MODEL_URL],
                },
                "egress": {"model": [{"api": "chat_completions", "models": [MODEL]}]},
                "finalize_grace_seconds": 60,
                "grants": AGENT_GRANTS,
            }},
        },
        {
            "name": "dev_worker",
            "image": GPU_IMAGE,
            "user": WORKER_USER,
            "assets": [{"path": "/opt/data_dev", "files": DEV_FILES}],
            "needs": {"cpu_millis": 8000, "memory_bytes": 32 * GiB, "gpu": {"count": 1, "model": GPU_MODEL}},
            "runtime": {"target": {"cwd": "/work"}},
        },
        {
            "name": "final_auditor",
            "image": GPU_IMAGE,
            "user": WORKER_USER,
            "assets": [{"path": "/opt/data_holdout", "files": HOLDOUT_FILES}],
            "needs": {"cpu_millis": 8000, "memory_bytes": 32 * GiB, "gpu": {"count": 1, "model": GPU_MODEL}},
            "runtime": {"target": {"cwd": "/work"}},
        },
    ],
    final = {
        "target": "final_auditor",
        "body": audit_holdout,
        "payload_max_bytes": 512 * KiB,
        "timeout_seconds": 3600,
    },
)
