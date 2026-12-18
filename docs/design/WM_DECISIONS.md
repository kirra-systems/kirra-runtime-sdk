# Kirra World — decisions and current state

The short version of [`WM_SCOPE.md`](WM_SCOPE.md). That file is the full,
dated log of how every Kirra World decision was reached (about 6,300 lines).
This one lists **what was decided** and **where things stand**, so you don't
have to read the log to find out. When the two differ, the log is
authoritative: search it for the ruling id to get the full text, the evidence
and the date.

Blueprint: [`WORLD_MODEL_ARCHITECTURE.md`](WORLD_MODEL_ARCHITECTURE.md)
(`KIRRA-WM-ARCH-001`). Boundary ADRs: [0039](../adr/0039-world-model-bidirectional-governor-fence.md),
[0040](../adr/0040-world-model-ownership-and-boundary.md),
[0041](../adr/0041-world-model-persistence-architecture.md),
[0042](../adr/0042-world-model-terminology-and-safety-boundary-scope.md).
Owner: Justin Looney.

## What Kirra World is

The robot's evidence memory of where things are: an append-only, hash-chained,
bitemporal ledger of sourced facts (for example `red cup last_seen_at
workbench`), with "explain why you believe that" as the flagship query. It is
**not** part of the safety path: the governor never reads it, and nothing that
crosses from it into planning may carry numbers that could encode a checker
bound (ADR-0039, `KIRRA-WM-SYMBOLIC-SEAM-001`).

## Where things stand (2026-12-18)

| Tier | State |
|---|---|
| 0 — Governance | Complete 2026-08-06 |
| 1 — Domain core | Complete 2026-08-07 (`KIRRA-WM-TIER1-DONE-001`) |
| 2 — Identity adjudication | Complete (operator-only promotion) |
| 2.5 — First sanctioned consumer | Closed 2026-08-10 |
| 3 — Query engine | Complete |
| 4 — `Explain` | Complete |
| 5 — Surfaces | In progress. Live: `WhereIs`, `Explain`, `Freshness`, `Related` (v1), `Resolve`, retention scheduler, `RecordSighting` writer, R2 units. Gated on a consumer: `WhatIsAt`, `ChangesSince`, `Capabilities`, operator teaching (5d, ruled 2026-12-18), event emission (its ten questions ruled 2026-12-18; still nothing built). |

**First real location writer (Dec 2026):** a camera detector on the R2
(RF-DETR Nano, or the colour detector) feeds `world_sightings`, which drops
batches into the World inbox; `world_sighting_writer` records them with
`RecordSighting`; Mick answers "where is X?" from `world_explain_service`.
Proven end to end in simulation; on the robot it waits on map localization
([`../hardware/R2_LOCALIZATION.md`](../hardware/R2_LOCALIZATION.md)).

## Open work

Open work lives in GitHub issues labelled
[`kirra-world`](https://github.com/kirra-systems/kirra-runtime-sdk/issues?q=is%3Aopen+label%3Akirra-world),
not in this file or the log. Rulings stay here. When an issue closes with a
ruling, add the ruling to the register below.

| Issue | Work | State |
|---|---|---|
| [#1545](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1545) | Build operator teaching: `AssertEntity`, corrections (5d) | gated on a consumer |
| [#1530](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1530) | `WhatIsAt` query | gated on a consumer |
| [#1531](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1531) | `Capabilities` query and projection | gated on a consumer |
| [#1532](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1532) | Map-layer projections | gated on a consumer |
| [#1533](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1533) | Bounded `ChangesSince` family (`KIRRA-WM-CHANGES-SINCE-GATED-001`) | gated on a consumer |
| [#1534](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1534) | Keep sightings an incident cites from being compacted | open |
| [#1535](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1535) | Give `kirra_world::kind` a production caller (orphan baseline) | open |
| [#1537](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1537) | Measure R2 odometry drift to replace the 5% placeholder | needs the robot |
| [#1538](https://github.com/kirra-systems/kirra-runtime-sdk/issues/1538) | First on-robot run: "where is the red cup?" | needs the robot |

## Ruling register

| Id | Date | Decision |
|---|---|---|
| `KIRRA-WM-SCOPE-001` | 2026-08-05 | The scope tracker itself: records what is left against the blueprint; ratifies nothing. |
| `KIRRA-WM-TIER1-DONE-001` | 2026-08-07 | Tier 1 closes; residues (`entity_id` minting and others) move to the tiers that own them. |
| `KIRRA-WM-Q1-BASELINE-001` | 2026-08 | Measurement-first baseline for the Q1 seam, taken before the ruling it informs. |
| `KIRRA-WM-OBSKIND-001` | 2026-08 | Observation kinds = what the system already writes (`observation`, `spatial`, `relationship`) plus `Unrecognised`; `Existence` deferred. |
| `KIRRA-WM-SPLIT-SURVIVAL-001` | 2026-08 | A split is two distinct shapes, partition and subtraction, not one; ids resolve to `Ambiguous` where needed. |
| `KIRRA-WM-CANDIDATE-ID-001` | 2026-08-08 | A candidate's identifier may not enter the hashed evidence record. |
| `KIRRA-WM-CLUSTERING-001` | 2026-08-08 | Defines candidate clustering (pure, derived); holds at every instant, not just the present. |
| `KIRRA-WM-TRANSITIVITY-001` | 2026-08-08 | Evidence is pairwise and never transitively closed (`a same_as b` and `b same_as c` never synthesise `a same_as c` evidence), but promoted identity IS resolved transitively: a chain of merges is followed to the end. |
| `KIRRA-WM-PROMOTION-001` | 2026-08-08 | Promotion to confirmed needs an explicitly authorized adjudicator; v1 is operator only. |
| `KIRRA-WM-QUERY-VOCAB-001` | 2026-08-09 | Tier 3 implements the blueprint's §14.2 query families; new names are aliases only. |
| `KIRRA-WM-EXPLAIN-TIER-001` | 2026-08-09 | `Explain` stays at Tier 4; Tier 3 builds only the lineage contract. |
| `KIRRA-WM-ANSWER-IDENTITY-001` | 2026-08-09 | Answers have no stored identity; an `AnswerRef` is a reproducible descriptor. |
| `KIRRA-WM-CONSUMER-PLACEMENT-001` | 2026-08-10 | Consumers live in a dedicated non-authoritative crate that shapes proposals but never feeds `CorridorSource`. |
| `KIRRA-WM-SYMBOLIC-SEAM-001` | 2026-08-10 | World-derived proposal context is symbolic only: no numeric quantities across the seam. |
| `KIRRA-WM-ORCHESTRATION-BOUNDARY-001` | 2026-08-10 | Orchestration may pass symbolic preferences; the proposal producer itself stays World-blind. |
| `KIRRA-WM-ANSWERREF-NAMING-001` | 2026-08-10 | The name `AnswerRef` is reserved for exact re-execution against the same snapshot. |
| `KIRRA-WM-CLAIM-SHAPES-001` | 2026-08-10 | An object-bearing claim requires a predicate; rejected at admission and by schema. |
| `KIRRA-WM-CONSUMER-WITNESS-001` | 2026-08-10 | Every Tier 3 contract change must be exercised by a real consumer that would visibly fail if it went empty. |
| `KIRRA-WM-REPRODUCIBILITY-HORIZON-001` | 2026-08-10 | Retention policy sets how far back an `AnswerRef` can be reproduced. |
| `KIRRA-WM-REDUCER-VERSION-001` | 2026-08-11 | Reducer version changes with any answer-altering behaviour; pinned answers refuse replay across versions. |
| `KIRRA-WM-FRESHNESS-POLICY-001` | 2026-08-11 | Freshness is ruled centrally by claim kind; `Timeless` must be granted; unclassified refuses. |
| `KIRRA-WM-PROVENANCE-GRAPH-001` | 2026-08-16 | Materialize the citation relation at append, not its resolved target. |
| `KIRRA-WM-EXPLAIN-PLACEMENT-001` | 2026-08-17 | Explanations are computed on the World side and exported as bounded, presentation-only artifacts; Mick only renders. |
| `KIRRA-WM-IDENTITY-FRESHNESS-001` | 2026-08-20 | An adjudicated identity decision is `Timeless`; candidate evidence is not. |
| `KIRRA-WM-EVIDENCE-RETENTION-001` | 2026-08-20 | Decision durability is not evidence durability. |
| `KIRRA-WM-ADJUDICATION-PRECEDENCE-001` | 2026-08-21 | The latest adjudication by generation decides current identity. |
| `KIRRA-WM-RELATED-V1-001` | 2026-08-21 | `Related` answers current direct relationships only; complete at v1. |
| `KIRRA-WM-TIER5-CQRS-001` | 2026-08-21 | Finish the command/query model first; event emission needs its own ruling. |
| `KIRRA-WM-IDENTITY-AUTHORITY-001` | 2026-08-22 | No identity adjudication is recorded without an authorized adjudicator. |
| `KIRRA-WM-EXPLAIN-FRESHNESS-DISCHARGE-001` | 2026-08-26 | `Explain` and `Freshness` are discharged as Tier 5 surfaces. |
| `KIRRA-WM-CHANGES-SINCE-GATED-001` | 2026-08-26 | `ChangesSince` stays gated on a consumer. |
| `KIRRA-WM-SIGHTING-001` | 2026-12-17 | The first location writer: sightings are confirmed observations stored unlabelled and readable; kind `sighting`, 5-minute freshness; detector score kept with a calibration reference; a label is a subject reference, not an entity; map frame only, odometry-only within a 5% drift budget (5 m at a 1 m snap radius); reads stay confirmed-only. |
| `KIRRA-WM-EVENTS-001` | 2026-12-18 | Event emission's ten questions answered (#1528): events are on-robot notifications only — not evidence, not durable, not replayable, generation-ordered; never shape a proposal or reach the checker; the fences extend to any event channel. Nothing is built until a consumer needs it. |
| `KIRRA-WM-OPERATOR-ASSERTION-001` | 2026-12-18 | Operator teaching (#1529): own writer class `operator`, cites the person, confirmed on write with no candidate step; later confirmed sensor evidence supersedes it; `Explain` shows contradictions; corrections are new superseding assertions. Build tracked in #1545. |
| `KIRRA-WM-FENCE-DEV-EDGE-001` | 2026-12-18 | Fence B follows dev edges except onto four named doers, so `parko-kirra` and any later crate are walked (#1536, [ADR-0043](../adr/0043-kirra-world-fence-dev-edge-doer-allowlist.md)). |
