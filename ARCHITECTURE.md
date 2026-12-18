# Architecture — Kirra OS

A navigable overview of how Kirra OS is put together and where authority
lives. It **decides nothing**: every rule below is owned by an ADR, a
specification, or code, and is linked to that owner.

Read it in order: the picture (§1), the two paths that matter — a command
(§2) and a node's trust (§3) — and which crate owns what (§4). Sections 5 to
16 are reference: each takes one concern and points at its owner.

For the technology-by-technology integration narrative — QNX, iceoryx2, PTP,
Zenoh, tracing, accelerators — the authoritative document is
[`docs/ARCHITECTURE_STACK.md`](docs/ARCHITECTURE_STACK.md). For types, routes,
constants and environment variables, see
[`docs/KIRRA_REFERENCE.md`](docs/KIRRA_REFERENCE.md). This page duplicates
neither.

---

## 1. The picture

**A planner (the doer) proposes; Kirra (the checker) bounds.** Everything is
arranged so that the components that are clever are not the components that
are trusted.

```
 AUTONOMY GUEST — untrusted, assumed fallible
 ┌──────────────────────────────────────────────────────────────────────────┐
 │  Human ─text/voice─▶ Mick ─typed intent─▶ Occy (or any doer)             │
 │                       ▲                    ▲    │ proposal               │
 │       "where is X?" ──┘                    │    │ (trajectory / Twist)   │
 │  Kirra World: explanations only,           │    │                        │
 │  never read by the checker                 │    │                        │
 │        Taj perception: corridor + objects ─┘    │                        │
 └─────────────────────────────────────────────────│────────────────────────┘
 ══ SAFETY BOUNDARY: typed contracts · authentication · freshness · frame ═══
 ┌─────────────────────────────────────────────────▼────────────────────────┐
 │ SAFETY PARTITION — the trusted checker                                   │
 │                                                                          │
 │  trust path (§3)                         command path (§2)               │
 │  attest node ─▶ node status              posture gate ◀── posture cache  │
 │       ─▶ DAG fleet posture ─▶ cache ──▶    ─▶ scope check                │
 │                                            ─▶ kinematic envelope /       │
 │                                               trajectory checker         │
 │                                            ─▶ audit chain (fail-closed)  │
 │                                            ─▶ release token over bytes   │
 └─────────────────────────────────────────────────│────────────────────────┘
 ══ AUTHORITY BOUNDARY: a signed release token, verified at the edge ════════
 ┌─────────────────────────────────────────────────▼────────────────────────┐
 │ PHYSICAL EDGE — verifying consumer: verify token, then actuate,          │
 │ otherwise safe stop                                                      │
 └──────────────────────────────────────────────────────────────────────────┘
```

**Autonomy guest** — throughput-optimized and *assumed fallible*. Language,
planning, perception and memory live here. The value claim is precise: even a
fully compromised guest cannot actuate, because authority lives only on the
far side of the boundary.

**Safety boundary** — where untrusted input becomes checked input. On the
partitioned target it is a fixed-size, versioned, pointer-free `#[repr(C)]`
region, not a transport endpoint: the contract is the layout, not the library.
→ [`docs/safety/HYPERVISOR_CONTRACT_CHANNEL.md`](docs/safety/HYPERVISOR_CONTRACT_CHANNEL.md) §2,
[`docs/adr/0006-governor-transport-iceoryx2.md`](docs/adr/0006-governor-transport-iceoryx2.md) Clause 2

**Safety partition** — the governor, verifier and checker. Every dependency
must justify itself into the trusted computing base: frozen contracts,
zero-alloc hot paths, minimal TCB.

**Physical edge** — the only place a command becomes motion, and it acts only
on a release token it has verified itself.

→ Full narrative: [`docs/ARCHITECTURE_STACK.md`](docs/ARCHITECTURE_STACK.md) §2

> **Maturity.** The three-domain model is decided and specified; the QNX
> partition form is **pending hardware**. `ARCHITECTURE_STACK.md` §5 carries
> the per-technology status table, and nothing on-target is verified until the
> QNX deployment and measurement work lands. The host-side governor, verifier
> and attestation path are built and tested today, and the R2 robot drives
> through the command path in §2.

---

## 2. The command path

How one motion command travels on the R2 today. Each step is a narrowing:
language enters at the top, and only an authorized, bounded command reaches the
motors. Refusing a new request is not the same as stopping: a refused intent
(steps 1–2) leaves the doer's current goal as it was. From step 3 on, a refusal
stops the robot, and if valid release tokens stop arriving at all, the motor
consumer ramps to zero after its liveness deadline. Nothing ever falls back to
the last good command.
→ [`docs/adr/0033-actuation-authority-ros-r2-topology.md`](docs/adr/0033-actuation-authority-ros-r2-topology.md)

| # | Step | What it does | Owner |
|---|---|---|---|
| 1 | **Mick** | Turns words into a typed intent through one fail-closed parser. An intent may carry numbers the model proposed (a `GoTo` point, a speed preference); they are **untrusted proposals**, checked downstream like any doer output. Mick never builds a velocity command or a token. | [`crates/kirra-sidecars/`](crates/kirra-sidecars/) (`mick_service`), [`robot/`](robot/) (Rabbit) |
| 2 | **Occy (doer)** | Grounds the intent into a proposal and publishes it on `/cmd_vel_raw` as an evidence-bound envelope (velocities + the perception frame and profile they were made against). | [`crates/kirra-planner/`](crates/kirra-planner/), `ros2_ws/src/kirra_safety/kirra_safety/occy_doer.py` |
| 3 | **Interceptor** | Parses the envelope fail-closed and POSTs it, with the consumer's boot epoch, to the verifier. Timeout, error or non-200 → stop. | `ros2_ws/src/kirra_safety/kirra_safety/cmd_vel_interceptor.py` |
| 4 | **Posture gate** | Classifies the request (`classify_http_command`) and asks `should_route_command(cache, now_ms, command)`. `Unknown` is denied in every posture; a stale cache or `LockedOut` denies with 503. Runs first, before auth. | `src/gateway/policy_layer.rs` (`enforce_posture_routing`), `src/posture_cache.rs`, [`crates/kirra-policy-types/`](crates/kirra-policy-types/) |
| 5 | **Scope check** | `SCOPE_ACTUATOR_COMMAND`: the admin token or an `operator` principal, compared in constant time. Absent root token → 503. | `src/authz.rs`, `src/bin/kirra_verifier_service/auth.rs` |
| 6 | **Kinematic envelope** | Validates against the vehicle class's contract: clamp to the hard boundary first, then rate limits. Degraded posture means decel-to-stop and hold. A denial is audited and gets an explainable `verdict_id`. | `src/gateway/policy_layer.rs` (`enforce_actuator_safety_envelope`), [`crates/kirra-core/`](crates/kirra-core/) (`validate_vehicle_command`) |
| 7 | **Audit, then release** | Writes the admission to the hash-chained audit log; if that write fails the command is refused (no token). Only then mints an Ed25519 release token over the exact payload, bound to the consumer's epoch. | `src/bin/kirra_verifier_service/actuator.rs`, [`crates/kirra-release-token/`](crates/kirra-release-token/) |
| 8 | **Verifying consumer** | Verifies the token over the exact bytes, its epoch, expiry, profile digest and a strictly advancing sequence — then drives the motors over the serial link it owns exclusively. Anything else → safe stop. | [`crates/kirra-actuation-consumer/`](crates/kirra-actuation-consumer/) via [`crates/kirra-consumer-ffi/`](crates/kirra-consumer-ffi/), `robot/kirra_motor_consumer.py`, [`crates/kirra-r2cp/`](crates/kirra-r2cp/) |

The same checker serves two other paths, which share steps 4 to 8 in spirit but
not in transport:

- **The AV (Occy) line** — a slow loop validates the whole candidate trajectory
  (`validate_trajectory_slow*` in [`crates/kirra-trajectory/`](crates/kirra-trajectory/));
  a fast loop enforces the verdict at control rate. See §14.
- **The in-line SHM path** — doer, checker and release in one loop over the
  frozen shared-memory contract, with no HTTP on the enforced path.
  [`crates/kirra-inline-governor/`](crates/kirra-inline-governor/),
  [`crates/kirra-contract-channel/`](crates/kirra-contract-channel/).

---

## 3. The trust path

How a node earns the trust that keeps the posture gate open — and how it loses
it. Trust is never inherited and never assumed: it is proven, then re-proven.

| # | Step | What it does | Owner |
|---|---|---|---|
| 1 | **Register** | An admin registers the node with its attestation public key (and, for measured boot, the expected PCR16 value and whether a TPM quote is required). Verification never registers a node. | `POST /attestation/register` (admin), `src/bin/kirra_verifier_service/attestation.rs` |
| 2 | **Challenge** | The verifier issues a single-use nonce, held only in memory (`pending_challenges`), expiring after 30 s. | `src/verifier.rs` (`issue_challenge`), `src/challenge_state.rs` |
| 3 | **Prove** | The node signs `(node_id, nonce)` with its key. The verifier checks the Ed25519 signature against the registered key and, where required, a TPM quote over PCR16. No key, a bad key or a bad signature → rejected; a failed quote leaves the nonce usable for a retry. | [`crates/kirra-safety-authority/src/attestation.rs`](crates/kirra-safety-authority/src/attestation.rs) (`verify_attestation_proof`), `src/tpm_quote.rs` |
| 4 | **Record** | The node's new status is written to SQLite **before** memory, so a crash can never leave memory more trusting than disk. | [`crates/kirra-persistence/`](crates/kirra-persistence/), `src/verifier.rs` |
| 5 | **Fold the fleet** | A trust change queues a recalculation (bursts are coalesced). The gray/black DAG traversal walks the dependency graph: a node is only as trusted as everything it depends on, and a cycle locks the fleet out. | `src/posture_engine_v2.rs`, [`crates/kirra-safety-authority/`](crates/kirra-safety-authority/) (`dag`) |
| 6 | **Publish** | The result becomes an atomic posture snapshot with a 5 s TTL and a generation number, read by the posture gate (§2 step 4) and streamed to operators over SSE. | `src/posture_cache.rs` |
| 7 | **Lose it** | Silent telemetry past its budget degrades the node; recovery needs a streak of good evidence (hysteresis), not one good reading. | `src/telemetry_watchdog.rs`, `src/recovery_hysteresis.rs` |

Federated trust reports from peer controllers are signed, verified and stored
read-only: they never change a local node's status or the dependency graph.
→ [`crates/kirra-fleet-types/`](crates/kirra-fleet-types/)

---

## 4. Who owns what

Around 50 crates. The root crate `kirra-verifier` is the governor service;
everything else is a library or a sidecar with one job. `parko/` is a separate
workspace (ML backends and a second, diverse governor).

| Layer | Crate(s) | Owns | Authority |
|---|---|---|---|
| **Talk** | `kirra-sidecars` (`mick_service`), `kirra-mick`, `robot/` (Rabbit) | Conversation, explanation, typed intents | **None** — fenced from actuation by `ci/check_mick_actuation_fence.py` |
| **Plan** | `kirra-planner` (Occy), `kirra-map`, `kirra-sidecars` (`planner_service`), `kirra-mission-orchestrator`, `kirra-proposal-context` | Proposals: trajectories, routes, goals | Untrusted |
| **Perceive** | `kirra-taj` (Taj), `kirra-sidecars` (`taj_service`) | Corridor, objects, perception health | Untrusted input |
| **Remember** | `kirra-world`, `-store`, `-service`, `-ingest`, `-explain-service`, `-retention-service`, `-sighting-writer`, `kirra-explain-types` | Kirra World: where things are, and why Kirra believes it | **None** — fenced both ways by `ci/check_kirra_world_bidirectional_fence.py` |
| **Check** | `kirra-core`, `kirra-trajectory`, `kirra-policy-types`, `kirra-safety-authority`, `kirra-ros2-adapter` | Kinematic contracts, trajectory checker, command classification, posture decisions, attestation proofs | **Trusted checker** |
| **Govern** | root `kirra-verifier` (`kirra_verifier_service`), `kirra-persistence`, `kirra-audit-hash`; `kirra-governor-service` (UDP two-box prototype) | HTTP gateway, posture engine and cache, authz, audit chain, SQLite state | **Trusted checker** |
| **Release** | `kirra-release-token`, `kirra-inline-governor`, `kirra-contract-channel`, `kirra-hv-carrier` | Release tokens over exact bytes; the SHM contract and in-line loop | **Binding** |
| **Actuate** | `kirra-actuation-consumer`, `kirra-consumer-ffi`, `kirra-r2cp` | Verify-before-act at the motor edge | **Enforcement** |
| **Fleet** | `kirra-fleet-types`, `kirra-fleet-transport`, `kirra-ota-campaign`, `kirra-ota-installer`, `kirra-fabric-types`, `kirra-industrial` | Federation reports, fleet transport, OTA, industrial protocols | Untrusted carriers; verify before use |
| **Evidence** | `kirra-replay`, `kirra-cycle-record`, `kirra-capture-schema`, `kirra-collector`, `kirra-timing`, `kirra-wcet-bench`, `kirra-kpi-gate`, `kirra-doer-eval`, `kirra-loom-models`, `kirra-l3-e2e`, `kirra-proposal-bench`, `kirra-wire-client` | Replay, flight recorder, learning-loop capture, timing, KPI and concurrency gates | None — tools and tests |

Per-crate detail: [`docs/KIRRA_REFERENCE.md`](docs/KIRRA_REFERENCE.md) →
"Workspace Crates", and each crate's own README.

---

## 5. Trust and authority boundaries

**Trust boundary** — where untrusted input becomes checked input. Everything
upstream is fallible; the checker re-derives what it needs rather than
believing what it was told.

**Authority boundary** — where a checked proposal becomes an authorized
action. The governor digests the validated bytes and signs a release token
over exactly those bytes; the consumer verifies before releasing. "The
governor approved exactly the data represented by this digest."
→ [`docs/safety/HYPERVISOR_CONTRACT_CHANNEL.md`](docs/safety/HYPERVISOR_CONTRACT_CHANNEL.md) §3

The two are deliberately separate. Passing the check is necessary but not
sufficient; the authorization is a distinct, verifiable artifact.

---

## 6. Proposal versus authorization

| | Proposal | Authorization |
|---|---|---|
| Produced by | Any doer | The governor alone |
| Trusted | No | Yes, within its envelope |
| Form | Typed request | Verdict + release token over specific bytes |
| Failure mode | Refused, clamped, or MRC | Consumer refuses to release |

A well-formed proposal is not an authorized one. This is the single
distinction the rest of the architecture exists to preserve.

---

## 7. World state versus conversation

Two separate stores, deliberately not merged:

- **World state** — sourced physical-world facts: perception output, registry
  entries, posture, diagnostics.
- **Conversation** — what was said. Never an input the safety path reads as
  fact.

Language chooses the *type* of a destination; a trusted resolver chooses the
coordinates. A request carrying coordinate-shaped fields is refused rather
than honoured.
→ [`crates/kirra-sidecars/src/destination.rs`](crates/kirra-sidecars/src/destination.rs),
[`docs/hardware/R2_DESTINATIONS.md`](docs/hardware/R2_DESTINATIONS.md)

**Kirra World** — the robot's evidence memory of where things are — lives on
the world-state side but outside the safety path. It answers "where is X?" and
"why do you believe that?" for Mick; the checker never reads it, and anything
it passes toward planning is symbolic, never a number that could become a
checker bound. Memory may pick a goal; it never picks the safety bound.
→ [`docs/design/WM_DECISIONS.md`](docs/design/WM_DECISIONS.md),
[`docs/adr/0039-world-model-bidirectional-governor-fence.md`](docs/adr/0039-world-model-bidirectional-governor-fence.md)

---

## 8. Typed contracts

Untyped text never crosses a boundary. An LLM reply becomes a typed intent
through one fail-closed parser, and anything that does not parse — wrong
shape, unknown tag, non-finite number — is refused rather than repaired.
→ [`crates/kirra-planner/src/mick.rs`](crates/kirra-planner/src/mick.rs),
[`src/action_policy.rs`](src/action_policy.rs)

---

## 9. Frame, freshness and identity checks

| Check | Question | Owner |
|---|---|---|
| **Frame** | Which coordinate frame, and does the consumer agree? | [`crates/kirra-sidecars/src/destination_service.rs`](crates/kirra-sidecars/src/destination_service.rs) |
| **Freshness** | Is this evidence recent enough to act on? | [`src/telemetry_watchdog.rs`](src/telemetry_watchdog.rs) |
| **Identity** | Did the node it claims to be actually produce this? | [`crates/kirra-safety-authority/src/attestation.rs`](crates/kirra-safety-authority/src/attestation.rs) |
| **Sequence** | Is this a replay of something already accepted? | [`src/verifier.rs`](src/verifier.rs) |

All four fail closed. A frame mismatch is not resolved by guessing; a stale
reading is not extrapolated; an unattested node is not trusted; a replayed
message is refused.

---

## 10. Failure behaviour

The single rule: **absence of evidence is never evidence of safety.**

| Condition | Response |
|---|---|
| Missing / empty credential | Refuse (`503`), never pass through |
| Silent sensor past its budget | Fault → posture degrades → MRC floor |
| Non-finite value | Rejected before any envelope check |
| Stale posture cache | Command gate closes |
| Dependency cycle in the fleet graph | Locked out |
| Unparseable model output | Refused; no repair attempt |
| Rate-limited or unreachable service | Refuse; never assume success |

→ [`docs/safety/SAFE_STATE_SPECIFICATION.md`](docs/safety/SAFE_STATE_SPECIFICATION.md)

Degraded is not a slower version of normal: it is a controlled decel-to-stop
and hold, with re-initiation denied.
→ [`docs/adr/0011-degraded-http-actuator-503-vs-decel-gate.md`](docs/adr/0011-degraded-http-actuator-503-vs-decel-gate.md)

---

## 11. Auditability

State transitions are recorded in a SHA-256 hash-chained, tamper-evident
ledger; a broken link is detectable rather than silent. A denied actuator
command can be rendered as an explainable verdict — deny code, operator
sentence, recorded inputs, and the chain fields.
→ [`src/audit_chain.rs`](src/audit_chain.rs), [`src/verdicts.rs`](src/verdicts.rs)

Captured sessions can be replayed through the *real* checker and compared
bit-identically, so an incident can be reconstructed rather than reasoned
about.
→ [`docs/REPLAY_INCIDENT_RECONSTRUCTION.md`](docs/REPLAY_INCIDENT_RECONSTRUCTION.md)

---

## 12. Hardware abstraction

Kinematic limits are per-platform configuration, selected by vehicle class.
There is no default class — an unset or unknown value aborts startup, because
a wrong envelope is more dangerous than a stopped robot.
→ [`docs/CONTRACT_PROFILES.md`](docs/CONTRACT_PROFILES.md)

Platform kinematics are abstracted so the same checker serves differing
drive geometries.
→ [`docs/adr/0027-platform-kinematics-abstraction.md`](docs/adr/0027-platform-kinematics-abstraction.md)

---

## 13. Where ROS 2 sits

ROS 2 is **middleware in the autonomy guest**. It is not the safety boundary
and carries no authority.

- The checker core is `no_std`-friendly and ROS-agnostic; the ROS 2 adapter is
  a thin wiring layer.
  → [`crates/kirra-ros2-adapter/`](crates/kirra-ros2-adapter/)
- DDS actuator topics are `Volatile`, never `TransientLocal` — a late joiner
  must not receive a stale command.
- On the AV line, Autoware is kept as the doer and isolated, meeting the rest
  of the stack on a small set of hash-verified boundary topics.
  → [`docs/adr/0036-autoware-distro-migration-occy-gap.md`](docs/adr/0036-autoware-distro-migration-occy-gap.md)

---

## 14. The AV checker (Occy line)

The autonomous-driving specialization runs as a two-rate checker: a slow loop
at planning rate validating the candidate trajectory, and a fast loop at
control rate enforcing the verdict. Verdicts are
`TrajectoryVerdict::{Accept, Clamp, MRCFallback, Pending}`.

| Mechanism | Owner |
|---|---|
| SG2 drivable-space containment + lateral margin | [`docs/safety/OCCY_SG2_MARGIN.md`](docs/safety/OCCY_SG2_MARGIN.md) |
| RSS over horizon; longitudinal **and** lateral conjunction | [`docs/safety/KIRRA_RSS_FORMAL_SPECIFICATION.md`](docs/safety/KIRRA_RSS_FORMAL_SPECIFICATION.md) |
| Occlusion-aware junction speed bound | [`docs/adr/0016-occlusion-aware-junction-speed-bound.md`](docs/adr/0016-occlusion-aware-junction-speed-bound.md) |
| Multi-modal predictive RSS (CV / CTRV) | [`docs/adr/0017-multi-modal-predictive-rss.md`](docs/adr/0017-multi-modal-predictive-rss.md) |
| Perception-divergence monitoring | [`docs/adr/0018-perception-divergence-monitor.md`](docs/adr/0018-perception-divergence-monitor.md) |
| Two-tier Governor + independent detection channel | [`docs/safety/OCCY_ARCHITECTURE_TIERS.md`](docs/safety/OCCY_ARCHITECTURE_TIERS.md), [`docs/safety/OCCY_INDEPENDENT_DETECTOR.md`](docs/safety/OCCY_INDEPENDENT_DETECTOR.md) |
| ASIL decomposition | [`docs/safety/ASIL_DECOMPOSITION.md`](docs/safety/ASIL_DECOMPOSITION.md) |
| Dependent failure analysis | [`docs/safety/OCCY_DFA.md`](docs/safety/OCCY_DFA.md) |
| Freedom from interference | [`docs/safety/OCCY_FFI_EVIDENCE.md`](docs/safety/OCCY_FFI_EVIDENCE.md) |
| Minimum-risk-condition behaviour | [`docs/safety/SAFE_STATE_SPECIFICATION.md`](docs/safety/SAFE_STATE_SPECIFICATION.md) |
| Lanelet2 corridor source | [`crates/kirra-map/`](crates/kirra-map/), [`docs/adr/0023-lanelet2-geographic-projection.md`](docs/adr/0023-lanelet2-geographic-projection.md) |
| Subscription-staleness watchdog | [`crates/kirra-ros2-adapter/`](crates/kirra-ros2-adapter/) |
| Learned planner vocabulary, still governed | [`crates/kirra-planner/src/learned.rs`](crates/kirra-planner/src/learned.rs) |
| CARLA scenario coverage | [`docs/testing/CARLA_SCENARIO_SUITE.md`](docs/testing/CARLA_SCENARIO_SUITE.md) |
| Ferrocene-ready traceability conventions | [`docs/safety/TRACEABILITY.md`](docs/safety/TRACEABILITY.md) |

Claims here belong to their owning documents and should not be generalized
beyond them. Occy safety goals and their status:
[`docs/safety/OCCY_SAFETY_GOALS.md`](docs/safety/OCCY_SAFETY_GOALS.md).

---

## 15. Fleet and trust architecture

| Mechanism | Where |
|---|---|
| Per-node and fleet posture; gray/black DAG traversal with cycle detection | [`crates/kirra-safety-authority/`](crates/kirra-safety-authority/) (`dag`), reached via `AppState::calculate_fleet_posture` in [`src/verifier.rs`](src/verifier.rs) |
| Dependency-graph state (`app.fleet`) | [`src/fleet_graph.rs`](src/fleet_graph.rs), [`src/verifier.rs`](src/verifier.rs) |
| Telemetry timeout thresholds | [`src/telemetry_watchdog.rs`](src/telemetry_watchdog.rs) |
| Hysteresis-based trust recovery | [`src/recovery_hysteresis.rs`](src/recovery_hysteresis.rs) |
| Federation trust reports, Ed25519-signed | [`crates/kirra-fleet-types/`](crates/kirra-fleet-types/) |
| Generation ordering across controllers | [`docs/adr/0037-epoch-fenced-generation-ordering.md`](docs/adr/0037-epoch-fenced-generation-ordering.md) |
| Replay prevention / nonce burning | [`crates/kirra-persistence/`](crates/kirra-persistence/) |
| HA passive-standby promotion; durable epoch fence | [`src/standby_monitor/`](src/standby_monitor/), [`docs/deployment/HA_TOPOLOGY.md`](docs/deployment/HA_TOPOLOGY.md) |
| WAL-mode SQLite persistence | [`crates/kirra-persistence/`](crates/kirra-persistence/) |
| Audit-chain integrity | [`src/audit_chain.rs`](src/audit_chain.rs) |

---

## 16. Where to go next

| Question | Document |
|---|---|
| Where is every other document? | [`docs/README.md`](docs/README.md) |
| How do the technologies integrate? | [`docs/ARCHITECTURE_STACK.md`](docs/ARCHITECTURE_STACK.md) |
| Which type, route, constant or env var? | [`docs/KIRRA_REFERENCE.md`](docs/KIRRA_REFERENCE.md) |
| What has Kirra World decided, and what is open? | [`docs/design/WM_DECISIONS.md`](docs/design/WM_DECISIONS.md) |
| What is the safety evidence? | [`SAFETY.md`](SAFETY.md), [`docs/safety/SAFETY_CASE_INDEX.md`](docs/safety/SAFETY_CASE_INDEX.md) |
| What are the non-negotiables? | [`CONSTITUTION.md`](CONSTITUTION.md) |
| What is Mick? | [`COMPANION.md`](COMPANION.md) |
| What must an integrator provide? | [`docs/safety/ASSUMPTIONS_OF_USE.md`](docs/safety/ASSUMPTIONS_OF_USE.md), [`docs/safety/GOVERNOR_SAFETY_MANUAL.md`](docs/safety/GOVERNOR_SAFETY_MANUAL.md) |
| Why was a decision made? | [`docs/adr/`](docs/adr/) |
