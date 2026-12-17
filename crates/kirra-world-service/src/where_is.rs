//! **"Where is X?" — answered from Kirra World, on the World side of the seam.**
//!
//! `KIRRA-WM-SIGHTING-001` slice 4. Two typed questions, both through the
//! [`QueryEngine`]:
//!
//! 1. [`Resolve`] — which subject the operator's words name;
//! 2. [`Ask`] — what is currently known about that subject, with the RULED
//!    freshness (`(sighting, last_seen_at)` = 5 minutes).
//!
//! and one conversion: the `last_seen_at` answer becomes a
//! [`WhereIsOutcome`] carrying a place name and a recency CATEGORY. Nothing
//! numeric crosses to Mick — not an age, not a timestamp, not a generation —
//! so the renderer can say *"just now"* or *"a while ago"* and cannot ask a
//! second question with what it was given.
//!
//! Nothing here decides anything. The place is the stored object, the recency
//! is the validity the freshness table already resolved, and every refusal is
//! the family's own.

use kirra_explain_types::{SightingRecency, WhereIsOutcome};
use kirra_world_store::{Validity, WorldStore};

use crate::freshness::FreshnessSource;
use crate::query::{Ask, QueryEngine};
use crate::read_view::{AskError, WorldLookup};
use crate::resolve::{resolve_sighting_name, ResolveLookup, MAX_NAME_CHARS};
use kirra_world_store::sighting_record::SIGHTING_PREDICATE_TOKEN;

/// Why a "where is" question was not asked.
#[derive(Debug)]
pub enum WhereIsError {
    /// The words were empty after normalization, or longer than
    /// [`MAX_NAME_CHARS`]. A caller-side fault.
    NotAName,
    /// The store could not be read.
    Read(AskError),
}

impl std::fmt::Display for WhereIsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAName => write!(
                f,
                "a name is required: at least one letter or digit, at most {MAX_NAME_CHARS} characters"
            ),
            Self::Read(e) => write!(f, "Kirra World could not be read: {e}"),
        }
    }
}

/// How many times a "where is" question is re-asked when Kirra World changes
/// between its two reads, before it is answered as unavailable. A fold is a
/// short write; two in a row landing exactly between two reads is already
/// unusual, three is a store being written continuously faster than it can
/// be read, and the honest answer then is "could not get a stable answer".
pub const WHERE_IS_ATTEMPTS: usize = 3;

/// Answer "where is `name`?" at `now_ms`.
///
/// # Both reads see one state
///
/// The name is resolved in one snapshot and the subject asked about in
/// another ([`Ask`] opens its own). A fold landing between them could add a
/// second `red_cup` and move `red cup` — and the answer would be `Located`
/// at the NEW place although that state makes the name `Ambiguous`. So the
/// two snapshot coordinates are compared: equal means both reads saw the
/// same projections and the answer stands; different means the question is
/// asked again, at most [`WHERE_IS_ATTEMPTS`] times, then refused as
/// unavailable. Never answered from two states.
///
/// # Errors
///
/// [`WhereIsError::NotAName`] for a question that was not asked;
/// [`WhereIsError::Read`] when the store cannot answer. Every domain outcome —
/// seen, unseen, ambiguous, too many candidates to resolve — is an `Ok`.
pub fn where_is(
    store: &WorldStore,
    name: &str,
    now_ms: i64,
) -> Result<WhereIsOutcome, WhereIsError> {
    where_is_with(store, name, now_ms, || {})
}

/// [`where_is`] with a hook run between the two reads — the seam the
/// interleaved-fold regression test drives. Production passes a no-op.
fn where_is_with(
    store: &WorldStore,
    name: &str,
    now_ms: i64,
    mut between_reads: impl FnMut(),
) -> Result<WhereIsOutcome, WhereIsError> {
    for _ in 0..WHERE_IS_ATTEMPTS {
        let (lookup, resolved_at) =
            resolve_sighting_name(store, name).map_err(WhereIsError::Read)?;
        let subject = match lookup {
            ResolveLookup::Resolved { subject } => subject,
            ResolveLookup::Ambiguous { candidates } => {
                return Ok(WhereIsOutcome::Ambiguous { candidates })
            }
            ResolveLookup::NotSeen => return Ok(WhereIsOutcome::NotSeen),
            ResolveLookup::NotAName => return Err(WhereIsError::NotAName),
            ResolveLookup::TooManyCandidates => {
                return Ok(WhereIsOutcome::Unavailable {
                    reason: "too many seen things to match the name against".to_owned(),
                })
            }
        };
        between_reads();
        let composed = QueryEngine::new(store, FreshnessSource::Ruled)
            .execute(Ask {
                subject: subject.clone(),
                now_ms,
            })
            .map_err(WhereIsError::Read)?;
        if composed.coordinate() != &resolved_at {
            continue;
        }
        return Ok(located(subject, composed.lookup()));
    }
    Ok(WhereIsOutcome::Unavailable {
        reason: "Kirra World kept changing while the question was being answered".to_owned(),
    })
}

/// The `last_seen_at` answer as a place and a recency category.
fn located(subject: String, lookup: &WorldLookup) -> WhereIsOutcome {
    let WorldLookup::Answered(answers) = lookup else {
        // The same snapshot state named this subject as holding a sighting,
        // so this is a sighting not in force at this clock. Said as unseen,
        // never invented.
        return WhereIsOutcome::NotSeen;
    };
    let Some(seen) = answers
        .iter()
        .find(|a| a.predicate() == Some(SIGHTING_PREDICATE_TOKEN))
    else {
        return WhereIsOutcome::NotSeen;
    };
    let Some(place) = seen.object() else {
        return WhereIsOutcome::Unavailable {
            reason: "the sighting names no place".to_owned(),
        };
    };
    let recency = match seen.validity() {
        Validity::Fresh => SightingRecency::Recent,
        Validity::Stale => SightingRecency::Stale,
        // A sighting is bounded by its ruled row, so neither occurs for one
        // written through RecordSighting. Refused rather than rendered: a
        // "where" answer that cannot say how recent it is says nothing.
        Validity::Expired | Validity::Timeless => {
            return WhereIsOutcome::Unavailable {
                reason: "the sighting's recency cannot be classified".to_owned(),
            }
        }
    };
    WhereIsOutcome::Located {
        subject,
        place: place.to_owned(),
        recency,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandEngine, RecordSighting};
    use kirra_world::observation::{ClockDomain, DomainInstant};
    use kirra_world::reference::{EventId, FrameId, MapId, ObservationId};
    use kirra_world::sighting::{
        decide_sighting, Detection, EgoPose, Localization, PlaceAnchor, PlaceSet, SightingPolicy,
    };
    use kirra_world_store::sighting_record::SightingRow;

    const T0: u64 = 1_700_000_000_000;

    fn tmp(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "kirra-where-unit-{name}-{}.sqlite",
            std::process::id()
        ));
        for suffix in ["", "-wal", "-shm"] {
            let mut q = p.as_os_str().to_os_string();
            q.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(q));
        }
        p
    }

    /// Record `label` seen at the place nearest `x_m` (workbench at 1, dock
    /// at 5) and fold, through the production write door.
    fn see(store: &mut WorldStore, n: u32, label: &str, x_m: f64) {
        let at = DomainInstant {
            ms: T0 + u64::from(n),
            domain: ClockDomain::System,
        };
        let map = MapId::new("r2-lab-v1").expect("map");
        let frame = FrameId::new("map").expect("frame");
        let places = PlaceSet::new(
            map.clone(),
            frame.clone(),
            vec![
                PlaceAnchor {
                    key: "workbench".into(),
                    x_m: 1.0,
                    y_m: 0.0,
                },
                PlaceAnchor {
                    key: "dock".into(),
                    x_m: 5.0,
                    y_m: 0.0,
                },
            ],
        )
        .expect("places");
        let pose = EgoPose {
            x_m: 0.0,
            y_m: 0.0,
            heading_rad: 0.0,
            at,
            map,
            frame,
            localization: Localization::MapLocalized,
        };
        let detection = Detection {
            label: label.into(),
            x_m,
            y_m: 0.0,
            score: 0.9,
            calibration: None,
            at,
        };
        let policy = SightingPolicy::new(0.5, 1.0, 0.05, 100).expect("policy");
        let claim = decide_sighting(&detection, &pose, &places, &policy).expect("admitted");
        let event = EventId::new(format!("unit-evt-{n}")).expect("event id");
        let observation = ObservationId::new(format!("unit-obs-{n}")).expect("observation id");
        CommandEngine::new(store)
            .execute(RecordSighting {
                row: SightingRow {
                    event_id: &event,
                    observation_id: &observation,
                    txn_time_ms: i64::try_from(T0).expect("ms") + 100,
                    source: "where-unit",
                    source_version: "0",
                },
                claim,
            })
            .expect("recorded");
        store.fold().expect("fold");
    }

    /// Review finding on #1512: a fold from ANOTHER connection lands between
    /// the resolve and the ask, adding `red_cup` and moving `red cup` to the
    /// dock. The committed state makes the name ambiguous, so that is the
    /// answer — never "Located at the dock" assembled from two states.
    #[test]
    fn a_fold_between_the_two_reads_is_never_answered_from_two_states() {
        let path = tmp("interleave");
        let mut reader = WorldStore::open(&path).expect("open");
        see(&mut reader, 1, "red cup", 1.0);
        let mut writer = WorldStore::open(&path).expect("second connection");
        let mut fired = false;
        let now = i64::try_from(T0).expect("ms") + 60_000;
        let outcome = where_is_with(&reader, "red cup", now, || {
            if !fired {
                fired = true;
                see(&mut writer, 2, "red_cup", 1.0);
                see(&mut writer, 3, "red cup", 5.0);
            }
        })
        .expect("answered");
        assert!(fired, "the interleaving ran");
        assert_eq!(
            outcome,
            WhereIsOutcome::Ambiguous {
                candidates: vec!["red cup".into(), "red_cup".into()],
            }
        );
    }

    /// A store that changes between every pair of reads is refused, not
    /// answered from whichever state was read last.
    #[test]
    fn a_store_that_never_holds_still_is_unavailable() {
        let path = tmp("churn");
        let mut reader = WorldStore::open(&path).expect("open");
        see(&mut reader, 1, "red cup", 1.0);
        let mut writer = WorldStore::open(&path).expect("second connection");
        let mut n = 10;
        let now = i64::try_from(T0).expect("ms") + 60_000;
        let outcome = where_is_with(&reader, "red cup", now, || {
            n += 1;
            see(&mut writer, n, "blue box", 5.0);
        })
        .expect("answered");
        assert!(
            matches!(outcome, WhereIsOutcome::Unavailable { .. }),
            "{outcome:?}"
        );
    }
}
