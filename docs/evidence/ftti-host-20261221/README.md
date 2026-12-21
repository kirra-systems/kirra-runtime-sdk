# R2 floor run — ftti-host-20261221

| | |
|---|---|
| **Captured** | 2026-12-21T15:55:06Z on `vm` |
| **Commit** | `527d372ee6911b9fa3ee38c98b62253c5282c389` |
| **Evidence status** | `PENDING-REVIEW` — fill in the observations below, then review |

> Kirra is designed in alignment with ISO 26262 ASIL-D requirements and IEC 61508
> SIL 3 requirements. Independent third-party assessment has not yet been
> performed.

## Contents

- `ENVIRONMENT.txt`
- `GIT_COMMIT`
- `RUN_PARAMETERS.txt`
- `ftti/FTTI_REPORT.md`
- `ftti/ftti_summary.json`
- `ftti/ftti_trials.csv`
- `MANIFEST.json`
- `README.md`
- `SHA256SUMS`

## Fault-to-safe-stop timing (tests/ftti_campaign.rs)

HOST-INDICATIVE (virtual-time latencies; host step times are not WCET). Full table, definitions and histograms: `ftti/FTTI_REPORT.md`.

| Fault class | n | Fault → detect max ms | Budget | Fault → zero max ms | Bound | Result |
|---|---|---|---|---|---|---|
| stale_sensor | 100 | 2098 | 2100 | 3493 | 3500 | PASS |
| torn_shm_frame | 500 | 99 | 100 | 1399 | 1500 | PASS |
| stalled_planner | 500 | 99 | 100 | 1399 | 1500 | PASS |
| missed_release | 500 | 399 | 400 | 1399 | 1400 | PASS |
| stale_posture_cache | 500 | 5099 | 5100 | 6399 | 6500 | PASS |

## Observations (fill in at the robot)

- What the robot did during each refusal (it should not have moved):
- Anything unexpected:
