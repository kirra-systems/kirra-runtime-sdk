//! Persisting a **sighting** as evidence — `KIRRA-WM-SIGHTING-001` slice 2.
//!
//! [`kirra_world::sighting::decide_sighting`] decides whether a detection plus
//! a pose is a `last_seen_at` claim about a named place. This module is how an
//! admitted [`SightingClaim`] lands in `world_events`, and it decides nothing
//! the domain did not already decide.
//!
//! # Fields the caller does not get to supply
//!
//! [`SightingRow`] carries only the row's identity (ids, transaction time,
//! producer). Everything a writer could use to strengthen or reshape the claim
//! is pinned by [`crate::WorldStore::append_sighting`] or taken from the claim:
//!
//! * `writer_class` is [`crate::WriterClass::Sensor`] and `claim_status` is
//!   [`crate::ClaimStatus::Confirmed`] — ruling 1, confirmed *as an
//!   observation*.
//! * the trust axes are not stored — see "Trust axes" below — so a writer
//!   cannot start a sighting corroborated or adjudicated either.
//! * `kind` is [`SIGHTING_KIND`] and `predicate` is `last_seen_at`, so every
//!   sighting lands in the one semantic class the freshness table rules
//!   (ruling 2).
//! * `valid_from_ms` is the claim's own `seen_at`, never the caller's: the
//!   instant the thing was seen is the instant the fact began holding.
//!
//! The same shape as [`crate::candidate_record`]'s door, which pins the two
//! fields a matcher could abuse. A pinned field admits no call to refuse.
//!
//! # Trust axes: derived, not stored
//!
//! Ruling 1 gives a sighting [`SightingClaim::trust`] — origin Observed,
//! Uncorroborated, adjudication Pending. Schema v2 makes `claim_status`
//! DERIVED from a stored adjudication (`confirmed` exactly when adjudication
//! is `Confirmed`), and every read path admits only `confirmed` rows. Storing
//! Pending would therefore file the sighting as a candidate that no read ever
//! returns.
//!
//! So the row is written unlabelled (`trust: None`), as every confirmed
//! observation in the store is today. Nothing is lost: kind `sighting` is
//! reserved — the raw `append` refuses it
//! ([`crate::StoreError::SightingKindReserved`]) — so this door is the only
//! producer, and it only accepts a claim whose trust is
//! `TrustAxes::observed()`. The axes are therefore a pure function of the
//! kind. Tests hold both halves in place.
//! Storing the axes on a readable row needs a ruling on how reads treat
//! Pending observations; it is recorded as open in `WM_SCOPE.md`.
//!
//! # Clock domain
//!
//! `world_events` keeps valid time on the System clock — the clock
//! `validity_at` is evaluated against at read time and the clock the
//! retention sweeper reads. A sighting seen on the Boundary clock is refused
//! ([`crate::StoreError::SightingClockDomain`]) rather than written as though
//! the two clocks agreed; `AOU-TIMESYNC-001` puts the conversion at the
//! producing edge, not here.
//!
//! # Subject
//!
//! Ruling 4: a label is a subject reference, not an entity. The label is the
//! `subject` column and `subject_ref` is left unlabelled (`None`): it is not an
//! [`EntityId`](kirra_world::reference::EntityId), and `Unbound` /
//! `Candidate` are not storable. Two sightings of one label become one entity
//! only through the `same_as` propose-then-adjudicate path.
//!
//! # Valid time never runs ahead of transaction time
//!
//! A sighting whose capture instant is later than its row's `txn_time_ms` is
//! refused ([`crate::StoreError::SightingAfterTransaction`]). Admitted, it
//! would become its label's projection head while still reading as not yet in
//! force, hiding the previous sighting with nothing readable in its place.
//!
//! # Retention: `"raw"`, and its limits
//!
//! A detector sights continuously, so sightings are the highest-volume claim
//! World will hold. `"raw"` is the one class compaction may reclaim. Two limits
//! follow, stated rather than buried:
//!
//! * **A projection head is never compacted.** A label that is never sighted
//!   again keeps its last sighting as its head indefinitely, stale or not, and
//!   a compaction range cannot span it until compaction learns to work around
//!   heads ([`crate::compaction`]).
//! * **Nothing protects a cited sighting.** As with `same_as` candidates
//!   ([`crate::candidate_record`]), an incident or adjudication that cites a
//!   sighting does not keep it; a compacted citation resolves `Dangling`.
//!
//! Whether retention stays bounded under continuous recording is therefore a
//! precondition of the writer process (slice 3), recorded in `WM_SCOPE.md`,
//! not a property this slice claims.

use kirra_world::observation::{CalibrationRef, ClockDomain};
use kirra_world::reference::{EventId, ObservationId};
use kirra_world::sighting::SightingClaim;

use crate::candidate_record::confidence_basis_token;

pub use kirra_world::sighting::SIGHTING_KIND;

/// The stored `predicate` every sighting row carries.
///
/// The STORED spelling, pinned rather than read from
/// `Predicate::LastSeenAt` at each call for the reason
/// [`crate::candidate_record::CANDIDATE_PREDICATE_TOKEN`] gives. A test holds
/// the two in lock-step.
pub const SIGHTING_PREDICATE_TOKEN: &str = "last_seen_at";

/// The `retention_class` every sighting row carries. See the module docs.
pub const SIGHTING_RETENTION_CLASS: &str = "raw";

/// Version of the payload encoding below.
pub const SIGHTING_PAYLOAD_SCHEMA: i64 = 1;

/// Where one sighting sits in the log.
///
/// Identity and producer only. See the module docs for what is deliberately
/// absent.
#[derive(Debug, Clone, Copy)]
pub struct SightingRow<'a> {
    /// This record's identity in the log.
    pub event_id: &'a EventId,
    /// The sighting's own observation identity — what a later `same_as`
    /// candidate or explanation cites.
    pub observation_id: &'a ObservationId,
    /// When the store learned this.
    pub txn_time_ms: i64,
    /// The producing system, e.g. the writer process.
    pub source: &'a str,
    /// Its version.
    pub source_version: &'a str,
}

/// The claim's valid-from instant as the store's System-clock milliseconds.
///
/// `None` when the sighting was not seen on the System clock, or when its
/// instant does not fit the column — both refusals, never a conversion.
#[must_use]
pub fn sighting_valid_from_ms(claim: &SightingClaim) -> Option<i64> {
    let at = claim.seen_at();
    match at.domain {
        ClockDomain::System => i64::try_from(at.ms).ok(),
        ClockDomain::Boundary => None,
    }
}

/// The payload every sighting row carries.
///
/// Holds the evidence with nowhere else to live: the detector's confidence
/// (ruling 3, basis and calibration reference), the map-frame position, and
/// how far that position was from the place it snapped to. The label, place,
/// map and frame are NOT in here — they travel in the `subject`, `object`,
/// `map_id` and `frame_id` columns, and a payload copy could disagree with
/// the columns the store indexes.
#[must_use]
pub fn encode_sighting(claim: &SightingClaim) -> String {
    let confidence = claim.confidence();
    let (x_m, y_m) = claim.position_m();
    serde_json::json!({
        "confidence": {
            "score": confidence.score(),
            "basis": confidence_basis_token(confidence.basis()),
            "calibration": confidence.calibration().map(CalibrationRef::as_str),
        },
        "position_m": { "x": x_m, "y": y_m },
        "distance_to_place_m": claim.distance_to_place_m(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kirra_world::observation::DomainInstant;
    use kirra_world::reference::{FrameId, MapId};
    use kirra_world::relationship::Predicate;
    use kirra_world::sighting::{
        decide_sighting, Detection, EgoPose, Localization, PlaceAnchor, PlaceSet, SightingPolicy,
    };

    fn claim(domain: ClockDomain) -> SightingClaim {
        let at = DomainInstant { ms: 1_000, domain };
        let map = MapId::new("garage").unwrap();
        let frame = FrameId::new("map").unwrap();
        let places = PlaceSet::new(
            map.clone(),
            frame.clone(),
            vec![PlaceAnchor {
                key: "workbench".into(),
                x_m: 2.0,
                y_m: 0.0,
            }],
        )
        .unwrap();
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
            label: "Red Cup".into(),
            x_m: 2.0,
            y_m: 0.0,
            score: 0.9,
            calibration: None,
            at,
        };
        let policy = SightingPolicy::new(0.5, 1.0, 0.05, 100).unwrap();
        decide_sighting(&detection, &pose, &places, &policy).unwrap()
    }

    #[test]
    fn the_stored_predicate_matches_the_domain_predicate() {
        assert_eq!(
            Predicate::LastSeenAt.as_token(),
            SIGHTING_PREDICATE_TOKEN,
            "renaming the domain predicate would orphan every stored sighting"
        );
    }

    /// The module docs' "derived, not stored" argument holds only while the
    /// domain still hands every sighting `TrustAxes::observed()`. If that
    /// changes, unlabelled rows would stop meaning one fixed set of axes.
    #[test]
    fn the_unstored_axes_are_the_observed_axes() {
        assert_eq!(
            claim(ClockDomain::System).trust(),
            kirra_world::trust::TrustAxes::observed()
        );
    }

    #[test]
    fn a_system_clock_sighting_converts_and_a_boundary_one_refuses() {
        assert_eq!(
            sighting_valid_from_ms(&claim(ClockDomain::System)),
            Some(1_000)
        );
        assert_eq!(sighting_valid_from_ms(&claim(ClockDomain::Boundary)), None);
    }

    #[test]
    fn the_payload_carries_the_evidence_and_not_the_columns() {
        let v: serde_json::Value =
            serde_json::from_str(&encode_sighting(&claim(ClockDomain::System))).unwrap();
        assert_eq!(v["confidence"]["basis"], "model_score");
        assert!(v["confidence"]["calibration"].is_null());
        assert_eq!(v["position_m"]["x"], 2.0);
        assert_eq!(v["distance_to_place_m"], 0.0);
        for column in ["label", "place", "map", "frame", "subject", "object"] {
            assert!(
                v.get(column).is_none(),
                "`{column}` lives in a column; a payload copy could disagree"
            );
        }
    }
}
