# ADR-0043: Fence B walks dev edges except onto named doers

| Field | Value |
|---|---|
| Status | **Accepted** — 2026-12-18 |
| Accepted by | **Justin Looney** (architecture owner, World Model owner, safety-assurance owner), on the recommendation in issue #1536 |
| Amends | [ADR-0039](0039-world-model-bidirectional-governor-fence.md) (Fence B) · [ADR-0042](0042-world-model-terminology-and-safety-boundary-scope.md) §transitive closure |
| Closes | #1536 — `WM_SCOPE.md` §11, "parko-kirra is a checker that the dev-edge exclusion treats as a doer" |
| Code | [`ci/check_kirra_world_bidirectional_fence.py`](../../ci/check_kirra_world_bidirectional_fence.py) (`DEV_EDGE_DOERS`, `closure(..., dev_edge_skip=...)`), tests t44–t46 in [`ci/test_kirra_world_bidirectional_fence.py`](../../ci/test_kirra_world_bidirectional_fence.py) |

## Context

Fence B walks the dependency closure of the safety roots and fails if any
Kirra World package is in it. The walk skipped **every** dev-dependency edge,
because the safety roots dev-depend on the doer crates for their test
harnesses, and the doers are exactly the crates that should one day read
Kirra World (Occy using memory to choose a goal).

That rule was right for the doers and wrong for one crate it also covered.
`kirra-verifier` dev-depends on `parko-kirra`, which hosts
`KirraGovernor::apply_mrc_profile`, an enforcement point of the Degraded
decel-to-stop-and-hold envelope. A Kirra World edge added to `parko-kirra`
would have been admitted by an exclusion written for doers. No such edge exists
today; the gap was in what the fence would fail to notice.

## Decision

Replace the blanket dev-edge exclusion with an explicit list of doer crates
(option 2 of `WM_SCOPE.md` §11):

- Fence B follows dev-dependency edges from every closure member, **except**
  edges onto a crate in `DEV_EDGE_DOERS`: `kirra-planner`, `kirra-taj`,
  `kirra-sidecars`, `kirra-mick`.
- A crate not on the list is walked by default. Adding a crate to the list is a
  safety-relevant change and needs the same review as this ADR.
- A safety root may never be on the list; the fence reports it as a breach.
- Fence A and the trait-impl check keep the shipped-artifact closure (normal and
  build edges only). They answer a different question.

## Consequences

- The measured closure grows from 19 to 21 workspace packages: `parko-kirra`
  and `kirra-ota-installer` (both reached by `kirra-verifier`'s dev edges). The
  fence is still **INTACT**: neither reaches Kirra World.
- `parko-kirra` is now protected against a future World edge without being made
  a safety root, so its own closure did not need a separate review for this ADR.
- The rejected options: making `parko-kirra` a safety root fixes only this crate
  and leaves the next one admitted; recording it as an assumption of use relies on
  a reviewer remembering, which is what the fence exists to replace.
- Controls: t44 (a dev edge onto a non-doer crate that depends on Kirra World is
  red, and was green under the old rule), t45 (the same shape through a named
  doer stays green), t46 (a safety root on the doer list is red).
