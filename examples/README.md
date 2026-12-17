# QuantFleet Examples

Minimal reference tasks retained from upstream Pumpkin for local Docker smoke-testing and read-only asset verification. Quant-specific workflows live under [`quant_fleet/`](../quant_fleet/README.md).

| Entry file | Workflow | Needs |
| --- | --- | --- |
| [hello/task.star](hello/task.star) | A shell agent calls the `count` job and submits a greeting. The final call counts its bytes and lines. | Docker |
| [assets/task.star](assets/task.star) | Checks pinned read-only SHA-256 assets mounted inside sandboxes (pattern used to mount read-only market datasets). | Docker |

Run locally after building with `cargo xtask build`:

```sh
.pumpkin/bin/pumpkin check examples/hello/task.star --config examples/docker.toml &&
.pumpkin/bin/pumpkin run examples/hello/task.star --config examples/docker.toml --wait
```
