# Control-plane HA & storage topology

**Document ID:** KIRRA-DEPLOY-HA-TOPOLOGY-001
**Status:** Active

> **Frozen (2026-12-18): the Postgres backend.** #1030 is complete and single-robot
> pilots run on SQLite, so the `postgres` feature takes no new features and its
> `postgres-conformance` lane runs weekly in `.github/workflows/frozen-weekly.yml`.
> See [`docs/FROZEN.md`](../FROZEN.md).
**Addresses:** A2 (#1030) · **Cross-refs:** `docs/adr/0005-availability-model.md`,
`docs/adr/0038-postgres-shared-state-hybrid.md`,
`docs/v1_active_passive_runbook.md`, `docs/v1_dr_drill_transcript.md`, EP-02
(`tests/ha_two_process_drill.rs`), EP-03 (`src/lease.rs`), EP-10
(`kirra_persistence::postgres`, behind the `postgres` feature), #1030 stage 2–3
(`src/shared_store.rs` + `KIRRA_DB_URL`; `tests/ha_failover_pg.rs`)

> **Safety-vs-availability framing (read first).** A control-plane outage is an
> **availability** event, never a safety one. Actuation is gated *locally* by the
> in-line governor / checker and **fails closed** the instant the plane is
> unreachable or stale (`503 -> 0.0` consumer safe-stop; posture cache TTL;
> LockedOut). Nothing in this document is on the actuation safety path — it is
> about how long the *fleet-management* plane (trust registry, OTA campaigns,
> audit ledger) stays writable and how much it can lose on a failure.

Kirra ships **two** control-plane storage topologies. This document states what
each guarantees, its blast radius, and **which to deploy at what scale** — so an
integrator picks deliberately rather than inheriting the single-box default.

---

## 1. Topology A — shared-file SQLite (the default; single-box / small fleet)

Two `kirra_verifier_service` processes (Active + PassiveStandby) over **one
SQLite file** on shared storage, arbitrated by the durable **epoch CAS**
(`try_claim_epoch`, `src/verifier_store/epoch.rs`). Exactly-one-writer is
*proven* (EP-02 two-process drill + `tests/ha_failover.rs`: the revived old
primary is fenced, its stale-epoch re-claim refused); EP-03 adds an optional
lease trigger (`KIRRA_HA_LEASE_ENABLED`) for <=5 s failover.

**What it guarantees**
- At most one writer at any instant (epoch CAS is the takeover authority).
- The audit chain is crash-consistent (never torn/forked) across a process
  kill — see `tests/audit_chain_prefix_on_kill.rs`.

**Blast radius — state it explicitly (the A2 finding):**
- **The shared file / its filesystem IS the single point.** Loss or corruption
  of the volume, or a split of the storage fabric between the two nodes, takes
  the whole control plane down (both processes see the same file). The epoch CAS
  protects against *two writers*, not against *the disk*.
- **Durability is checkpoint-bounded on the throughput path.** The audit tail is
  `synchronous=NORMAL` (no per-row fsync); a hard power loss can drop the last
  un-checkpointed audit rows (a forensic gap, never a safety-state gap — see
  `VerifierStore::durable_checkpoint` §74 note and the P-Drill WAL-drop test).
  Incident-class rows (posture transitions, post-incident sequence) ride the
  `synchronous=FULL` durable connection and survive a power cut at write time.
- **Write ceiling.** A single process-wide `Mutex` + a single SQLite writer
  connection with globally-serialized `BEGIN IMMEDIATE` audit appends caps
  sustained write throughput at single-connection commit latency (worse on the
  FULL durable path). Adequate for a small/medium fleet at posture-event rates;
  **not** a thousands-of-high-rate-nodes plane. See §3.

**Deploy it for:** a single box, a lab/pilot, a small fleet, or any site where
the control plane and its storage share a failure domain anyway.

---

## 2. Topology B — Postgres shared state + local audit ledger (the ADR-0038 hybrid; fleet scale)

Selected at runtime by `KIRRA_DB_URL=postgres://…` (#1030 stage 2; requires the
root `postgres` build feature). `kirra_persistence::postgres` binds every
SHARED-tier storage seam (`PgExecutor` / `EpochFence` / `NodeStore` /
`FederationStore` / `PostureEngineStateStore` / `OperatorStore` / `PrincipalStore`
/ `CertPrincipalStore` / `FabricAssetStore` / `OtaCampaignStore` /
`AvSubsystemStore`) to a real PostgreSQL server; the verifier dispatches to it
through the `SharedOps` facade (`src/shared_store.rs`). It is **not an
experiment** — it runs the *same* conformance suites the SQLite backend runs
(`assert_*_store_contract`) against a live server in the `postgres-conformance`
CI lane, plus PG-only drills (a genuine two-connection CAS race; the migration
engine's future-schema refusal; the `SELECT … FOR UPDATE` actuator fence). The
cross-backend column schema is pinned by ONE spec both backends assert against
(`kirra_persistence::schema_spec`, #1033).

**It is a HYBRID, deliberately (ADR-0038).** Only the *shared control-plane state*
moves to Postgres — the state both instances must agree on, the epoch fence above
all. The **tamper-evident audit ledger** (audit chain, posture-event history,
causal log, key ledger) **stays on per-instance local SQLite, always**: the chain
is per-writer by construction, its durability is local fsync (the #1046
power-loss drill) plus the WORM shipper's independent off-box re-verification, and
centralizing it would *weaken* tamper-evidence while adding a network RTT to the
deny path for no availability gain. `KIRRA_DB_PATH` still names that local ledger
in both modes. Fail-closed selection: `KIRRA_DB_URL` set-but-unreachable → startup
abort; runtime connection loss → the affected op errors, **never** a silent SQLite
fallback (a split brain between backends is worse than an outage).

**Why it is the fleet-scale configuration**
- **Storage durability + failover of the shared state move to Postgres**, whose
  replication / point-in-time recovery / managed-service HA are mature and
  operable — the shared-file single point is gone. The actuator fence is realized
  transactionally (`SELECT … FOR UPDATE`), so exactly-one-writer holds across
  real connections, not one file.
- **The write ceiling lifts** — PostgreSQL admits concurrent writers and its own
  commit pipelining, rather than one serialized SQLite connection.
- **Failover is proven on PG, not just asserted.** #1030 stage 3
  (`tests/ha_failover_pg.rs`, `postgres-conformance` lane) re-runs the two-node
  HA drill over *two* `PgVerifierStore` connections sharing one database: the
  standby promotes by claiming the next durable epoch, and the revived old primary
  is fenced (write refused + stale re-claim refused), plus the lease-driven
  variant — driven by the SAME `kirra_verifier::lease` timing model as the
  shared-file drill, so both topologies meet ONE exactly-one-writer contract.

**Deploy it for:** a production fleet, multi-thousand-node scale, any site that
needs the control plane's durability/failover decoupled from a single volume.

**Status / remaining (honest):** the backend, conformance, the runtime
`KIRRA_DB_URL` selection, the hybrid decomposition, and the PG failover drill are
all **landed and CI-gated** (stages 1–3). The driver binding is the delivered
`LivePgExecutor` adapter. What remains for a given deployment is the provisioning
choice itself (managed-PG topology, connection string, backup/PITR policy) — an
integrator obligation, not a code gap. Shared-file (Topology A) stays the
documented DEFAULT and small-deployment path; Postgres is the recommended
multi-host HA topology.

---

## 3. The write-throughput ceiling (shared with both, worst on Topology A)

The posture engine already **coalesces** recalculation bursts
(`start_posture_engine_worker` drains all buffered triggers then recalculates
once). #1030 extends coalescing into the **write path** where the commit rate
actually spikes — the deny-arm audit writer (`src/audit_writer.rs`), which a
fault storm (a planner emitting a stream of invalid commands) drives at the
command rate:

- **Group commit.** After taking a job, the single writer task drains whatever
  is *already* queued (non-blocking, capped at `AUDIT_BATCH_MAX` = 256) and
  writes it in ONE `BEGIN IMMEDIATE` transaction via
  `VerifierStore::save_posture_events_chained_batch`. It never waits to fill a
  batch, so a lone event is written exactly as before (one-row transaction, no
  added latency).
- **Byte-identical chain.** Every event is still its own posture row and its own
  signed, hash-chained audit entry, staged in queue order through the same code
  the one-row path uses — the chain is byte-identical to N one-row commits
  (pinned by `posture_batch_group_commit_tests`).
- **Fail-closed recovery.** The batch is all-or-nothing (no partial chain). If it
  fails, the writer replays each job as its own one-row write, so one bad row
  costs at most itself — the pre-#1030 per-row loss semantics.
- **Observability.** `/metrics` exposes `kirra_audit_batch_commits_total`,
  `kirra_audit_batch_rows_total` (rows/commits = realised batching factor) and
  `kirra_audit_batch_fallbacks_total` (MUST be 0 when healthy).

Deliberately **not** batched: the posture engine's stamped
`POSTURE_CACHE_REFRESHED`/transition rows (each commits its own generation
high-water in the same transaction, #771 F2, and the engine already coalesces
them), and AV telemetry timestamps (the 2 s telemetry watchdog reads them; a
delayed flush could raise false faults). The audit ledger is per-instance local
SQLite on both topologies (ADR-0038), so this lever applies to Topology A and B
alike. None of it is on the actuation path or changes any fail-closed semantics
— the verdict path still only `try_send`s.

---

## 4. Choosing — quick reference

| Question | Topology A (shared-file SQLite) | Topology B (Postgres hybrid) |
|---|---|---|
| Selected by | default (no `KIRRA_DB_URL`) | `KIRRA_DB_URL=postgres://…` + `postgres` feature |
| Single point of failure | the shared file / volume | Postgres HA (managed) |
| Exactly-one-writer | epoch CAS over one file (proven) | epoch CAS via `SELECT … FOR UPDATE` (proven) |
| Failover | Active/Standby, EP-02 drill; EP-03 lease <=5 s | standby promotion proven on PG (`tests/ha_failover_pg.rs`, stage 3) |
| Audit ledger | local SQLite (chain, causal log, key ledger) | **local SQLite always** (ADR-0038 hybrid; never on PG) |
| Write throughput | single SQLite writer (ceiling) | concurrent writers |
| Hard-power-loss durability | checkpoint-bounded tail; incident rows FULL | shared state: Postgres WAL / PITR · ledger: local FULL |
| When | single box · pilot · small fleet | production fleet · scale |

Actuation safety is **identical** in both — it never depends on the plane being
up. The choice is purely about control-plane availability, durability, and write
scale.
