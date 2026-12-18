# Kirra documentation — start here

About 260 documents live under `docs/`. This page says which to read first and
where each kind of document lives. Out-of-date documents are in
[`archive/`](archive/).

## Start here

| Read | For |
|---|---|
| [`../README.md`](../README.md) | What Kirra is, how to build, run and test it |
| [`../CLAUDE.md`](../CLAUDE.md) | The 13 security invariants and the doer-checker rules — read before changing code |
| [`../ARCHITECTURE.md`](../ARCHITECTURE.md) | The architecture in about five pages: layers, the command path, the trust path, which crate owns what |
| [`KIRRA_REFERENCE.md`](KIRRA_REFERENCE.md) | Engineering reference: module map, crates, route authorization matrix, env vars, constants, algorithms |
| [`ARCHITECTURE_STACK.md`](ARCHITECTURE_STACK.md) | Technology by technology: QNX, iceoryx2, PTP, Zenoh, accelerators |
| [`adr/`](adr/) | Architecture decision records — why things are the way they are |
| [`VERSIONING_POLICY.md`](VERSIONING_POLICY.md) | Versioning, MSRV and deprecation rules |

## By area

| Folder / doc | What's there |
|---|---|
| [`safety/`](safety/) | The safety case. Start at [`safety/SAFETY_CASE_INDEX.md`](safety/SAFETY_CASE_INDEX.md); also HARA, ASIL decomposition, assumptions of use, coding guidelines, standards mappings |
| [`hardware/`](hardware/) | R2 robot bring-up and runbooks: drive, localization, camera memory, voice, OTA, Jetson setup |
| [`design/`](design/) | Kirra World design. Start at [`design/WM_DECISIONS.md`](design/WM_DECISIONS.md) (one-page decisions and status; open work is tracked as [`kirra-world` issues](https://github.com/kirra-systems/kirra-runtime-sdk/issues?q=is%3Aopen+label%3Akirra-world)); the full log is `WM_SCOPE.md`, the blueprint `WORLD_MODEL_ARCHITECTURE.md` |
| [`testing/`](testing/) | Simulators (CARLA, Gazebo), drive sessions, Orin stack bring-up, mutation baseline |
| [`ota/`](ota/) | Over-the-air update design (A/B slots, Uptane) and drills |
| [`deployment/`](deployment/) | High-availability topology |
| [`rabbit/`](rabbit/) | Rabbit voice lines and scanner protocol |
| [`releases/`](releases/) | Release notes |
| [`roadmap/`](roadmap/) | Product execution plan and integration roadmaps |
| [`analysis/`](analysis/) | Gap analyses and benchmark reviews (point-in-time; check dates) |
| [`evidence/`](evidence/) | Raw measurement artifacts behind Kirra World persistence claims |
| [`incidents/`](incidents/) | Incident write-ups |
| `v1_*.md` | Kirra v1.0.0 specifications (security invariants, route matrix, DR drill, TPM proof). Still cited by the safety case; the current versions are in `KIRRA_REFERENCE.md` and `safety/` |

## Topic guides in this folder

| Doc | Topic |
|---|---|
| [`CONTRACT_PROFILES.md`](CONTRACT_PROFILES.md) | Per-vehicle-class kinematic contracts (normative numbers) |
| [`REPLAY_INCIDENT_RECONSTRUCTION.md`](REPLAY_INCIDENT_RECONSTRUCTION.md) | Deterministic replay of a captured session |
| [`CONSOLE_RUNBOOK.md`](CONSOLE_RUNBOOK.md) | Operator console demo |
| [`diagnostics.md`](diagnostics.md) | The `kirra_doctor` robot diagnostics framework |
| [`ROBOT_COMMAND_LANGUAGE.md`](ROBOT_COMMAND_LANGUAGE.md) | Spoken commands as state transitions |
| [`KIRRA_ENGINEERING_ASSISTANT.md`](KIRRA_ENGINEERING_ASSISTANT.md) | The engineering assistant (Rabbit Q&A) |
| [`llm_integration_guide.md`](llm_integration_guide.md), [`action_filter.md`](action_filter.md) | Putting an LLM in front of actuators safely |
| [`protocol_adapters.md`](protocol_adapters.md), [`multi_asset_fabric.md`](multi_asset_fabric.md) | Industrial protocols and the multi-asset fabric |
| [`ros2_interlock.md`](ros2_interlock.md), [`kinematics_envelope_protection.md`](kinematics_envelope_protection.md) | ROS 2 interlock and the kinematic envelope |
| [`LEARNING_LOOP_ARCHITECTURE.md`](LEARNING_LOOP_ARCHITECTURE.md), [`CAPTURE_PIPELINE_SPEC.md`](CAPTURE_PIPELINE_SPEC.md), [`COLLECTOR_DESIGN.md`](COLLECTOR_DESIGN.md) | The learning loop: capture, collect, train |
| [`PERFORMANCE_BUILD_TUNING.md`](PERFORMANCE_BUILD_TUNING.md), [`COMMIT_SIGNING.md`](COMMIT_SIGNING.md) | Build tuning; commit signing |
| [`MARKET_AUTONOMOUS_SERVICES.md`](MARKET_AUTONOMOUS_SERVICES.md), [`COMPETITIVE_ROADMAP.md`](COMPETITIVE_ROADMAP.md), [`COMPETITIVE_PLANNER_ANALYSIS.md`](COMPETITIVE_PLANNER_ANALYSIS.md), [`COMPETITIVE_STACK_GAP_ANALYSIS.md`](COMPETITIVE_STACK_GAP_ANALYSIS.md) | Market and competitive positioning (decide nothing) |
| [`TRIG_PRECALC_TOUR.md`](TRIG_PRECALC_TOUR.md) | A teaching tour of the maths in the codebase |
