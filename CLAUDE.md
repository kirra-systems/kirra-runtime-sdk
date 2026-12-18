# Kirra — Claude Code Context

Kirra is a distributed runtime legitimacy engine and safety governor for AI-driven
robotic and edge systems. It enforces fail-closed trust semantics across a
heterogeneous fleet — preventing unsafe or unauthorized commands from reaching
actuators regardless of what an AI model, LLM output, or upstream orchestration
layer instructs. **A planner (the DOER) PROPOSES; KIRRA (the CHECKER) BOUNDS.**

**Detailed reference: [`docs/KIRRA_REFERENCE.md`](docs/KIRRA_REFERENCE.md)** — key
types and module map, SQLite tables, workspace crates, doer-checker algorithms,
the Route Authorization Matrix, key constants and algorithms, dependencies, the
environment-variable table, the QNX/transport lane, the R2/Rabbit robot side, and
the hardening harnesses (loom, fuzz, crash/HA drills, Postgres conformance, Kani)
under "Project Identity and hardening harnesses".
Read the section you need before changing that area.

## Project Identity

- **Workspace**: a Cargo workspace. Root member = the **`kirra-verifier`** crate
  (fleet-legitimacy engine + governor service; lib `kirra_verifier`, rlib + cdylib).
  The doer-checker / planning / perception side lives under `crates/*`; most AV/Occy
  work is in `kirra-planner`, `kirra-map`, `kirra-taj`, `kirra-trajectory`,
  `kirra-ros2-adapter`. `parko/` is a **separate** workspace (ML + diverse governor).
  `robot/` is the Python operator layer for the R2; `ros2_ws/` holds the ROS 2 packages.
- **Binaries**: `kirra_verifier_service` (`src/bin/kirra_verifier_service.rs`),
  `kirra_carla_client`.
- **Edition** 2021. **Toolchain** pinned to 1.94.1 (`rust-toolchain.toml`);
  **Root MSRV 1.89**. Parko declares 1.88. The `msrv` CI lane checks both workspaces with 1.89. See `docs/VERSIONING_POLICY.md` §3.
- **Remote**: `kirra-systems/kirra-runtime-sdk`. Repo root in prompts: `~/kirra-runtime-sdk`
  (not `/home/user/...` or `/home/user/aegis`).
- **Re-export shims are gone (v2.0.0)**: import from the canonical leaf crate
  (e.g. `kirra_persistence::VerifierStore`, `kirra_core::kinematics_contract`).
  `ci/check_reexport_shims.py` reds any new `pub use <crate>::…` shim module.

## Build and test

- `cargo test` (root) · `cargo test -p <crate>` (one crate) · `cd parko && cargo test`.
- After every Rust change: `cargo fmt --all --check` and
  `cargo clippy --workspace --all-targets -- -D warnings`.
- ROS 2 Python package: `cd ros2_ws/src/kirra_safety && python3 -m pytest -q test`.
- `kirra-ros2-adapter`'s `node.rs` is `#[cfg(feature = "ros2")]` and is built only by
  the CI `ros2 adapter build` job (needs a sourced ROS 2 toolchain).
- Harness lanes (loom, fuzz, crash/HA drills, live Postgres, Kani): commands in
  `docs/KIRRA_REFERENCE.md` → "Project Identity and hardening harnesses".

---

## CRITICAL SECURITY INVARIANTS — NEVER VIOLATE THESE

These have been blocked or reverted multiple times. Any submission that violates them must be rejected outright.

1. **`require_admin_token` must never be commented out, bypassed, or removed** from any mutation route. It reads `KIRRA_ADMIN_TOKEN` from env; if absent or empty it returns 503 (fail-closed), never fail-open.

2. **`constant_time_compare` must be used** for all token comparisons. Standard `==` is forbidden on security-critical byte sequences.

3. **`verify_attestation` must never mock trust** (`let status = NodeTrustState::Trusted` without verification). It MUST cryptographically verify a per-node proof: the node's Ed25519 signature over the `(node_id, nonce)` challenge payload, checked against the registered per-node `ak_public_pem` via `attestation::verify_attestation_proof` (issue #73). Fail-closed — no registered AK / malformed key / malformed proof / bad signature → reject; never accept by default. (The prior `HMAC(KIRRA_ADMIN_TOKEN, nonce)` proof was admin-asserted, not node-proven, and is removed. PCR16 measured-boot: BOTH paths are LIVE — the self-report binding (`verify_attestation_proof_with_pcr16`) and the genuine TPM2 **quote**. `tpm_quote::verify_tpm_quote` (`src/tpm_quote.rs`) is wired into `/attestation/verify` under a per-node `require_tpm_quote` policy: a node required to quote must present one whose TPM-signed `pcrDigest` equals `SHA256(registered_pcr16_value)` (`expected_single_pcr_digest_hex`) over a bounded PCR16 selection, bound to the challenge nonce — `verify_strict`, fail-closed (401 auth / 403 boot-state), and nonce-preserving (runs before `consume_challenge`, so a failed quote is retryable). What remains for Gate C #3 is the on-device rooting only: Orin Secure Boot + dm-verity + a provisioned TPM AK (the quote sig is Ed25519 today → RSA/ECC on a real TPM).)

4. **`FleetNodePosture` and the gray/black two-set DAG algorithm must never be replaced with a mock**. The real traversal was moved VERBATIM to `kirra_safety_authority::dag::recursive_calculate` (ADR-0035 Stage 3d) and is invoked via the `AppState::calculate_posture*` / `calculate_fleet_posture` delegators — the algorithm is byte-identical and must remain intact (proven by `shared_memo_equivalence_tests`).

5. **`pending_challenges: DashMap<String, ChallengeEntry>` must never be removed**. Nonces are volatile, never persisted, and expire after `CHALLENGE_TTL_MS = 30_000` ms. (ADR-0035 slice 3i relocated the field onto `ChallengeState` — reached as `app.challenges.pending_challenges` — WITHOUT changing its declaration name/type or its volatile/TTL/single-use semantics; the invariant is preserved, only its access path is `app.challenges.*`.)

6. **`KIRRA_ADMIN_TOKEN` must come from env var only**. No hardcoded fallbacks. Absent or empty → 503.

7. **`KIRRA_SUPERVISOR_RESET_KEY` must come from env var, no hardcoded fallbacks**. Must be present, non-empty, and ≤ 64 bytes.

8. **The governor must clamp to the absolute hard boundary first**, then apply rate-of-change limits. Envelope cap always wins over rate priority.

9. **`OperationalCommand::Unknown` is denied in ALL posture states including Nominal**. The early return `if command == OperationalCommand::Unknown { return false; }` in `should_route_command` must never be removed.

10. **DDS actuator topics must use `DurabilityPolicy::Volatile`**, never `TransientLocal`.

11. **All handlers use `State<Arc<ServiceState>>`**, not `State<Arc<AppState>>`. `ServiceState` has `app: Arc<AppState>` and `posture_cache: SharedPostureCache`. Accessing app state in handlers: `svc.app.*`.

12. **SQLite writes go to disk before memory** (fail-closed ordering). `persist_and_insert_node` calls `save_node` then `fleet.nodes.insert` — never reverse this. (ADR-0035 slice 3k: the map is `app.fleet.nodes`; the disk-before-memory ordering is unchanged.)

13. **`no std::env::set_var` in multithreaded context**.

---

### Doer-checker invariants (NEVER violate)

- The planner only **PROPOSES**; the checker (`validate_trajectory_slow*`) is the sole safety
  authority. A planner change must keep its nominal output **checker-admissible**.
- `PlanOutput::safe_stop` (the always-available MRC proposal) must always exist — a planner with
  no stop output deadlocks the loop.
- The RSS §4 **conjunction** (lateral fires only on abreast-OR-cut-in) must not regress to
  lateral-on-proximity-alone (it over-rejects safe stationary objects).
- New predictive bounds (occlusion, multi-modal, divergence) are **derate-only / fail-closed**:
  absent input → no-op (byte-identical Nominal WCET path); a fault → an MRC-floor cap via
  `apply_perception_cap`, never a relaxation. The WCET-critical per-pose `validate_vehicle_command`
  path is UNCHANGED.

---

## Common Mistakes to Reject

- Using `State<Arc<AppState>>` in handlers — correct type is `State<Arc<ServiceState>>`
- Calling `should_route_command` with 2 args — signature is `(cache, now_ms, command)`
- Importing `FleetPosture` from `crate::gateway::posture_cache` — correct path is `crate::verifier::FleetPosture`
- Using `node.trust_state` — the field is `node.status` on `RegisteredNode`
- Using `app.deps` — the field is `app.fleet.dependency_graph` on `AppState` (ADR-0035 slice 3k grouped `nodes` + `dependency_graph` onto `app.fleet`; likewise `app.fleet.nodes`)
- Calling `app.store.method()` directly — store is `Arc<Mutex<VerifierStore>>`; use `app.store.lock().unwrap().method()`
- Calling `cache.read().await` on `SharedPostureCache` in sync code — use `cache.blocking_read()` or restructure as async
- Replacing `admin_routes` router structure without accounting for all existing protected routes
- Using `PostureCache::new()` — type doesn't exist; use `Arc::new(tokio::sync::RwLock::new(Some(CachedFleetPosture::new(...))))`
- Adding `TransientLocal` durability to DDS topics
- Removing the `Unknown` early-return from `should_route_command`
- Calling `recalculate_and_broadcast` directly from a handler — route through `PostureEngineSender` to coalesce bursts
- Using `SystemTime::now()` inside time-dependent functions — accept a `now_ms: u64` parameter for testability
