# Frame-aware governed destination bridge — design proposal

| | |
|---|---|
| **Identifier** | KIRRA-DEST-BRIDGE-001 |
| **Status** | **Historical proposal.** Sections 0–3 describe the baseline at `4dac288d`. Sections 4–7 record the requirements for the proposed anchored-odometry alternative. |
| **Roadmap status at proposal time** | Planned. The [current roadmap](../../ROADMAP.md) records named-place testing in simulation. |
| **Depends on** | [`R2_DESTINATIONS.md`](../hardware/R2_DESTINATIONS.md) · ADR-0033 (verify-token chokepoint) · ADR-0015 (Taj) |
| **Original proposal date** | 2026-12-16 |

> Kirra is designed in alignment with ISO 26262 ASIL-D requirements and IEC 61508
> SIL 3 requirements. Independent third-party assessment has not yet been
> performed.

---

## Implementation since this proposal

The configured named-place path now reads a single ordered motion feed,
projects a map target using fresh localization and invalidates pending plans
when its goal changes. PRs #1513, #1515 and #1519 exercised named destinations
and redirects in simulation. PR #1525 added a slam_toolbox mapping launch and
an AMCL pose relay. These changes supersede the original premise that the doer
has no destination consumer or localization source. The unconfigured legacy
intent path still uses its own per-process sequence. Physical arrival accuracy
requires a measured run. See [R2 destinations](../hardware/R2_DESTINATIONS.md)
and [R2 localization](../hardware/R2_LOCALIZATION.md) for current operation.

## 0. The original problem

A spoken destination already resolves to a trusted pose and is latched,
frame-explicit, on `mick_service`'s `GET /destination/last` — but nothing on
the doer side reads it, and **nothing on the robot can say where the odom
frame sits in the registry's map frame**. The second half is the real work.

---

## 1. Baseline at proposal time

### 1.1 The producer side is done

- `crates/kirra-sidecars/src/destination_service.rs`
  - `GroundedFrame { Map(map_id), EgoRelative }` — L109–131. The frame comes
    from the *resolution*, not the request (L356–362).
  - `AcceptedDestination` — L141–157: `seq` (per-process monotonic), `at_ms`,
    `destination_id`, `kind`, `source`, `frame`, `goal_pose`,
    `route_waypoints`, `route_resolution`.
  - Wire form `to_wire()` — L160–188: `{"destination":{…,"frame":"map"|"ego","map_id":…|null,…},"seq":n,"at_ms":t}`.
  - `route_resolution` is `"first_waypoint_only"` for any saved route
    (L133–137, L363–369); `goal_pose` is then waypoint 0.
  - Refusals never touch the latch or `seq` (L340–349).
  - `to_goto()` (L215–221) converts to `MickIntent::GoTo{x_m,y_m}` and
    **documents that the caller must have honoured the frame first**.
- `crates/kirra-sidecars/src/bin/mick_service.rs` L130–136 serves
  `GET /destination/last`; L137–140 serves `GET /intent/last` on the same
  process.
- Proven without motion by
  `crates/kirra-sidecars/tests/voice_destination_governed_path.rs`
  (typed ref → latch → `GoTo` → Occy + slow-loop checker; negatives produce
  no trajectory).

### 1.2 The consumer side does not exist

- `ros2_ws/src/kirra_safety/kirra_safety/occy_doer.py`
  - Goal state is `self._goal = (x, y)` **in the odom frame** (L358).
  - `_poll_mick` (L438–485) reads only `GET /intent/last`
    (`_run_mick_fetch`, L498–510) and treats every positional intent as
    **ego-frame at receipt**, lifting it through the current odom pose
    (L469–478).
  - Apply-once is `seq <= self._mick_seq → ignore` (L462); `_mick_seq`
    starts at 0 (L241).
  - Nothing reads `/destination/last`. `R2_DESTINATIONS.md` §"Deferred"
    (L298–305) says so.

### 1.3 There is no localization on the robot

- `/odom` is wheel odometry published by the verifying consumer, **opt-in**
  (`KIRRA_R2_ODOM_ENABLED`, `robot/kirra_motor_consumer.py` L560–590), frame
  `odom` → `base_link`, accumulated from `odom_zero()`
  (`robot/r2_drive.py` L271) — i.e. **the odom origin is wherever the
  consumer process started**.
- No AMCL, slam_toolbox, Nav2 localization, or static `map→odom` transform
  exists in `ros2_ws/src` (the Nav2 include in
  `launch/kirra_with_robot.launch.py` L243–251 is a commented placeholder).
- `robot/world_model.py` L19 and `robot/skill_registry.py` L55–60 both list
  localization as having no producer.
- Registry poses are "measured … from the consumer's `/odom` at the spot"
  (`R2_DESTINATIONS.md` L190–194). So a registry is really *the odom frame of
  the session that measured it* — valid today only if the consumer happens to
  restart at the same physical pose.

---

## 2. Findings that change the design (and one that is live today)

### F-1 — 🔴 LIVE: a doer restart replays the last Mick intent

`occy_doer` keeps `_mick_seq` in memory, starting at 0, and has **no age
check** on `at_ms`. If `occy_doer` restarts while `mick_service` keeps
running, the first poll sees the old latched intent with `seq > 0` and applies
it as new. An ego-frame `go_to` from minutes ago becomes a fresh goal relative
to wherever the robot now is.

The checker still bounds the motion, so this is not an envelope breach — but
it is **motion nobody asked for**, which is exactly what the governed path
exists to prevent. It is independent of the bridge and should be fixed first,
as its own small PR (see §7, decision D-0).

### F-2 — `seq` alone cannot express "stale" or "duplicate" across restarts

Both latches use a per-process counter with no instance identity:

| restart | effect with `seq`-only apply-once |
|---|---|
| `mick_service` restarts | `seq` resets to 1; the consumer ignores every new destination until `seq` passes its old high-water — **fail-closed but silent**: "the robot stopped listening". |
| consumer restarts | high-water resets to 0; the **old** latched destination applies again — **fail-open replay** (F-1, for destinations). |

For the proposed bridge, the producer attaches a boot epoch and a common
monotonic acceptance order to intents, holds and destinations. The consumer
also checks command age. On startup, it baselines the current ordered latch
without applying it, even if the entry is fresh. An empty baseline arms the
consumer for the first subsequent command. A failed startup read leaves the
consumer disarmed. A producer epoch change cancels the goal, rejects late
responses from the retired epoch and baselines the new feed before rearming.

> Clock note: `at_ms` is the mick_service clock; the consumer judges age on its
> own clock. Both run on the same Orin today (localhost), so one clock domain.
> If they are ever split across hosts, AOU-TIMESYNC-001 applies and this must
> be revisited.

### F-3 — `ego` frame is relative to the pose *at resolution time*

An `EgoRelative` destination is lifted through the request's ego pose (or the
identity pose when none is supplied — the voice path supplies none,
destination_service.rs L306–313). Applying it at *consume* time through the
*current* odom pose (what `_poll_mick` does for intents) is only correct if
the robot has not moved in between. The bridge must either bound the age
tightly or **refuse `ego` destinations in this slice**. Today `ego` only
arises from tracked-object sightings, which the voice path cannot produce
anyway (no `targets` → `DEST_STALE`). Refusing it costs nothing now.

### F-4 — the odom origin moves silently on a consumer restart

Because odom restarts at zero with the consumer, any map↔odom relationship
established earlier becomes wrong **without any signal on `/odom`**. Whatever
anchors the transform must be invalidated by a consumer restart. Each odometry sample must carry pose, timestamp and boot session together.
A separate session topic cannot establish which session produced a pose.

---

## 3. The central question — what establishes map↔odom?

### Option A — Anchored odometry (recommended for this slice)

The registry gains one or more **anchor places** (e.g. `dock`). At a known
moment the operator verifies a marked docking **position and heading** against the registry pose. The audited procedure records the measured position and yaw error and the validated translation and yaw tolerances. Either error outside tolerance, an unset tolerance or an unavailable measurement refuses anchoring. The bridge records:

```text
Anchor { map_id, anchor_id, anchor_pose_in_map, odom_pose_at_anchor,
         odom_session_id, anchored_at_ms }
```

`T(map→odom)` follows from `anchor_pose_in_map` and `odom_pose_at_anchor`. A
map-frame destination is converted to odom and becomes `self._goal`.

- **Scope:** pure-Python decision module + small ROS shim + one anchoring
  command + one registry schema addition (`anchors`). No new dependencies.
- **Hardware:** works with what the R2 already has (wheel odom).
- **Failure modes:** odometry drift grows with distance and turns; wheel slip.
  Keep the target radius separate from cumulative travel and absolute turning since anchoring. Sample gaps make these totals unreliable. Exceeding a validated budget or losing continuity invalidates the anchor. Slip can still affect arrival accuracy within these limits.
- **Honest limit:** this is dead reckoning. The doc and the spoken line must
  never call it localization.

### Option B — Lidar localization (AMCL / slam_toolbox localization mode)

A saved 2-D occupancy map plus a localizer publishing `map→odom`.

- **Scope:** large. New ROS dependencies (Nav2 AMCL or slam_toolbox), a
  mapping session, map storage/versioning tied to `map_id`, localizer health
  monitoring (covariance gates), TF plumbing. Distro note: ADR-0036 moves the
  non-Autoware stack to Jazzy; package availability must be checked.
- **Hardware:** the YDLIDAR TG30 is adequate in principle; needs a real
  mapping run and tuning.
- **Failure modes:** localizer divergence/kidnapping — requires its own
  health gate that fails closed into HOLD.
- **Upside:** real accuracy over distance; it is where the product has to go
  eventually.

### Option C — Ego-only bridge (rejected)

Only consume `ego` destinations. Avoids the transform entirely but, per F-3,
is wrong whenever the robot moved between resolve and consume, and named
places (the whole point) are always `map`. Rejected.

### Recommendation

**Original recommendation for Option A.** The bridge
consumes a `MapOdomTransform` from a provider interface; Option A's anchor is
the first provider, a localizer is a later one. Every rejection rule in §4 is
written against that interface, so it carries over unchanged.

---

## 4. Fail-closed decision table

The proposal separates command admission from active motion supervision.
Check the same-session timestamped odometry sample and anchor on every
planning tick (including duplicate or missing command polls), on admission
and before publishing an asynchronous result. Require finite coordinates,
a fresh sample and continuous travel and absolute-turn totals. Reject
future or expired samples. A session change, missing continuity, stale sample
or exceeded travel/turn budget clears the transform and bridge goal, invalidates
pending plans, enters HOLD and requires re-anchoring plus a new destination.
Use only budgets validated for the platform. Leave anchored motion disabled
until freshness, error and budget limits have been established.

The admission table runs after supervision. A refused command is consumed
once and cannot start a trip later. A HOLD that cancels motion invalidates
its outstanding plans.

| # | Input condition | Outcome | Reason code |
|---|---|---|---|
| 1 | `destination` is null / fetch failed / JSON malformed | ignore (no change) | — |
| 2 | `latch_epoch` absent (old producer) | **Hold** | `DEST_BRIDGE_NO_EPOCH` |
| 3 | `latch_epoch` ≠ last-seen epoch | cancel motion and baseline the new feed without applying the latched entry | — (logged) |
| 4 | `seq ≤` high-water for this epoch | ignore (duplicate) | `DEST_BRIDGE_DUPLICATE` (debug) |
| 5 | `now_ms − at_ms > max_age_ms` (or `at_ms` in the future) | **Hold**, advance high-water (never retried) | `DEST_BRIDGE_STALE` |
| 6 | `frame` ∉ {`map`} (this slice) | **Hold**, advance high-water | `DEST_BRIDGE_UNSUPPORTED_FRAME` |
| 7 | `frame=map`, `map_id` null/empty | **Hold** | `DEST_BRIDGE_UNKNOWN_MAP` |
| 8 | no current `MapOdomTransform` | **Hold** | `DEST_BRIDGE_NO_TRANSFORM` |
| 9 | transform `map_id` ≠ destination `map_id` | **Hold** | `DEST_BRIDGE_MAP_MISMATCH` |
| 10 | transform's `odom_session_id` ≠ current consumer session (F-4) | **Hold**, cancel bridge goal and pending plans, invalidate transform | `DEST_BRIDGE_ANCHOR_INVALIDATED` |
| 11 | `route_resolution` not in {`none`, `first_waypoint_only`} | **Hold** | `DEST_BRIDGE_UNKNOWN_ROUTE_RESOLUTION` |
| 12 | `route_resolution = first_waypoint_only` | select waypoint 0 and set `route_incomplete=true`; continue through rows 13–15 before accepting; never iterate the route | — |
| 13 | any coordinate non-finite | **Hold** | `DEST_BRIDGE_NON_FINITE` |
| 14 | goal (in odom) farther than `max_anchor_range_m` from the anchor | **Hold** | `DEST_BRIDGE_BEYOND_ANCHOR_RANGE` |
| 15 | all checks pass | **Accept** → `self._goal = T(map→odom)·goal_pose` | — |

Use the shared producer order for both command types. A hold is a cutoff:
record its order, clear the active goal and cancel pending plans. A delayed
poll issued before that hold cannot restart motion. Drop any response at or
below the consumed order. Following an explicit hold, only a newly issued
movement command can start another trip.

Advance a goal generation on every replacement, cancellation or invalidation.
Attach the generation to the asynchronous planning job at submission.
Immediately before publication require the same active generation, fresh
scan, fresh same-session pose and valid anchor budgets. Discard a delayed
result even if its scan is still fresh.

---

## 5. Proposed component split

```text
mick_service (Rust)          single ordered motion feed with producer boot epoch
        │
occy_doer (ROS shim)         poll the ordered motion feed in the existing background-job
        │                    pattern; apply decision; feed HoldMonitor
        ▼
destination_bridge.py (PURE) decide_destination(), MapOdomTransform, Anchor,
                             compose/invert 2-D transforms — no ROS imports,
                             host-tested like async_plan.py
anchor provider              anchoring command → Anchor record (audited),
                             invalidated on consumer session change
kirra_motor_consumer.py      stamp each pose with its boot session and sample time
```

- Mick stays fenced (`ci/check_mick_actuation_fence.py`); its only change is
  the ordered command envelope.
- The goal generation guards pending plan publication. The motion path remains: Occy → slow-loop checker →
  `cmd_vel_interceptor` → verifier release → verifying consumer.
- Default **disarmed** (`destination_bridge_enabled=false`): byte-identical
  occy_doer behaviour.

---

## 6. Test plan

**Host-run, no hardware (CI):**

- `test_destination_bridge.py` — one test per row of §4, each with a
  **negative control** that mutates the decision (e.g. drop the epoch check,
  drop the age check, accept `ego`) and asserts the test then fails. A test
  that passes against its mutant is not a control.
- Transform algebra: compose/invert round-trip, known-pose fixtures, a
  rotated-anchor case (heading ≠ 0), non-finite rejection.
- Baseline a previously consumed but still-fresh intent and destination across
  doer restart; neither is reapplied. Exercise an empty baseline, failed first
  poll, producer restart and a late response from the retired epoch.
- Deliver an older destination after a newer hold, then release the old plan
  result with a fresh scan. Neither the command nor the plan may publish.
- Reject wrong heading at the right anchor position. Exhaust cumulative travel
  on a loop ending near the dock and absolute turning while remaining nearby.
  Exercise both command admission and continued motion at the budget boundary.
- Reject stale, future or mismatched-session pose samples at anchoring,
  admission and mid-trip. An out-of-range or non-finite first waypoint takes
  the same rejection path as a named place.
- Rust: test monotonic cross-channel producer order and epoch rollover.

- Disarmed parity: with the bridge off, occy_doer's existing tests pass
  unchanged.

**Hardware (R2, wheels-up first, then floor):**

1. Wheels up: anchor at dock; speak "go to the kitchen"; observe accepted
   goal in odom, a checker-admitted plan, a signed release, consumer verify —
   wheels turn, robot does not move.
2. Wheels up: with an accepted bridge goal and a plan outstanding, restart
   the motor consumer mid-trip. Confirm HOLD, invalidated transform, goal and
   pending plan on the next tick. Re-anchor and issue a new destination.
3. Wheels up: restart the doer with an already-consumed command still within
   its age window. Repeat for both latches. Confirm no replay; only a command
   issued after baselining may move the wheels.

4. Floor, short range (< 3 m), clear area, hand on e-stop: dock → kitchen.
   Record arrival error.
5. Floor: a `map_id` mismatch registry → HOLD, no motion.

**Only after drill 4 passes** change ROADMAP's row to *Implemented / Tested
(anchored odometry, short range)* and replace the "Honest status" paragraph
with the measured arrival error and range limit. Until then neither document
claims navigation.

---

## 7. Decisions that are Justin's

- **D-0** — Fix F-1 (intent replay on doer restart) first, as its own PR,
  before any bridge work? *Recommended: yes.*
- **D-1** — Option A (anchored odometry) for this slice, with B behind the same
  seam later? *Recommended: yes.*
- **D-2** — How anchoring is triggered: a CLI command on the robot, a console
  button, or a fixed spoken phrase routed to a deterministic (non-LLM) handler.
  *Recommended: CLI first (simplest, audited); voice later.*
- **D-3** — Any policy for competing movement requests must respect producer
  order and the hold cutoff described in §4.
- **D-4** — This proposal requires a new command after re-anchoring or a
  rejected destination. Recovery alone cannot authorize motion.

- **D-5** — Values: `max_age_ms` (suggest 5 000), `max_anchor_range_m`
  (suggest 10.0 for the lab), `goal_tolerance_m` unchanged (0.25).
- **D-6** — Refuse `ego` destinations entirely in this slice (row 6)?
  *Recommended: yes.*

---

## 8. Out of scope

Multi-waypoint route sequencing · object-goal relay through the bridge ·
address resolution · Option B implementation · any change to the checker,
the interceptor, the release token, the frozen kinematics talisman, or the
verifying consumer's verify path (the consumer change in §5 is publish-only).
