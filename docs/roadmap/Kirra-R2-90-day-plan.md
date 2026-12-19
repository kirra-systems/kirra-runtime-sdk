# Kirra R2 | 90 days to a repeatable demonstration
December 19, 2026 – March 18, 2027 · Proposed engineering targets · Initial status **blocked for motion**

**Goal** — A second operator can start R2, ask Mick about a previously observed cup, and review evidence showing why R2 allowed or refused a request. Keep new feature development on hold except for fixes needed to demonstrate and measure this sequence.

## First session · December 19
Keep propulsion physically inhibited. Preserve the current installation and backup. Leave the camera on domain 29 and the operational ROS graph on 28. Record current state before restarting anything.

1. Identify the running ROS package and verifier binary, installed versions, service restart counts and last errors. Compare against runtime checkout 08cf855b and bench checkout a1e8e781. Record paths and hashes only. Never collect token values.
2. Reproduce the sensor monitor exception using Humble diagnostic messages in isolation. Apply the candidate patch to a disposable checkout, rebuild kirra_safety and repeat. Check OK, WARN, ERROR and STALE, unrelated sensor names, malformed input, continued callbacks and documented recovery behavior. Confirm a matched error actually reaches the downstream consumer.
3. Trace the posture subscriber credential from service configuration through launch to the client. The verifier reported HTTP 401 with no recognized token. Verify the required scope and use a dedicated least-privilege credential. Keep secrets out of ROS parameter dumps, logs and shell history. Test valid access, rejection of missing credentials and recovery after interruption. Confirm fresh events reach the subscriber across multiple 5-second cache windows.
4. Stop the session with a recorded result for each check. If a check fails, keep the previous installation intact and retain the failing trace. Do not promote the bench build on the strength of host tests alone.

## Milestones

| Window | Work | Proposed exit evidence |
|---|---|---|
| Days 1–7 · Dec 19–25 | Restore diagnostics and posture delivery. Check disk growth, camera ownership and watchdog behavior. | A 30-minute stationary run with fresh authenticated posture, sensor health updates, zero unexpected restarts and no recurrence of the UVC log flood. |
| Days 8–30 · Dec 26–Jan 17 | Pin a reference build. Verify startup order, configuration, rollback, camera mount and LiDAR transform. Relocalize after moving R2. | Three consecutive supervised cold starts and an eight-hour stationary soak. Record every restart, free-space trend, time to readiness and measured pose error at surveyed points. Agree on tolerances before testing. |
| Days 31–60 · Jan 18–Feb 16 | Exercise failures first in simulation and on a bench with propulsion isolated. Repeat under normal and loaded conditions. | Each scenario has expected behavior, observed response, reason, timing and recovery evidence. Review all failures and missing observations before any powered trial. |
| Days 61–90 · Feb 17–Mar 18 | Validate red cup memory and Mick's answers. Rehearse the complete sequence with a second operator. | Three repeatable runs with positive and negative controls, saved evidence and accurate last-seen answers. Include physical navigation only after separate review and authorization. Otherwise show navigation in simulation and label it. |

## Fault evidence checklist

| Scenario | Observation to capture |
|---|---|
| Missing or stale sensor data | Which monitor detected the loss, when it reached the decision path and whether dependent actions were withheld |
| Stale posture or interrupted stream | Last fresh update, expiry, actual decision and conditions for recovery |
| Missing authorization or expired command | Refusal source and reason, no accepted actuation, corresponding audit entry |
| Unsafe planner request | Independent policy verdict, downstream result and matching identifiers |
| Storage pressure or watchdog failure | Isolated test only. Record degraded behavior, restart outcome and audit continuity. Never fill the live root filesystem. |
| Obstacle during approach | Simulation first. Distinguish decision latency, command delivery and independently observed physical stop. |

Set acceptance limits from the applicable reviewed requirements before each trial. Missing timing endpoints or ambiguous clock alignment mean **inconclusive**. A software denial alone cannot establish stopping distance. Keep a separate record of any physical trial, operator, independent stop provision and approved test area.

## Cup memory acceptance

- Retain the 0.70 detector threshold for the baseline. The 3.17 ft reading came from a color mask. It establishes a useful depth sample, not semantic recognition. Record paired raw frames, predicted boxes, confidence, depth validity and tape measurements.
- Compare the same cup at fixed ranges and angles against a red non-cup, empty scene, missing depth and stale or mismatched pose. Count correct observations, misses and false writes separately. Require zero false writes in the demonstration controls.
- Verify the map ID, pose timestamps and actual mount offsets. Reconcile the previously reported zero horizontal LiDAR offset with the rear-wheel odometry reference. Do not use example place coordinates. Use a disposable inbox and database first.
- Confirm an observed cup produces a traceable sighting. Remove the cup and restart the memory service. Mick should report the last verified location and time, acknowledge uncertainty about the present, and decline an unsupported destination. Test a new map separately.

## Run record

Run ID / date / operator / hardware / commit and binary hashes / configuration digest / model hash / map ID / domain / expected outcome and bound / observed outcome / timestamps and clock source / refusal source / audit ID / evidence paths / pass, fail or inconclusive / next action.

## Starting evidence and references

The Jetson logs show 17 verifier tests passed and a verified database backup. A newer verifier advanced posture generation, while the subscriber encountered 401 responses. The monitor crashed comparing bytes with an integer. Recheck all three on the live system.

Offline work on Dec 18 included 21 local timing and evidence-tool unit tests and 19 isolated callback cases. The candidate patch treats unknown levels as faults for matching sensors. Review that decision in the integration test. No live rollout or safety certification is implied.

Repository references at [a1e8e781](https://github.com/kirra-systems/kirra-runtime-sdk/tree/a1e8e7813c07d4c649e2443cf36e8edc982e19fd) include docs/hardware/R2_LOCALIZATION.md, docs/hardware/KIRRA_WORLD_BRINGUP.md and docs/hardware/R2_FLOOR_EVIDENCE_RUNBOOK.md. Reuse the refusal, verdict latency and evidence bundle tools after checking the deployed revision and prerequisites.
