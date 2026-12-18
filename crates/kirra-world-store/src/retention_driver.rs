//! The retention driver's acting half — ADR-0040's Tier 1 exit criterion.
//!
//! `kirra_world::retention` decides *what* a retention pass should compact;
//! [`crate::WorldStore::compact_range`] knows *how* to remove it. Until this
//! module, nothing joined them: no code anywhere in the workspace called
//! `compact_range`, which is why the horizons OQ2 ruled had never been enforced
//! and D-20/D-21 measured 15.79 days to fill 8 GiB at 10 Hz.
//!
//! Two pieces live here, and the split is the point:
//!
//! * [`WorldStore::retention_survey`] — asks the log the four questions the pure
//!   policy needs answered, and nothing else. No decision is taken here.
//! * [`WorldStore::run_retention_pass`] — survey → `decide` → act. The only
//!   place in the workspace that calls `compact_range` on a policy's authority.
//!
//! # Retention ages on TRANSACTION time, not valid time
//!
//! The blueprint's records are bitemporal, so the choice has to be made
//! explicitly rather than fall out of whichever column was handy.
//!
//! `txn_time_ms` — when the system *learned* the fact — is the right axis
//! because retention exists to bound **disk**, and disk grows on insertion. It
//! is also monotonic with `generation`, so "older than the cutoff" and "earlier
//! in the log" agree.
//!
//! `valid_from_ms` would be wrong in both directions, and neither failure is
//! hypothetical for a robot: a **backdated** import (a floor plan describing
//! last year) would be eligible for deletion the moment it arrived, and a
//! **future-dated** claim (a scheduled task) would never age out at all. Disk
//! pressure does not care when a fact was true.
//!
//! # What this module does NOT do
//!
//! It does not reclaim space. Deleting rows returns pages to SQLite's free
//! list; the file does not shrink. D-3 measured what `VACUUM` actually costs — a
//! ~1× free-space reserve and a total write blackout — so
//! [`crate::compaction`] deliberately does not call it, and neither does this.
//! A pass that compacts successfully has bounded *growth*, not recovered bytes.

use crate::{StoreError, WorldStore};
use kirra_world::observation::DomainInstant;
use kirra_world::retention::{
    decide, Blocker, CompactablePrefix, Eligibility, RetentionDecision, RetentionPolicy,
    RetentionSurvey,
};
use rusqlite::{params, OptionalExtension};

/// Most disjoint spans one pass compacts around projection heads.
///
/// Bounds the work (and the write lock) of a single pass: each span is one
/// `compact_range` call with its own citation. A log holding more head-separated
/// spans than this is worked down over successive passes, oldest first.
pub const MAX_AROUND_HEAD_SPANS_PER_PASS: usize = 64;

/// What one retention pass did.
///
/// Carries the [`RetentionDecision`] that produced it, so a caller logging this
/// can say *why* nothing happened — the distinction the four-outcome decision
/// exists to preserve, and which would be thrown away by returning a bare count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPassReport {
    /// What the policy decided, given the survey.
    pub decision: RetentionDecision,
    /// Generations removed, or `None` if the pass compacted nothing.
    pub compacted: Option<(i64, i64)>,
    /// Spans compacted **around** projection heads — §11.3's pre-agreed
    /// escalation, applied only when the binding blocker was a head. Empty when
    /// the escalation did not apply or found nothing between heads.
    pub around_heads: Vec<(i64, i64)>,
}

impl RetentionPassReport {
    /// Whether the pass removed anything at all.
    #[must_use]
    pub fn made_progress(&self) -> bool {
        self.compacted.is_some() || !self.around_heads.is_empty()
    }

    /// Whether retention made no progress **and** something is pinning it.
    ///
    /// The condition worth alerting on, forwarded from
    /// [`RetentionDecision::is_pinned`]: a long-lived protected event can hold a
    /// large raw span, so the store keeps growing while retention truthfully
    /// reports doing nothing. A head-blocked pass that compacted around its
    /// heads made progress and is not pinned.
    #[must_use]
    pub fn is_pinned(&self) -> bool {
        self.decision.is_pinned() && !self.made_progress()
    }
}

impl WorldStore {
    /// Ask the log what a retention pass has to work with.
    ///
    /// Pure-ish by construction: this only *reads*, and every judgement is left
    /// to [`kirra_world::retention::decide`]. Splitting it this way is what lets
    /// the decision be tested exhaustively without a database — see the survey
    /// tests in `kirra_world::retention`.
    ///
    /// # Errors
    ///
    /// * [`StoreError::Sqlite`] on a query failure.
    /// * [`StoreError::RetentionPolicyRefused`] if the policy refuses the clock
    ///   it was given (a non-wall-clock instant), or if the log's own answers
    ///   contradict each other badly enough that
    ///   [`RetentionSurvey::new`] refuses them — which would mean two of the
    ///   queries below disagree, and acting on that would compact a log nobody
    ///   observed.
    pub fn retention_survey(
        &self,
        policy: &RetentionPolicy,
        now: DomainInstant,
    ) -> Result<RetentionSurvey, StoreError> {
        let cutoff = policy
            .raw_cutoff_ms(now)
            .map_err(StoreError::RetentionPolicyRefused)?;

        let oldest: Option<i64> = self
            .conn
            .query_row("SELECT MIN(generation) FROM world_events", [], |r| r.get(0))
            .optional()?
            .flatten();

        // An empty log is not an error and not "blocked" — there is simply
        // nothing old enough, which is also the correct answer for a store that
        // has never been written to.
        let Some(oldest) = oldest else {
            return RetentionSurvey::new(1, Eligibility::NothingOldEnough)
                .map_err(StoreError::RetentionPolicyRefused);
        };

        // The age question. Cast to i64 saturating: cutoff is a u64 from the
        // pure policy, and txn_time_ms is a signed column. A cutoff beyond
        // i64::MAX would make everything eligible, so it is clamped rather than
        // wrapped — the same fail-closed direction the policy's own saturating
        // subtraction takes.
        let cutoff_i64 = i64::try_from(cutoff).unwrap_or(i64::MAX);
        let newest_past_cutoff: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(generation) FROM world_events WHERE txn_time_ms < ?1",
                params![cutoff_i64],
                |r| r.get(0),
            )
            .optional()?
            .flatten();

        let Some(newest) = newest_past_cutoff else {
            return RetentionSurvey::new(oldest_u64(oldest), Eligibility::NothingOldEnough)
                .map_err(StoreError::RetentionPolicyRefused);
        };

        let prefix = self.compactable_prefix_with_blocker(oldest, newest)?;
        RetentionSurvey::new(
            oldest_u64(oldest),
            Eligibility::Aged {
                newest: oldest_u64(newest),
                prefix,
            },
        )
        .map_err(StoreError::RetentionPolicyRefused)
    }

    /// [`WorldStore::largest_compactable_prefix`], but reporting **which**
    /// refusal stopped it.
    ///
    /// The existing helper returns only the limit, which is all a retry needs.
    /// The policy needs more: `ProtectedClass` and `ProjectionHead` are
    /// different situations — one is a requirement, the other carries §11.3's
    /// pre-agreed escalation — and a driver that cannot tell them apart cannot
    /// act on that difference. See [`Blocker::may_compact_around`].
    fn compactable_prefix_with_blocker(
        &self,
        lo: i64,
        hi: i64,
    ) -> Result<CompactablePrefix, StoreError> {
        let protected: Option<i64> = self
            .conn
            .query_row(
                "SELECT MIN(generation) FROM world_events
                 WHERE generation BETWEEN ?1 AND ?2 AND retention_class <> 'raw'",
                params![lo, hi],
                |r| r.get(0),
            )
            .optional()?
            .flatten();

        let head: Option<i64> = if self.has_projections()? {
            self.conn
                .query_row(
                    "SELECT MIN(e.generation) FROM world_events e
                     JOIN world_current c ON c.generation = e.generation
                     WHERE e.generation BETWEEN ?1 AND ?2",
                    params![lo, hi],
                    |r| r.get(0),
                )
                .optional()?
                .flatten()
        } else {
            None
        };

        // The BINDING blocker is the earliest one — it is what actually stops
        // the prefix. On a tie the protected class wins: it is the stronger
        // refusal (a requirement rather than a conservative simplification), so
        // reporting it never over-promises what the escalation may do.
        let binding = match (protected, head) {
            (None, None) => None,
            (Some(p), None) => Some((p, Blocker::ProtectedClass)),
            (None, Some(h)) => Some((h, Blocker::ProjectionHead)),
            (Some(p), Some(h)) => Some(if p <= h {
                (p, Blocker::ProtectedClass)
            } else {
                (h, Blocker::ProjectionHead)
            }),
        };

        Ok(match binding {
            None => CompactablePrefix::Through {
                through: oldest_u64(hi),
                blocker: None,
            },
            Some((at, blocker)) if at <= lo => CompactablePrefix::Nothing { blocker },
            Some((at, blocker)) => CompactablePrefix::Through {
                through: oldest_u64(at - 1),
                blocker: Some(blocker),
            },
        })
    }

    /// Run one retention pass: survey, decide, act.
    ///
    /// **This is the only call to [`WorldStore::compact_range`] made on a
    /// policy's authority anywhere in the workspace.** Everything else that
    /// compacts does so because a test or an operator asked for a specific
    /// range.
    ///
    /// Idempotent in the sense that matters: running it twice in a row on an
    /// unchanged log compacts once and then reports `NothingOldEnough` or a
    /// blocked outcome, because the first pass removed what was eligible.
    ///
    /// # Errors
    ///
    /// * [`StoreError::RetentionPolicyRefused`] — see
    ///   [`WorldStore::retention_survey`].
    /// * Whatever [`WorldStore::compact_range`] returns. Note that a refusal
    ///   there is **not** expected: the survey already excluded protected
    ///   classes and projection heads from the range, so a
    ///   `ProtectedClassInRange` or `ProjectionHeadInRange` error here means the
    ///   log changed between the survey and the compaction, and is propagated
    ///   rather than swallowed.
    pub fn run_retention_pass(
        &mut self,
        policy: &RetentionPolicy,
        now: DomainInstant,
    ) -> Result<RetentionPassReport, StoreError> {
        let survey = self.retention_survey(policy, now)?;
        let decision = decide(&survey);
        let now_ms = i64::try_from(now.ms).unwrap_or(i64::MAX);

        let compacted = match decision.range() {
            Some((lo, hi)) => {
                let lo = i64::try_from(lo).unwrap_or(i64::MAX);
                let hi = i64::try_from(hi).unwrap_or(i64::MAX);
                self.compact_range(lo, hi, now_ms)?;
                Some((lo, hi))
            }
            None => None,
        };

        // §11.3's pre-agreed escalation, and ONLY for the refusal it was agreed
        // for: `Blocker::may_compact_around` is the gate, so a protected class
        // can never reach this branch.
        let head_at = match decision {
            RetentionDecision::FullyBlocked {
                blocker,
                at_generation,
            } if blocker.may_compact_around() => Some(at_generation),
            RetentionDecision::CompactPartial { hi, blocker, .. }
                if blocker.may_compact_around() =>
            {
                Some(hi.saturating_add(1))
            }
            _ => None,
        };
        let around_heads = match (head_at, survey.eligibility()) {
            (Some(from), Eligibility::Aged { newest, .. }) => {
                let from = i64::try_from(from).unwrap_or(i64::MAX);
                let newest = i64::try_from(newest).unwrap_or(i64::MAX);
                self.compact_around_heads(from, newest, now_ms)?
            }
            _ => Vec::new(),
        };

        Ok(RetentionPassReport {
            decision,
            compacted,
            around_heads,
        })
    }

    /// Compact the raw spans BETWEEN projection heads in `from..=newest` —
    /// §11.3's pre-agreed escalation ("compact *around* heads instead").
    ///
    /// Why it is needed, measured rather than argued
    /// (`KIRRA-WM-SIGHTING-001` slice 3): a label sighted once and never again
    /// keeps that sighting as its projection head forever. Without this, the
    /// oldest-prefix rule stops at that head on every later pass, and every
    /// row written after it is retained indefinitely — retention is pinned by
    /// one forgotten cup. `tests/sighting_retention_bound.rs` drives exactly
    /// that and holds the store to a bound.
    ///
    /// The window ends before the first **protected-class** event at or after
    /// `from`: that refusal is a policy unit, refused whole, and is never
    /// compacted around. Heads themselves are never removed, so
    /// `rebuild_projections` still reproduces the fold — the property the head
    /// refusal exists for. Each span is its own `compact_range` call with its
    /// own citation, which the citation model already supports.
    ///
    /// At most [`MAX_AROUND_HEAD_SPANS_PER_PASS`] spans per call; the rest is
    /// left for the next pass, oldest first.
    fn compact_around_heads(
        &mut self,
        from: i64,
        newest: i64,
        now_ms: i64,
    ) -> Result<Vec<(i64, i64)>, StoreError> {
        if from > newest || !self.has_projections()? {
            return Ok(Vec::new());
        }
        let protected: Option<i64> = self
            .conn
            .query_row(
                "SELECT MIN(generation) FROM world_events
                 WHERE generation BETWEEN ?1 AND ?2 AND retention_class <> 'raw'",
                params![from, newest],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let end = protected.map_or(newest, |p| (p - 1).min(newest));
        if end < from {
            return Ok(Vec::new());
        }

        // Walk the heads in pages, compacting the rows between them. The
        // budget counts compactions actually made, not heads seen, so a pass
        // never stalls on a stretch of heads whose gaps are already empty
        // (the earlier "first 64 heads" window did exactly that once 65 old
        // heads remained). Each page starts past the last head, so the walk
        // always advances and ends at `end`.
        const HEAD_PAGE: i64 = 256;
        let mut done = Vec::new();
        let mut cursor = from;
        while cursor <= end {
            let heads: Vec<i64> = {
                let mut stmt = self.conn.prepare(
                    "SELECT e.generation FROM world_events e
                     JOIN world_current c ON c.generation = e.generation
                     WHERE e.generation BETWEEN ?1 AND ?2
                     ORDER BY e.generation LIMIT ?3",
                )?;
                let rows =
                    stmt.query_map(params![cursor, end, HEAD_PAGE], |r| r.get::<_, i64>(0))?;
                rows.collect::<Result<_, _>>()?
            };
            let last_page = i64::try_from(heads.len()).unwrap_or(i64::MAX) < HEAD_PAGE;
            let mut gaps: Vec<(i64, i64)> = Vec::new();
            for &h in &heads {
                if h > cursor {
                    gaps.push((cursor, h - 1));
                }
                cursor = h + 1;
            }
            if last_page {
                if cursor <= end {
                    gaps.push((cursor, end));
                }
                cursor = end + 1;
            }
            for (lo, hi) in gaps {
                for (first, last) in self.compactable_runs(lo, hi)? {
                    self.compact_range(first, last, now_ms)?;
                    done.push((first, last));
                    if done.len() >= MAX_AROUND_HEAD_SPANS_PER_PASS {
                        return Ok(done);
                    }
                }
            }
        }
        Ok(done)
    }

    /// The runs of rows in a head-free gap that can each be compacted as one
    /// span: the gap split at every existing citation (a span may not cross
    /// one — `CitationInRange`), each piece tightened to the rows still
    /// present (an empty piece is skipped; reusing a cited `lo` would collide
    /// with that citation's key — the slice-3 bound test hit exactly that).
    fn compactable_runs(&self, lo: i64, hi: i64) -> Result<Vec<(i64, i64)>, StoreError> {
        let cited: Vec<(i64, i64)> = if self.has_table("compaction_citations")? {
            let mut stmt = self.conn.prepare(
                "SELECT lo_generation, hi_generation FROM compaction_citations
                 WHERE lo_generation <= ?2 AND hi_generation >= ?1
                 ORDER BY lo_generation",
            )?;
            let rows = stmt.query_map(params![lo, hi], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        let mut pieces = Vec::new();
        let mut start = lo;
        for (c_lo, c_hi) in cited {
            if c_lo > start {
                pieces.push((start, c_lo - 1));
            }
            start = start.max(c_hi + 1);
        }
        if start <= hi {
            pieces.push((start, hi));
        }
        let mut runs = Vec::new();
        for (a, b) in pieces {
            let (first, last): (Option<i64>, Option<i64>) = self.conn.query_row(
                "SELECT MIN(generation), MAX(generation) FROM world_events
                 WHERE generation BETWEEN ?1 AND ?2",
                params![a, b],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if let (Some(first), Some(last)) = (first, last) {
                runs.push((first, last));
            }
        }
        Ok(runs)
    }
}

/// Generations are `INTEGER PRIMARY KEY` and start at 1, so this is total in
/// practice; a negative generation would mean the schema's own invariant is
/// broken, and clamping to 0 keeps that from becoming a panic in a maintenance
/// path.
fn oldest_u64(g: i64) -> u64 {
    u64::try_from(g).unwrap_or(0)
}

/// Re-exported so a caller driving retention needs one import, not two.
pub use kirra_world::retention::{
    RetentionDecision as Decision, RetentionError as PolicyError, RetentionPolicy as Policy,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClaimStatus, EventId, NewEvent, ObservationId, WriterClass};
    use kirra_world::observation::ClockDomain;
    use kirra_world::retention::RetentionError;

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    fn now(ms: i64) -> DomainInstant {
        DomainInstant {
            ms: u64::try_from(ms).unwrap(),
            domain: ClockDomain::System,
        }
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "kirra-world-retention-{}-{}.sqlite",
            name,
            std::process::id()
        ));
        for s in ["", "-wal", "-shm"] {
            let mut q = p.as_os_str().to_os_string();
            q.push(s);
            let _ = std::fs::remove_file(std::path::PathBuf::from(q));
        }
        p
    }

    fn append(
        s: &mut WorldStore,
        id: &str,
        subject: &str,
        txn_time_ms: i64,
        valid_from_ms: i64,
        retention_class: &str,
    ) {
        // One string, two types. The fixture conflates them, as fixtures may —
        // but it now has to say so, rather than the conflation being invisible
        // in a pair of adjacent `&str`s.
        let event_id = EventId::new(id).expect("admissible event id");
        let observation_id = ObservationId::new(id).expect("admissible observation id");
        s.append(&NewEvent {
            event_id: &event_id,
            observation_id: &observation_id,
            txn_time_ms,
            valid_from_ms,
            valid_to_ms: None,
            source: "sensor-a",
            source_version: "0.1.0",
            writer_class: WriterClass::Sensor,
            claim_status: ClaimStatus::Confirmed,
            provenance: &[],
            frame_id: None,
            map_id: None,
            kind: "observation",
            subject,
            subject_ref: None,
            predicate: Some("at"),
            object: Some("bench"),
            payload: r#"{"n":1}"#,
            payload_schema: 1,
            retention_class,
            trust: None,
        })
        .expect("append");
    }

    #[test]
    fn an_empty_log_has_nothing_old_enough_rather_than_erroring() {
        // Also the correct answer for a store that has never been written to,
        // which is why this is not an error case.
        let s = WorldStore::open(&tmp("empty")).unwrap();
        let survey = s
            .retention_survey(&RetentionPolicy::oq2(), now(400 * DAY_MS))
            .unwrap();
        assert_eq!(decide(&survey), RetentionDecision::NothingOldEnough);
    }

    #[test]
    fn a_young_log_is_not_eligible() {
        let mut s = WorldStore::open(&tmp("young")).unwrap();
        append(&mut s, "e-1", "a", 10 * DAY_MS, 10 * DAY_MS, "raw");
        let survey = s
            .retention_survey(&RetentionPolicy::oq2(), now(20 * DAY_MS))
            .unwrap();
        assert_eq!(decide(&survey), RetentionDecision::NothingOldEnough);
    }

    #[test]
    fn retention_ages_on_transaction_time_not_valid_time() {
        // THE choice this module documents. A BACKDATED import: recorded now,
        // describing a year ago. Ageing on valid_from_ms would make it eligible
        // for deletion on arrival.
        let mut s = WorldStore::open(&tmp("backdated")).unwrap();
        append(&mut s, "e-1", "a", 400 * DAY_MS, 0, "raw");

        let survey = s
            .retention_survey(&RetentionPolicy::oq2(), now(401 * DAY_MS))
            .unwrap();
        assert_eq!(
            decide(&survey),
            RetentionDecision::NothingOldEnough,
            "a just-recorded event must not be eligible because it describes the past"
        );
    }

    #[test]
    fn a_protected_class_pins_the_prefix_and_is_reported_as_such() {
        // The failure mode the four-outcome decision exists to surface: a
        // long-lived protected event in front of raw traffic. The store keeps
        // growing while retention truthfully reports doing nothing.
        let mut s = WorldStore::open(&tmp("pinned")).unwrap();
        append(&mut s, "e-1", "a", DAY_MS, DAY_MS, "incident");
        append(&mut s, "e-2", "b", 2 * DAY_MS, 2 * DAY_MS, "raw");
        append(&mut s, "e-3", "c", 3 * DAY_MS, 3 * DAY_MS, "raw");

        let survey = s
            .retention_survey(&RetentionPolicy::oq2(), now(100 * DAY_MS))
            .unwrap();
        let d = decide(&survey);
        assert_eq!(
            d,
            RetentionDecision::FullyBlocked {
                blocker: Blocker::ProtectedClass,
                at_generation: 1,
            }
        );
        assert!(d.is_pinned(), "this is the condition worth alerting on");
        // And the escalation §11.3 pre-agreed does NOT apply to this refusal.
        assert!(!Blocker::ProtectedClass.may_compact_around());
    }

    #[test]
    fn a_pass_with_no_projections_compacts_the_whole_eligible_range() {
        // Projections are opt-in (ADR-0041 D-20 keeps a fresh store from
        // materialising them), so with none built there is no head to refuse
        // and the entire aged range is compactable.
        let mut s = WorldStore::open(&tmp("compacts")).unwrap();
        for i in 1..=4 {
            append(
                &mut s,
                &format!("e-{i}"),
                "subj",
                i * DAY_MS,
                i * DAY_MS,
                "raw",
            );
        }
        assert!(!s.has_projections().unwrap());

        let report = s
            .run_retention_pass(&RetentionPolicy::oq2(), now(100 * DAY_MS))
            .expect("pass");

        assert_eq!(report.compacted, Some((1, 4)));
        assert_eq!(report.decision, RetentionDecision::Compact { lo: 1, hi: 4 });
        assert!(!report.is_pinned());
        // The chain still verifies ACROSS the hole — what compaction-with-
        // citation buys, and the reason this is not a plain DELETE.
        s.verify_chain().expect("chain intact across the citation");
    }

    #[test]
    fn a_projection_head_stops_the_prefix_at_the_head() {
        // With projections built, the newest event for a subject IS its current
        // claim, so compaction must stop before it — otherwise
        // rebuild_projections would no longer reproduce the incremental fold.
        let mut s = WorldStore::open(&tmp("head")).unwrap();
        for i in 1..=4 {
            append(
                &mut s,
                &format!("e-{i}"),
                "subj",
                i * DAY_MS,
                i * DAY_MS,
                "raw",
            );
        }
        s.rebuild_projections().expect("build projections");
        assert!(s.has_projections().unwrap());

        let report = s
            .run_retention_pass(&RetentionPolicy::oq2(), now(100 * DAY_MS))
            .expect("pass");

        assert_eq!(report.compacted, Some((1, 3)), "generation 4 is the head");
        assert_eq!(
            report.decision,
            RetentionDecision::CompactPartial {
                lo: 1,
                hi: 3,
                blocker: Blocker::ProjectionHead,
            }
        );
        // Progress, so not pinned — and this refusal is the one §11.3 pre-agreed
        // an escalation for, unlike a protected class.
        assert!(!report.is_pinned());
        assert!(Blocker::ProjectionHead.may_compact_around());
        s.verify_chain().expect("chain intact across the citation");
    }

    /// §11.3's escalation: a head that will never be superseded (a label
    /// sighted once) no longer pins everything after it. The raw span between
    /// heads is compacted; both heads survive, and a rebuild still reproduces
    /// the fold.
    #[test]
    fn a_never_superseded_head_is_compacted_around_not_behind() {
        let mut s = WorldStore::open(&tmp("around")).unwrap();
        append(&mut s, "e-1", "ghost", DAY_MS, DAY_MS, "raw");
        for i in 2..=5 {
            append(
                &mut s,
                &format!("e-{i}"),
                "cup",
                i * DAY_MS,
                i * DAY_MS,
                "raw",
            );
        }
        s.rebuild_projections().unwrap();
        let before = s.projection_state_digest().unwrap();

        let report = s
            .run_retention_pass(&RetentionPolicy::oq2(), now(100 * DAY_MS))
            .expect("pass");

        assert_eq!(
            report.decision,
            RetentionDecision::FullyBlocked {
                blocker: Blocker::ProjectionHead,
                at_generation: 1,
            },
            "the oldest-prefix rule alone is stuck at the ghost's head"
        );
        assert_eq!(report.compacted, None);
        assert_eq!(report.around_heads, vec![(2, 4)], "gen 5 is cup's head");
        assert!(report.made_progress() && !report.is_pinned());
        assert_eq!(s.count().unwrap(), 2, "exactly the two heads remain");

        s.verify_chain().expect("chain intact across the citation");
        assert_eq!(s.projection_state_digest().unwrap(), before);
        s.rebuild_projections().unwrap();
        assert_eq!(
            s.projection_state_digest().unwrap(),
            before,
            "a rebuild must still reproduce the fold — heads were never removed"
        );
    }

    /// Past the first page of old heads, a pass still reaches eligible rows:
    /// the budget counts compactions, not heads seen. (Review finding on
    /// #1511: with 65+ old heads the earlier window never moved.)
    #[test]
    fn many_old_heads_do_not_stall_the_pass() {
        let mut s = WorldStore::open(&tmp("many-heads")).unwrap();
        let heads = i64::try_from(MAX_AROUND_HEAD_SPANS_PER_PASS).unwrap() + 6;
        for g in 1..=heads {
            append(
                &mut s,
                &format!("h-{g}"),
                &format!("once-{g}"),
                g * 1000,
                g * 1000,
                "raw",
            );
        }
        for k in 1..=3 {
            let g = heads + k;
            append(&mut s, &format!("c-{k}"), "cup", g * 1000, g * 1000, "raw");
        }
        s.rebuild_projections().unwrap();

        let report = s
            .run_retention_pass(&RetentionPolicy::oq2(), now(100 * DAY_MS))
            .expect("pass");
        assert_eq!(report.around_heads, vec![(heads + 1, heads + 2)]);
        assert!(!report.is_pinned());
        s.verify_chain().expect("chain intact");
    }

    /// A gap holding an earlier citation is compacted either side of it,
    /// never across it. (Review finding on #1511: heads 3 and 5 superseded
    /// after 2 and 4 were cited made one span 3..5 over the citation at 4.)
    #[test]
    fn a_later_pass_compacts_either_side_of_an_earlier_citation() {
        let mut s = WorldStore::open(&tmp("around-citation")).unwrap();
        for (g, subject) in [
            (1, "ghost"),
            (2, "p"),
            (3, "a"),
            (4, "q"),
            (5, "b"),
            (6, "p"),
            (7, "q"),
        ] {
            append(
                &mut s,
                &format!("e-{g}"),
                subject,
                g * DAY_MS,
                g * DAY_MS,
                "raw",
            );
        }
        s.rebuild_projections().unwrap();
        let first = s
            .run_retention_pass(&RetentionPolicy::oq2(), now(100 * DAY_MS))
            .expect("pass 1");
        assert_eq!(first.around_heads, vec![(2, 2), (4, 4)]);

        append(&mut s, "e-8", "a", 8 * DAY_MS, 8 * DAY_MS, "raw");
        append(&mut s, "e-9", "b", 9 * DAY_MS, 9 * DAY_MS, "raw");
        s.rebuild_projections().unwrap();
        let second = s
            .run_retention_pass(&RetentionPolicy::oq2(), now(100 * DAY_MS))
            .expect("pass 2");
        assert_eq!(second.around_heads, vec![(3, 3), (5, 5)]);
        s.verify_chain()
            .expect("chain intact across four citations");
        assert!(
            matches!(
                s.compact_range(2, 4, 100 * DAY_MS),
                Err(StoreError::CitationInRange { lo_generation: 2 })
            ),
            "the store itself refuses a span over an existing citation"
        );
    }

    /// The escalation is gated on `may_compact_around`: it stops before a
    /// protected-class event and never compacts around one.
    #[test]
    fn compacting_around_heads_stops_at_a_protected_class() {
        let mut s = WorldStore::open(&tmp("around-protected")).unwrap();
        append(&mut s, "e-1", "ghost", DAY_MS, DAY_MS, "raw");
        append(&mut s, "e-2", "cup", 2 * DAY_MS, 2 * DAY_MS, "raw");
        append(&mut s, "e-3", "cup", 3 * DAY_MS, 3 * DAY_MS, "raw");
        append(&mut s, "e-4", "crash", 4 * DAY_MS, 4 * DAY_MS, "incident");
        append(&mut s, "e-5", "cup", 5 * DAY_MS, 5 * DAY_MS, "raw");
        append(&mut s, "e-6", "cup", 6 * DAY_MS, 6 * DAY_MS, "raw");
        s.rebuild_projections().unwrap();

        let report = s
            .run_retention_pass(&RetentionPolicy::oq2(), now(100 * DAY_MS))
            .expect("pass");

        assert_eq!(
            report.around_heads,
            vec![(2, 3)],
            "the window ends before the incident; 5 lies beyond it and stays"
        );
        assert_eq!(
            s.count().unwrap(),
            4,
            "ghost, incident, cup 5 and cup's head 6"
        );
        s.verify_chain().expect("chain intact");
    }

    #[test]
    fn a_second_pass_on_an_unchanged_log_compacts_nothing() {
        // Idempotent in the sense that matters: the first pass removed what was
        // eligible, so the second has nothing to do and says so.
        let mut s = WorldStore::open(&tmp("idempotent")).unwrap();
        for i in 1..=4 {
            append(
                &mut s,
                &format!("e-{i}"),
                "same-subject",
                i * DAY_MS,
                i * DAY_MS,
                "raw",
            );
        }
        let policy = RetentionPolicy::oq2();
        let first = s.run_retention_pass(&policy, now(100 * DAY_MS)).unwrap();
        assert!(first.compacted.is_some());

        let second = s.run_retention_pass(&policy, now(100 * DAY_MS)).unwrap();
        assert_eq!(second.compacted, None);
    }

    #[test]
    fn a_non_wall_clock_is_refused_rather_than_used() {
        // Retention is the one irreversible maintenance operation here, so the
        // clock-domain rule is enforced at this boundary too, not just in the
        // pure policy.
        let s = WorldStore::open(&tmp("boundary-clock")).unwrap();
        let boundary = DomainInstant {
            ms: 400 * 24 * 60 * 60 * 1000,
            domain: ClockDomain::Boundary,
        };
        assert!(matches!(
            s.retention_survey(&RetentionPolicy::oq2(), boundary),
            Err(StoreError::RetentionPolicyRefused(
                RetentionError::NotWallClock(ClockDomain::Boundary)
            ))
        ));
    }
}
