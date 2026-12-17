//! **Sightings** — the deciding half of the first location writer
//! (`KIRRA-WM-SIGHTING-001`, ruled 2026-12-17).
//!
//! A camera detection plus the robot's pose at that instant becomes EITHER one
//! `last_seen_at` claim about a named place, OR a refusal that says why. This
//! module decides which. It reads nothing, writes nothing and holds no clock:
//! the write (a `RecordSighting` command through the World write door) and the
//! process that feeds it are later slices, so the judgement can be tested
//! exhaustively without a store — the same decide-then-act split as
//! [`mod@crate::retention`] and the `same_as` proposer.
//!
//! # The rulings this module implements
//!
//! `KIRRA-WM-SIGHTING-001`, recorded in `docs/design/WM_SCOPE.md`:
//!
//! 1. **Trust.** A sensor sighting is written `confirmed` *as an observation*
//!    with [`TrustAxes::observed`] — origin Observed, Uncorroborated, Pending.
//!    Only identity stays a candidate. [`SightingClaim::trust`] returns exactly
//!    that, so the writer cannot pick a stronger starting point.
//! 2. **Freshness.** Sightings are their own semantic class,
//!    ([`SIGHTING_KIND`], `last_seen_at`), bounded at 5 minutes by a ruled row
//!    in the World service's freshness table (the write-door slice adds it).
//!    This module records only the instant the thing was seen.
//! 3. **ADR-0040's confidence/validity condition.** The detector's score is
//!    stored as [`ConfidenceBasis::ModelScore`] with its calibration reference
//!    when one exists. A score that is non-finite, outside `[0, 1]` or below
//!    the policy floor refuses. Validity starts at the detection instant and
//!    decays by the freshness row — never by anything synthesized here.
//! 4. **A label is not an entity.** "red cup" is carried as a normalized label
//!    for the writer to record as a subject reference. Two sightings of the same
//!    label become one entity only through the existing `same_as`
//!    propose-then-adjudicate path; nothing here mints or matches identity.
//! 5. **Frame.** Points are placed in the map frame of the calibrated place set,
//!    and a sighting is refused when localization is not trusted. Odometry-only
//!    localization is admitted only under an explicit drift budget; **the budget
//!    is unset by default, so odometry-only refuses** unless a caller applies
//!    one. The ruled budget (`KIRRA-WM-SIGHTING-001`, drift ruling 2026-12-17)
//!    is [`SightingPolicy::with_drift_rate`]: the worst-case dead-reckoning
//!    error since the last map fix, `travelled × drift_rate`, may use at most
//!    a QUARTER of the snap radius ([`ODOMETRY_SNAP_SHARE`]). This bounds the
//!    ASSUMED odometry error; it is not a guarantee about true proximity — a
//!    point really up to `snap_radius + drift` from a place can be estimated
//!    inside the radius and snap there (1.25 m for a 1 m radius at full
//!    budget), and the bound holds only if the drift rate does. At the ruled
//!    [`RULED_ODOMETRY_DRIFT_RATE`] (5 %, a conservative placeholder until the
//!    rate is measured on the robot) and a 1 m snap radius that is the ruled
//!    5 m of travel.
//!
//! # Fail-closed, and every refusal is named
//!
//! There is no "best effort" placement. A non-finite coordinate, a stale or
//! cross-clock pose, a map the places do not belong to, a point near no place,
//! or two places equally near all yield a [`SightingRefusal`], whose
//! [`SightingRefusal::code`] a caller tallies with [`SightingTally`] so a
//! refusing pipeline is visible rather than silent.
//!
//! # What this does not claim
//!
//! A sighting asserts where a labelled thing **appeared to be**, nothing about
//! drivability, and nothing a checker reads (Fence B). It carries map-frame
//! coordinates as evidence; it is never a goal.

use std::collections::BTreeMap;

use crate::observation::{CalibrationRef, Confidence, ConfidenceBasis, DomainInstant};
use crate::reference::{FrameId, MapId};
use crate::relationship::Predicate;
use crate::trust::TrustAxes;

/// The claim kind a sighting is written under — the `kind` half of its
/// freshness class. Stable: it ends up inside hashed evidence bytes.
pub const SIGHTING_KIND: &str = "sighting";

/// Longest admitted label, in bytes after normalization. A label is a short
/// detector class or operator phrase; anything longer is refused rather than
/// truncated, because a truncated label is a different label.
pub const MAX_LABEL_LEN: usize = 64;

// ---------------------------------------------------------------------------
// Places
// ---------------------------------------------------------------------------

/// One calibrated named place, in the place set's map frame (metres).
#[derive(Debug, Clone, PartialEq)]
pub struct PlaceAnchor {
    /// The place's key, e.g. `"workshop"`. What a `last_seen_at` claim points at.
    pub key: String,
    /// Map-frame X.
    pub x_m: f64,
    /// Map-frame Y.
    pub y_m: f64,
}

/// Why a [`PlaceSet`] could not be built. Construction is all-or-nothing: a
/// partially usable place set is never returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceSetError {
    /// No places at all — every sighting would refuse, so say so at load.
    Empty,
    /// A place key was empty or whitespace.
    EmptyKey,
    /// Two places share a key.
    DuplicateKey(String),
    /// A place had a NaN or infinite coordinate.
    NonFiniteAnchor(String),
}

/// The calibrated named places of ONE map, in ONE frame. Validated at
/// construction; immutable afterwards.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaceSet {
    map: MapId,
    frame: FrameId,
    anchors: Vec<PlaceAnchor>,
}

impl PlaceSet {
    /// Build a place set.
    ///
    /// # Errors
    ///
    /// [`PlaceSetError`] on an empty set, an empty or duplicate key, or a
    /// non-finite coordinate.
    pub fn new(
        map: MapId,
        frame: FrameId,
        anchors: Vec<PlaceAnchor>,
    ) -> Result<Self, PlaceSetError> {
        if anchors.is_empty() {
            return Err(PlaceSetError::Empty);
        }
        let mut seen = std::collections::BTreeSet::new();
        for a in &anchors {
            if a.key.trim().is_empty() {
                return Err(PlaceSetError::EmptyKey);
            }
            if !(a.x_m.is_finite() && a.y_m.is_finite()) {
                return Err(PlaceSetError::NonFiniteAnchor(a.key.clone()));
            }
            if !seen.insert(a.key.as_str()) {
                return Err(PlaceSetError::DuplicateKey(a.key.clone()));
            }
        }
        Ok(Self {
            map,
            frame,
            anchors,
        })
    }

    /// The map these places belong to.
    #[must_use]
    pub fn map(&self) -> &MapId {
        &self.map
    }

    /// The frame their coordinates are in.
    #[must_use]
    pub fn frame(&self) -> &FrameId {
        &self.frame
    }

    /// The places, in construction order.
    #[must_use]
    pub fn anchors(&self) -> &[PlaceAnchor] {
        &self.anchors
    }
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// How the robot currently knows where it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Localization {
    /// Localized against the map. The only state admitted by default.
    MapLocalized,
    /// Dead-reckoning only, having travelled this far (metres) since the last
    /// map fix. Admitted only under [`SightingPolicy::max_odometry_travel_m`].
    OdometryOnly {
        /// Distance travelled since the last trusted fix.
        travelled_m: f64,
    },
    /// Localization is lost or untrusted.
    Lost,
}

/// The robot's pose when the detection was taken, in the map frame.
#[derive(Debug, Clone, PartialEq)]
pub struct EgoPose {
    /// Map-frame X (metres).
    pub x_m: f64,
    /// Map-frame Y (metres).
    pub y_m: f64,
    /// Heading in radians, counter-clockwise from map +X.
    pub heading_rad: f64,
    /// When the pose was valid.
    pub at: DomainInstant,
    /// The map the pose is relative to.
    pub map: MapId,
    /// The frame the pose is expressed in.
    pub frame: FrameId,
    /// How trustworthy the pose is.
    pub localization: Localization,
}

/// One labelled camera detection, in the ego frame: +X forward, +Y left,
/// metres — the frame `kirra-taj`'s object-goal channel uses.
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    /// Detector label, e.g. `"red cup"`.
    pub label: String,
    /// Ego-frame X (forward).
    pub x_m: f64,
    /// Ego-frame Y (left).
    pub y_m: f64,
    /// Detector score in `[0, 1]`.
    pub score: f32,
    /// The detector's calibration, if it has one.
    pub calibration: Option<CalibrationRef>,
    /// When the frame was captured.
    pub at: DomainInstant,
}

/// Why a [`SightingPolicy`] could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyError {
    /// `min_score` was not a finite value in `[0, 1]`.
    MinScore,
    /// `snap_radius_m` was not finite and positive.
    SnapRadius,
    /// `tie_epsilon_m` was not finite and non-negative.
    TieEpsilon,
    /// `max_odometry_travel_m` was present but not finite and non-negative.
    OdometryBudget,
    /// The odometry drift rate was not finite and in `(0, 1]`.
    DriftRate,
}

/// The ruled odometry drift rate: dead-reckoning position error as a fraction
/// of distance travelled since the last map fix (`KIRRA-WM-SIGHTING-001`, drift
/// ruling 2026-12-17). Five percent is a conservative figure for wheeled
/// odometry on an uncalibrated platform; a rate measured on the robot (e.g. a
/// UMBmark square run) replaces it. A larger rate is stricter.
pub const RULED_ODOMETRY_DRIFT_RATE: f64 = 0.05;

/// The share of the snap radius dead-reckoning error may consume. A quarter
/// keeps the ASSUMED drift small next to the radius; it bounds how far a
/// placement can be off by drift (at most this share of the radius, if the
/// drift rate holds), not whether the object was truly within the radius —
/// a true distance up to `(1 + share) × snap_radius` can still snap. It is the
/// share that yields the ruled 5 m at 5 % drift and a 1 m snap radius (the
/// ruling was stated as "half"; half gives 10 m, and the stricter reading was
/// taken — see `KIRRA-WM-SIGHTING-001` drift ruling).
pub const ODOMETRY_SNAP_SHARE: f64 = 0.25;

/// How far an odometry-only pose may have travelled since the last map fix
/// before its worst-case drift (`travelled × drift_rate`) exceeds
/// [`ODOMETRY_SNAP_SHARE`] of `snap_radius_m`.
///
/// # Errors
///
/// [`PolicyError::DriftRate`] unless `drift_rate` is finite and in `(0, 1]`;
/// [`PolicyError::SnapRadius`] unless `snap_radius_m` is finite and positive.
pub fn odometry_travel_budget_m(snap_radius_m: f64, drift_rate: f64) -> Result<f64, PolicyError> {
    if !(drift_rate.is_finite() && drift_rate > 0.0 && drift_rate <= 1.0) {
        return Err(PolicyError::DriftRate);
    }
    if !(snap_radius_m.is_finite() && snap_radius_m > 0.0) {
        return Err(PolicyError::SnapRadius);
    }
    Ok(ODOMETRY_SNAP_SHARE * snap_radius_m / drift_rate)
}

/// The numbers a sighting is judged against. Validated at construction, so a
/// judgement never meets a NaN threshold.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SightingPolicy {
    min_score: f32,
    snap_radius_m: f64,
    tie_epsilon_m: f64,
    max_pose_skew_ms: u64,
    max_odometry_travel_m: Option<f64>,
}

impl SightingPolicy {
    /// Build a policy. Odometry-only localization stays refused; admit it with
    /// [`Self::with_odometry_budget`] once a budget is ruled.
    ///
    /// * `min_score` — detections scoring below this refuse.
    /// * `snap_radius_m` — a sighting further than this from every place refuses.
    /// * `tie_epsilon_m` — two places whose distances differ by no more than this
    ///   are equally near, and the sighting refuses as ambiguous.
    /// * `max_pose_skew_ms` — the pose and the detection must be this close in time.
    ///
    /// # Errors
    ///
    /// [`PolicyError`] naming the first invalid number.
    pub fn new(
        min_score: f32,
        snap_radius_m: f64,
        tie_epsilon_m: f64,
        max_pose_skew_ms: u64,
    ) -> Result<Self, PolicyError> {
        if !(min_score.is_finite() && (0.0..=1.0).contains(&min_score)) {
            return Err(PolicyError::MinScore);
        }
        if !(snap_radius_m.is_finite() && snap_radius_m > 0.0) {
            return Err(PolicyError::SnapRadius);
        }
        if !(tie_epsilon_m.is_finite() && tie_epsilon_m >= 0.0) {
            return Err(PolicyError::TieEpsilon);
        }
        Ok(Self {
            min_score,
            snap_radius_m,
            tie_epsilon_m,
            max_pose_skew_ms,
            max_odometry_travel_m: None,
        })
    }

    /// Admit odometry-only poses that have travelled at most `budget_m` since
    /// the last map fix.
    ///
    /// # Errors
    ///
    /// [`PolicyError::OdometryBudget`] if `budget_m` is not finite and non-negative.
    pub fn with_odometry_budget(mut self, budget_m: f64) -> Result<Self, PolicyError> {
        if !(budget_m.is_finite() && budget_m >= 0.0) {
            return Err(PolicyError::OdometryBudget);
        }
        self.max_odometry_travel_m = Some(budget_m);
        Ok(self)
    }

    /// Admit odometry-only poses under the RULED budget for this policy's own
    /// snap radius and `drift_rate` ([`odometry_travel_budget_m`]). Pass
    /// [`RULED_ODOMETRY_DRIFT_RATE`] unless the rate was measured on the robot.
    ///
    /// # Errors
    ///
    /// [`PolicyError::DriftRate`] unless `drift_rate` is finite and in `(0, 1]`.
    pub fn with_drift_rate(self, drift_rate: f64) -> Result<Self, PolicyError> {
        let budget = odometry_travel_budget_m(self.snap_radius_m, drift_rate)?;
        self.with_odometry_budget(budget)
    }

    /// The odometry drift budget, if one is set. `None` means odometry-only refuses.
    #[must_use]
    pub fn max_odometry_travel_m(&self) -> Option<f64> {
        self.max_odometry_travel_m
    }
}

// ---------------------------------------------------------------------------
// Outcome
// ---------------------------------------------------------------------------

/// Why a detection produced no claim. Every arm writes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SightingRefusal {
    /// The label was empty after normalization.
    EmptyLabel,
    /// The label was longer than [`MAX_LABEL_LEN`] after normalization.
    LabelTooLong,
    /// A detection or pose number was NaN or infinite.
    NonFinite,
    /// The score was outside `[0, 1]`.
    ScoreOutOfRange,
    /// The score was below the policy floor.
    LowConfidence,
    /// The pose and the detection came from different clocks.
    ClockDomainsDiffer,
    /// The pose and the detection were further apart in time than allowed.
    PoseSkew,
    /// The pose is on a different map from the places.
    MapMismatch,
    /// The pose is in a different frame from the places.
    FrameMismatch,
    /// Localization is lost or untrusted.
    LocalizationLost,
    /// Odometry-only, and no drift budget is ruled.
    OdometryNotAdmitted,
    /// Odometry-only, and the drift budget is exceeded.
    OdometryDriftExceeded,
    /// No place lies within the snap radius.
    NoPlaceNearby,
    /// Two or more places are equally near; refusing rather than picking one.
    AmbiguousPlace,
}

impl SightingRefusal {
    /// A stable machine code, for tallies and logs.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::EmptyLabel => "SIGHT_EMPTY_LABEL",
            Self::LabelTooLong => "SIGHT_LABEL_TOO_LONG",
            Self::NonFinite => "SIGHT_NON_FINITE",
            Self::ScoreOutOfRange => "SIGHT_SCORE_OUT_OF_RANGE",
            Self::LowConfidence => "SIGHT_LOW_CONFIDENCE",
            Self::ClockDomainsDiffer => "SIGHT_CLOCK_DOMAINS_DIFFER",
            Self::PoseSkew => "SIGHT_POSE_SKEW",
            Self::MapMismatch => "SIGHT_MAP_MISMATCH",
            Self::FrameMismatch => "SIGHT_FRAME_MISMATCH",
            Self::LocalizationLost => "SIGHT_LOCALIZATION_LOST",
            Self::OdometryNotAdmitted => "SIGHT_ODOMETRY_NOT_ADMITTED",
            Self::OdometryDriftExceeded => "SIGHT_ODOMETRY_DRIFT_EXCEEDED",
            Self::NoPlaceNearby => "SIGHT_NO_PLACE_NEARBY",
            Self::AmbiguousPlace => "SIGHT_AMBIGUOUS_PLACE",
        }
    }
}

/// One admitted sighting: `label last_seen_at place`, with the evidence a
/// writer needs to record it.
#[derive(Debug, Clone, PartialEq)]
pub struct SightingClaim {
    label: String,
    place: String,
    map: MapId,
    frame: FrameId,
    seen_at: DomainInstant,
    confidence: Confidence,
    x_m: f64,
    y_m: f64,
    distance_to_place_m: f64,
}

impl SightingClaim {
    /// The normalized label — a subject reference, not an entity (ruling 4).
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Always [`Predicate::LastSeenAt`].
    #[must_use]
    pub fn predicate(&self) -> Predicate {
        Predicate::LastSeenAt
    }

    /// The key of the place it was seen at.
    #[must_use]
    pub fn place(&self) -> &str {
        &self.place
    }

    /// The map the claim is relative to.
    #[must_use]
    pub fn map(&self) -> &MapId {
        &self.map
    }

    /// The frame its coordinates are in.
    #[must_use]
    pub fn frame(&self) -> &FrameId {
        &self.frame
    }

    /// When it was seen — the start of the claim's valid time.
    #[must_use]
    pub fn seen_at(&self) -> DomainInstant {
        self.seen_at
    }

    /// The detector's confidence, basis [`ConfidenceBasis::ModelScore`] (ruling 3).
    #[must_use]
    pub fn confidence(&self) -> &Confidence {
        &self.confidence
    }

    /// Map-frame position of the detection.
    #[must_use]
    pub fn position_m(&self) -> (f64, f64) {
        (self.x_m, self.y_m)
    }

    /// How far the detection was from the place it snapped to.
    #[must_use]
    pub fn distance_to_place_m(&self) -> f64 {
        self.distance_to_place_m
    }

    /// The trust a sighting is written with (ruling 1). Not a parameter: the
    /// writer cannot choose a stronger starting point.
    #[must_use]
    pub fn trust(&self) -> TrustAxes {
        TrustAxes::observed()
    }
}

/// Normalize a detector label: trim, lowercase, collapse inner whitespace.
///
/// # Errors
///
/// [`SightingRefusal::EmptyLabel`] or [`SightingRefusal::LabelTooLong`].
pub fn normalize_label(raw: &str) -> Result<String, SightingRefusal> {
    let label = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if label.is_empty() {
        return Err(SightingRefusal::EmptyLabel);
    }
    if label.len() > MAX_LABEL_LEN {
        return Err(SightingRefusal::LabelTooLong);
    }
    Ok(label)
}

/// **Decide one sighting.** Pure: the same inputs always give the same answer.
///
/// Checks run in a fixed order — label, numbers, score, time, map and frame,
/// localization, placement — so one input always produces one refusal code.
///
/// # Errors
///
/// A [`SightingRefusal`] naming why nothing should be written.
pub fn decide_sighting(
    detection: &Detection,
    pose: &EgoPose,
    places: &PlaceSet,
    policy: &SightingPolicy,
) -> Result<SightingClaim, SightingRefusal> {
    let label = normalize_label(&detection.label)?;

    let finite = [
        detection.x_m,
        detection.y_m,
        pose.x_m,
        pose.y_m,
        pose.heading_rad,
    ]
    .iter()
    .all(|v| v.is_finite())
        && detection.score.is_finite();
    if !finite {
        return Err(SightingRefusal::NonFinite);
    }
    if !(0.0..=1.0).contains(&detection.score) {
        return Err(SightingRefusal::ScoreOutOfRange);
    }
    if detection.score < policy.min_score {
        return Err(SightingRefusal::LowConfidence);
    }

    if detection.at.domain != pose.at.domain {
        return Err(SightingRefusal::ClockDomainsDiffer);
    }
    if detection.at.ms.abs_diff(pose.at.ms) > policy.max_pose_skew_ms {
        return Err(SightingRefusal::PoseSkew);
    }

    if &pose.map != places.map() {
        return Err(SightingRefusal::MapMismatch);
    }
    if &pose.frame != places.frame() {
        return Err(SightingRefusal::FrameMismatch);
    }

    match pose.localization {
        Localization::MapLocalized => {}
        Localization::Lost => return Err(SightingRefusal::LocalizationLost),
        Localization::OdometryOnly { travelled_m } => match policy.max_odometry_travel_m {
            None => return Err(SightingRefusal::OdometryNotAdmitted),
            Some(budget) => {
                // Only a finite, non-negative distance within the budget is
                // admitted: drift that is unmeasurable (NaN, infinite) or
                // impossible (negative) is not drift within budget.
                if !(travelled_m.is_finite() && (0.0..=budget).contains(&travelled_m)) {
                    return Err(SightingRefusal::OdometryDriftExceeded);
                }
            }
        },
    }

    let (sin, cos) = pose.heading_rad.sin_cos();
    let x_m = pose.x_m + cos * detection.x_m - sin * detection.y_m;
    let y_m = pose.y_m + sin * detection.x_m + cos * detection.y_m;
    if !(x_m.is_finite() && y_m.is_finite()) {
        return Err(SightingRefusal::NonFinite);
    }

    let (place, distance) = snap(places, x_m, y_m, policy)?;

    let confidence = Confidence::new(
        Some(detection.score),
        ConfidenceBasis::ModelScore,
        detection.calibration.clone(),
    )
    .map_err(|_| SightingRefusal::ScoreOutOfRange)?;

    Ok(SightingClaim {
        label,
        place: place.key.clone(),
        map: places.map().clone(),
        frame: places.frame().clone(),
        seen_at: detection.at,
        confidence,
        x_m,
        y_m,
        distance_to_place_m: distance,
    })
}

/// The nearest place within the snap radius, refusing a tie.
fn snap<'p>(
    places: &'p PlaceSet,
    x_m: f64,
    y_m: f64,
    policy: &SightingPolicy,
) -> Result<(&'p PlaceAnchor, f64), SightingRefusal> {
    let mut best: Option<(&PlaceAnchor, f64)> = None;
    let mut second: Option<f64> = None;
    for a in places.anchors() {
        let d = (a.x_m - x_m).hypot(a.y_m - y_m);
        if d > policy.snap_radius_m {
            continue;
        }
        match best {
            Some((_, b)) if d >= b => {
                if second.is_none_or(|s| d < s) {
                    second = Some(d);
                }
            }
            _ => {
                second = best.map(|(_, b)| b);
                best = Some((a, d));
            }
        }
    }
    let (place, d) = best.ok_or(SightingRefusal::NoPlaceNearby)?;
    if let Some(s) = second {
        if s - d <= policy.tie_epsilon_m {
            return Err(SightingRefusal::AmbiguousPlace);
        }
    }
    Ok((place, d))
}

/// Counts of admitted sightings and refusals by code, so a pipeline that is
/// refusing everything is visible rather than silent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SightingTally {
    admitted: u64,
    refused: BTreeMap<&'static str, u64>,
}

impl SightingTally {
    /// Count one outcome.
    pub fn record(&mut self, outcome: &Result<SightingClaim, SightingRefusal>) {
        match outcome {
            Ok(_) => self.admitted += 1,
            Err(r) => *self.refused.entry(r.code()).or_insert(0) += 1,
        }
    }

    /// Sightings admitted.
    #[must_use]
    pub fn admitted(&self) -> u64 {
        self.admitted
    }

    /// Refusals for one code.
    #[must_use]
    pub fn refused(&self, code: &str) -> u64 {
        self.refused.get(code).copied().unwrap_or(0)
    }

    /// All refusals, by code.
    #[must_use]
    pub fn refusals(&self) -> &BTreeMap<&'static str, u64> {
        &self.refused
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::ClockDomain;
    use crate::trust::{Adjudication, Corroboration, Origin};
    use core::f64::consts::FRAC_PI_2;

    fn at(ms: u64) -> DomainInstant {
        DomainInstant {
            ms,
            domain: ClockDomain::System,
        }
    }

    fn map() -> MapId {
        MapId::new("r2-lab-v1").unwrap()
    }

    fn frame() -> FrameId {
        FrameId::new("map").unwrap()
    }

    fn place(key: &str, x: f64, y: f64) -> PlaceAnchor {
        PlaceAnchor {
            key: key.to_string(),
            x_m: x,
            y_m: y,
        }
    }

    fn places() -> PlaceSet {
        PlaceSet::new(
            map(),
            frame(),
            vec![place("workshop", 10.0, 0.0), place("kitchen", 0.0, 10.0)],
        )
        .unwrap()
    }

    fn policy() -> SightingPolicy {
        SightingPolicy::new(0.5, 2.0, 0.1, 100).unwrap()
    }

    fn pose() -> EgoPose {
        EgoPose {
            x_m: 8.0,
            y_m: 0.0,
            heading_rad: 0.0,
            at: at(1_000),
            map: map(),
            frame: frame(),
            localization: Localization::MapLocalized,
        }
    }

    fn det(label: &str, x: f64, y: f64, score: f32) -> Detection {
        Detection {
            label: label.to_string(),
            x_m: x,
            y_m: y,
            score,
            calibration: None,
            at: at(1_000),
        }
    }

    fn refusal(d: &Detection, p: &EgoPose) -> SightingRefusal {
        decide_sighting(d, p, &places(), &policy()).unwrap_err()
    }

    #[test]
    fn a_detection_near_a_place_is_last_seen_there() {
        let c = decide_sighting(
            &det("  Red   Cup ", 2.0, 0.5, 0.9),
            &pose(),
            &places(),
            &policy(),
        )
        .unwrap();
        assert_eq!(c.label(), "red cup");
        assert_eq!(c.place(), "workshop");
        assert_eq!(c.predicate(), Predicate::LastSeenAt);
        assert_eq!(c.position_m(), (10.0, 0.5));
        assert!((c.distance_to_place_m() - 0.5).abs() < 1e-9);
        assert_eq!(c.seen_at(), at(1_000));
        assert_eq!(c.map(), &map());
        assert_eq!(c.frame(), &frame());
    }

    #[test]
    fn heading_rotates_the_ego_point_into_the_map_frame() {
        // Facing +Y from the origin, 10 m ahead is the kitchen.
        let p = EgoPose {
            x_m: 0.0,
            heading_rad: FRAC_PI_2,
            ..pose()
        };
        let c = decide_sighting(&det("cup", 10.0, 0.0, 0.9), &p, &places(), &policy()).unwrap();
        assert_eq!(c.place(), "kitchen");
        let (x, y) = c.position_m();
        assert!(x.abs() < 1e-9 && (y - 10.0).abs() < 1e-9);
    }

    #[test]
    fn the_claim_carries_the_ruled_trust_and_confidence_basis() {
        let mut d = det("cup", 2.0, 0.0, 0.8);
        d.calibration = Some(CalibrationRef::new("yolo-r2-2026-12").unwrap());
        let c = decide_sighting(&d, &pose(), &places(), &policy()).unwrap();
        let t = c.trust();
        assert_eq!(t.origin(), Origin::Observed);
        assert_eq!(t.corroboration(), Corroboration::Uncorroborated);
        assert_eq!(t.adjudication(), Adjudication::Pending);
        assert_eq!(c.confidence().basis(), ConfidenceBasis::ModelScore);
        assert_eq!(c.confidence().score(), Some(0.8));
        assert_eq!(
            c.confidence().calibration().unwrap().as_str(),
            "yolo-r2-2026-12"
        );
        assert!(!c.confidence().is_synthesized());
    }

    #[test]
    fn labels_are_bounded_and_never_empty() {
        assert_eq!(
            refusal(&det("   ", 2.0, 0.0, 0.9), &pose()),
            SightingRefusal::EmptyLabel
        );
        let long = "x".repeat(MAX_LABEL_LEN + 1);
        assert_eq!(
            refusal(&det(&long, 2.0, 0.0, 0.9), &pose()),
            SightingRefusal::LabelTooLong
        );
        let exact = "x".repeat(MAX_LABEL_LEN);
        assert!(
            decide_sighting(&det(&exact, 2.0, 0.0, 0.9), &pose(), &places(), &policy()).is_ok()
        );
    }

    #[test]
    fn non_finite_inputs_refuse() {
        for (x, y) in [(f64::NAN, 0.0), (0.0, f64::INFINITY)] {
            assert_eq!(
                refusal(&det("cup", x, y, 0.9), &pose()),
                SightingRefusal::NonFinite
            );
        }
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, f32::NAN), &pose()),
            SightingRefusal::NonFinite
        );
        let p = EgoPose {
            heading_rad: f64::NAN,
            ..pose()
        };
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, 0.9), &p),
            SightingRefusal::NonFinite
        );
        // Finite inputs whose transform overflows still refuse.
        let p = EgoPose {
            x_m: f64::MAX,
            ..pose()
        };
        assert_eq!(
            refusal(&det("cup", f64::MAX, 0.0, 0.9), &p),
            SightingRefusal::NonFinite
        );
    }

    #[test]
    fn scores_outside_the_unit_interval_or_below_the_floor_refuse() {
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, 1.5), &pose()),
            SightingRefusal::ScoreOutOfRange
        );
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, -0.1), &pose()),
            SightingRefusal::ScoreOutOfRange
        );
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, 0.49), &pose()),
            SightingRefusal::LowConfidence
        );
        assert!(decide_sighting(&det("cup", 2.0, 0.0, 0.5), &pose(), &places(), &policy()).is_ok());
    }

    #[test]
    fn clocks_do_not_mix_and_skew_is_bounded() {
        let mut d = det("cup", 2.0, 0.0, 0.9);
        d.at = DomainInstant {
            ms: 1_000,
            domain: ClockDomain::Boundary,
        };
        assert_eq!(refusal(&d, &pose()), SightingRefusal::ClockDomainsDiffer);
        let mut d = det("cup", 2.0, 0.0, 0.9);
        d.at = at(1_101);
        assert_eq!(refusal(&d, &pose()), SightingRefusal::PoseSkew);
        d.at = at(1_100);
        assert!(decide_sighting(&d, &pose(), &places(), &policy()).is_ok());
        d.at = at(900); // skew is symmetric
        assert!(decide_sighting(&d, &pose(), &places(), &policy()).is_ok());
    }

    #[test]
    fn a_pose_on_another_map_or_frame_refuses() {
        let p = EgoPose {
            map: MapId::new("other-map").unwrap(),
            ..pose()
        };
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, 0.9), &p),
            SightingRefusal::MapMismatch
        );
        let p = EgoPose {
            frame: FrameId::new("odom").unwrap(),
            ..pose()
        };
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, 0.9), &p),
            SightingRefusal::FrameMismatch
        );
    }

    #[test]
    fn lost_localization_refuses() {
        let p = EgoPose {
            localization: Localization::Lost,
            ..pose()
        };
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, 0.9), &p),
            SightingRefusal::LocalizationLost
        );
    }

    #[test]
    fn odometry_only_refuses_until_a_budget_is_ruled() {
        let p = EgoPose {
            localization: Localization::OdometryOnly { travelled_m: 0.0 },
            ..pose()
        };
        assert_eq!(policy().max_odometry_travel_m(), None);
        assert_eq!(
            refusal(&det("cup", 2.0, 0.0, 0.9), &p),
            SightingRefusal::OdometryNotAdmitted
        );
    }

    #[test]
    fn the_ruled_budget_is_a_share_of_the_snap_radius_over_the_drift_rate() {
        // The ruling's worked number: 5 % drift, 1 m snap radius -> 5 m.
        let one_metre = SightingPolicy::new(0.5, 1.0, 0.1, 100).unwrap();
        let ruled = one_metre
            .with_drift_rate(RULED_ODOMETRY_DRIFT_RATE)
            .unwrap();
        assert!((ruled.max_odometry_travel_m().unwrap() - 5.0).abs() < 1e-9);
        // The budget follows the policy's own snap radius (2 m here -> 10 m).
        let wide = policy().with_drift_rate(RULED_ODOMETRY_DRIFT_RATE).unwrap();
        assert!((wide.max_odometry_travel_m().unwrap() - 10.0).abs() < 1e-9);
        // At the budget the worst-case drift is exactly the snap share.
        let b = odometry_travel_budget_m(2.0, 0.04).unwrap();
        assert!((b * 0.04 - ODOMETRY_SNAP_SHARE * 2.0).abs() < 1e-12);
        // A larger (worse) rate is stricter.
        assert!(
            odometry_travel_budget_m(1.0, 0.10).unwrap()
                < odometry_travel_budget_m(1.0, 0.05).unwrap()
        );
        // Admitted at the budget, refused just past it.
        let d = det("cup", 2.0, 0.0, 0.9);
        let at_travel = |travelled_m| EgoPose {
            localization: Localization::OdometryOnly { travelled_m },
            ..pose()
        };
        assert!(decide_sighting(&d, &at_travel(5.0), &places(), &ruled).is_ok());
        assert_eq!(
            decide_sighting(&d, &at_travel(5.01), &places(), &ruled).unwrap_err(),
            SightingRefusal::OdometryDriftExceeded
        );
    }

    #[test]
    fn a_drift_rate_outside_zero_to_one_is_refused() {
        for rate in [0.0, -0.05, 1.01, f64::NAN, f64::INFINITY] {
            assert_eq!(
                policy().with_drift_rate(rate),
                Err(PolicyError::DriftRate),
                "{rate}"
            );
            assert_eq!(
                odometry_travel_budget_m(1.0, rate),
                Err(PolicyError::DriftRate)
            );
        }
        assert!(policy().with_drift_rate(1.0).is_ok());
    }

    #[test]
    fn odometry_only_is_admitted_within_an_explicit_budget() {
        let pol = policy().with_odometry_budget(5.0).unwrap();
        let d = det("cup", 2.0, 0.0, 0.9);
        let within = EgoPose {
            localization: Localization::OdometryOnly { travelled_m: 5.0 },
            ..pose()
        };
        assert!(decide_sighting(&d, &within, &places(), &pol).is_ok());
        for travelled_m in [5.01, f64::NAN, f64::INFINITY, -0.1, f64::NEG_INFINITY] {
            let p = EgoPose {
                localization: Localization::OdometryOnly { travelled_m },
                ..pose()
            };
            assert_eq!(
                decide_sighting(&d, &p, &places(), &pol).unwrap_err(),
                SightingRefusal::OdometryDriftExceeded
            );
        }
    }

    #[test]
    fn a_point_near_no_place_refuses() {
        // Map point (10, 3): 3 m from the workshop, outside the 2 m radius.
        assert_eq!(
            refusal(&det("cup", 2.0, 3.0, 0.9), &pose()),
            SightingRefusal::NoPlaceNearby
        );
    }

    #[test]
    fn equally_near_places_refuse_rather_than_pick() {
        let set = PlaceSet::new(
            map(),
            frame(),
            vec![place("bench-a", 10.0, 1.0), place("bench-b", 10.0, -1.0)],
        )
        .unwrap();
        let d = det("cup", 2.0, 0.0, 0.9);
        assert_eq!(
            decide_sighting(&d, &pose(), &set, &policy()).unwrap_err(),
            SightingRefusal::AmbiguousPlace
        );
        // Clearly nearer to one: admitted, whatever the anchor order.
        let d = det("cup", 2.0, 0.6, 0.9);
        assert_eq!(
            decide_sighting(&d, &pose(), &set, &policy())
                .unwrap()
                .place(),
            "bench-a"
        );
        let reversed = PlaceSet::new(
            map(),
            frame(),
            vec![place("bench-b", 10.0, -1.0), place("bench-a", 10.0, 1.0)],
        )
        .unwrap();
        assert_eq!(
            decide_sighting(&d, &pose(), &reversed, &policy())
                .unwrap()
                .place(),
            "bench-a"
        );
    }

    #[test]
    fn a_tie_is_detected_whichever_order_the_places_arrive_in() {
        // Nearest first, then the tied one: the runner-up must still be tracked.
        let set = PlaceSet::new(
            map(),
            frame(),
            vec![
                place("near", 10.0, 0.0),
                place("far", 11.9, 0.0),
                place("tied", 10.05, 0.0),
            ],
        )
        .unwrap();
        let d = det("cup", 2.0, 0.0, 0.9);
        assert_eq!(
            decide_sighting(&d, &pose(), &set, &policy()).unwrap_err(),
            SightingRefusal::AmbiguousPlace
        );
    }

    #[test]
    fn place_sets_are_validated_whole() {
        assert_eq!(
            PlaceSet::new(map(), frame(), vec![]),
            Err(PlaceSetError::Empty)
        );
        assert_eq!(
            PlaceSet::new(map(), frame(), vec![place(" ", 0.0, 0.0)]),
            Err(PlaceSetError::EmptyKey)
        );
        assert_eq!(
            PlaceSet::new(
                map(),
                frame(),
                vec![place("a", 0.0, 0.0), place("a", 1.0, 1.0)]
            ),
            Err(PlaceSetError::DuplicateKey("a".into()))
        );
        assert_eq!(
            PlaceSet::new(map(), frame(), vec![place("a", f64::NAN, 0.0)]),
            Err(PlaceSetError::NonFiniteAnchor("a".into()))
        );
    }

    #[test]
    fn policies_refuse_unusable_numbers() {
        assert_eq!(
            SightingPolicy::new(f32::NAN, 2.0, 0.1, 100),
            Err(PolicyError::MinScore)
        );
        assert_eq!(
            SightingPolicy::new(1.1, 2.0, 0.1, 100),
            Err(PolicyError::MinScore)
        );
        assert_eq!(
            SightingPolicy::new(0.5, 0.0, 0.1, 100),
            Err(PolicyError::SnapRadius)
        );
        assert_eq!(
            SightingPolicy::new(0.5, f64::INFINITY, 0.1, 100),
            Err(PolicyError::SnapRadius)
        );
        assert_eq!(
            SightingPolicy::new(0.5, 2.0, -0.1, 100),
            Err(PolicyError::TieEpsilon)
        );
        assert_eq!(
            policy().with_odometry_budget(f64::NAN),
            Err(PolicyError::OdometryBudget)
        );
        assert_eq!(
            policy().with_odometry_budget(-1.0),
            Err(PolicyError::OdometryBudget)
        );
    }

    #[test]
    fn refusal_codes_are_unique() {
        let all = [
            SightingRefusal::EmptyLabel,
            SightingRefusal::LabelTooLong,
            SightingRefusal::NonFinite,
            SightingRefusal::ScoreOutOfRange,
            SightingRefusal::LowConfidence,
            SightingRefusal::ClockDomainsDiffer,
            SightingRefusal::PoseSkew,
            SightingRefusal::MapMismatch,
            SightingRefusal::FrameMismatch,
            SightingRefusal::LocalizationLost,
            SightingRefusal::OdometryNotAdmitted,
            SightingRefusal::OdometryDriftExceeded,
            SightingRefusal::NoPlaceNearby,
            SightingRefusal::AmbiguousPlace,
        ];
        let codes: std::collections::BTreeSet<_> = all.iter().map(|r| r.code()).collect();
        assert_eq!(codes.len(), all.len());
    }

    #[test]
    fn the_tally_counts_admissions_and_refusals_by_code() {
        let mut t = SightingTally::default();
        let p = pose();
        for d in [
            det("cup", 2.0, 0.0, 0.9),
            det("cup", 2.0, 0.0, 0.1),
            det("cup", 2.0, 0.0, 0.2),
            det("", 2.0, 0.0, 0.9),
        ] {
            t.record(&decide_sighting(&d, &p, &places(), &policy()));
        }
        assert_eq!(t.admitted(), 1);
        assert_eq!(t.refused("SIGHT_LOW_CONFIDENCE"), 2);
        assert_eq!(t.refused("SIGHT_EMPTY_LABEL"), 1);
        assert_eq!(t.refusals().values().sum::<u64>(), 3);
    }

    #[test]
    fn the_kind_token_is_stable() {
        assert_eq!(SIGHTING_KIND, "sighting");
    }
}
