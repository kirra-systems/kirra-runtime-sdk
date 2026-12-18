# Frozen areas

**Status:** Active · **Decided:** 2026-12-18 (Justin, focus plan "Priority 3")

An area is **frozen** when no customer or target needs it yet. Freezing keeps the
code and takes it off the per-PR path:

- **No new features.** Fixes that keep it building are fine; new work waits for a thaw.
- **Weekly CI, not per-PR.** Its jobs live in
  [`.github/workflows/frozen-weekly.yml`](../.github/workflows/frozen-weekly.yml)
  (Monday 04:41 UTC, plus manual `workflow_dispatch`). A PR that edits a frozen
  area's own files still triggers that workflow through its `paths:` filter.
- **Nothing is deleted.** Every job was moved verbatim, under the same job id.

| Area | Where | Weekly job(s) | Why frozen |
|---|---|---|---|
| QNX partition harness | `tools/qnx-rtm-harness`, `scripts/build_qnx_judge_artifact.sh` | `qnx-governor-artifact` | No QNX target or customer yet. Releases still build, reproducibility-check and sign the QNX judge artifact (`release.yml` `qnx-artifact`). |
| iceoryx2 carrier | `tools/iceoryx2-spike` | `iceoryx2-spike` | Same; the in-line shared-memory path already exists. (Its `cargo fmt --check` stays in the per-PR rustfmt gate.) |
| WASM verdict | `tools/wasm-verdict` | `wasm-verdict` (new; it had no CI lane before) | No consumer beyond the website's committed `verdict.wasm`. |
| Postgres HA backend | `kirra-persistence` `postgres` feature, root `postgres` feature | `postgres-conformance` | #1030 is complete; single-robot pilots run on SQLite. |
| Extra inference backends | `parko/crates/parko-openvino`, `parko/crates/parko-tensorrt` | `parko-openvino`, `parko-tensorrt` | ONNX Runtime covers the Orin. |

Still per-PR on purpose: the workspace-wide `msrv` and `parko-clippy` lanes keep
compiling `parko-openvino` and `parko-tensorrt` (no runtime needed), and the
`ros2-adapter-build` job still builds the `parko_ros2_node` binary with
`tensorrt-backend`. Those are cheap and keep the code from rotting between weekly runs.

Not frozen: the industrial adapters (`crates/kirra-industrial`). That depends on the
first-market choice, which is still open.

## Thawing an area

Move its job(s) from `frozen-weekly.yml` back into `ci.yml`, drop its `paths:` entries
and its row above, and remove the "Frozen" note from its README. If a website
evidence chip cites the job, `python3 ci/check_website_citations.py --fix` repoints it.
