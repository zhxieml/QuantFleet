#!/usr/bin/env python3
"""Create a prebaked Aliyun ECS GPU Custom Image (`CreateImage`) for fast worker cold starts.

Prebakes NVIDIA driver + Docker + a base GPU container image + static `sandboxd` into an
Aliyun Custom Image so `providers/aliyun`'s `prebaked_image_id` fast-path skips uploading
large container tarballs across regions on every ephemeral worker launch (only fetching
SHA-256 verified read-only data assets over internal OSS).

Usage (run after an instance has your prewarmed Docker image and `/opt/pumpkin/sandboxd` staged):
  python3 quant_fleet/scripts/bake_aliyun_gpu_image.py \
      --region cn-shanghai \
      --instance-id i-xxxxxxxxxxxxxxxxxxxx \
      --image-name qf-gpu-worker-v1 \
      --dry-run
"""

from __future__ import annotations

import argparse
import json
import subprocess


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--region", default="cn-shanghai")
    ap.add_argument("--instance-id", required=True)
    ap.add_argument("--image-name", default="qf-gpu-worker-v1")
    ap.add_argument("--description", default="QuantFleet prebaked GPU worker image (Docker + CUDA + sandboxd)")
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args()

    cmd = [
        "aliyun",
        "ecs",
        "CreateImage",
        "--RegionId",
        args.region,
        "--InstanceId",
        args.instance_id,
        "--ImageName",
        args.image_name,
        "--Description",
        args.description,
    ]
    if args.dry_run:
        print("DRY-RUN command:")
        print(" ".join(cmd))
        return 0

    out = subprocess.check_output(cmd, text=True)
    data = json.loads(out)
    image_id = data.get("ImageId")
    print(json.dumps({"ImageId": image_id, "RegionId": args.region, "ImageName": args.image_name}, indent=2))
    print(f'\nAdd to your `[providers.<name>.aliyun.classes.<class>]`:\n  prebaked_image_id = "{image_id}"')
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
