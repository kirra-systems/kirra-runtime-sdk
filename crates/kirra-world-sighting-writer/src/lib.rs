//! **The sighting writer** — `KIRRA-WM-SIGHTING-001` slice 3.
//!
//! Slices 1 and 2 built the judgement (`kirra_world::sighting::decide_sighting`)
//! and the write door (`RecordSighting`). This is the process that feeds them:
//! it reads detection+pose records, one JSON object per line, lets the domain
//! judge each one, and records the admitted ones. A replay source first, so the
//! whole path can be exercised and measured. The live producer on the R2 is
//! `world_sightings` (`ros2_ws/src/kirra_safety`), which records
//! `camera_detect`'s colour-labelled targets into the inbox.
//!
//! # What it decides: nothing
//!
//! * Whether a record is a sighting — `decide_sighting`, unchanged.
//! * What the row says and with what trust — `WorldStore::append_sighting`,
//!   which pins every meaningful field.
//! * The numbers a sighting is judged against — the operator's config file,
//!   validated by `SightingPolicy::new` / `PlaceSet::new`. **There are no
//!   defaults**: a writer that guessed a snap radius would be deciding where
//!   things are.
//!
//! Odometry-only poses are admitted under the RULED drift budget
//! (`SightingPolicy::with_drift_rate`): travel since the last map fix, times
//! the drift rate, may use a quarter of the snap radius — 5 m at the ruled 5 %
//! and a 1 m radius. `policy.odometry_drift_rate` replaces the ruled 5 % with a
//! rate MEASURED on the robot; absent, the ruled rate applies. A travel budget
//! in metres is never configured directly (`max_odometry_travel_m` is
//! refused): it follows from the rate and the snap radius, so widening the
//! radius cannot silently leave an old budget behind.
//!
//! # What it adds
//!
//! * **Idempotent replay.** Each row's `event_id` and `observation_id` are
//!   derived from `source` plus the input line, so replaying a file again
//!   finds its rows already recorded and skips them (`SIGHT_ALREADY_RECORDED`).
//! * **A visible tally.** Every line ends in exactly one outcome: recorded, or
//!   refused with a code. A pipeline that refuses everything says so.
//! * **A fold after each batch**, so what it wrote is in the current-state
//!   projection. That is load-bearing for retention as much as for reads:
//!   compaction protects projection heads, and with no projection there are
//!   no heads, so a label's only sighting would age out with everything else.
//!
//! # Clock
//!
//! Records carry System-clock milliseconds: conversion to the store's clock
//! happens at the producing edge (`AOU-TIMESYNC-001`), which for a replay is
//! whoever wrote the file. The transaction time is the writer's wall clock at
//! write, injected so tests can pin it.

use std::collections::BTreeMap;
use std::io::BufRead;

use kirra_world::observation::{CalibrationRef, ClockDomain, DomainInstant};
use kirra_world::reference::{EventId, FrameId, MapId, ObservationId};
use kirra_world::sighting::{
    decide_sighting, Detection, EgoPose, Localization, PlaceAnchor, PlaceSet, SightingPolicy,
    RULED_ODOMETRY_DRIFT_RATE,
};
use kirra_world_service::command::{CommandEngine, RecordSighting};
use kirra_world_store::sighting_record::SightingRow;
use kirra_world_store::{StoreError, WorldStore};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Where the store lives.
pub const WORLD_DB_ENV: &str = "KIRRA_WORLD_DB";
/// Where the place set and policy live.
pub const SIGHTING_CONFIG_ENV: &str = "KIRRA_SIGHTING_CONFIG";

/// The `source` this writer stamps on its rows.
pub const WRITER_SOURCE: &str = "kirra-world-sighting-writer";
/// Its version, stamped as `source_version`.
pub const WRITER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Longest input line considered, in bytes. Longer lines are refused rather
/// than parsed: a detection record is a few hundred bytes, and an unbounded
/// line is how a replay source becomes a memory problem.
pub const MAX_LINE_BYTES: usize = 4_096;

/// Refusal code: the line was not a well-formed record.
pub const MALFORMED: &str = "SIGHT_MALFORMED";
/// Refusal code: the line's row is already in the log.
pub const ALREADY_RECORDED: &str = "SIGHT_ALREADY_RECORDED";
/// Refusal code: the store refused a sighting captured after its write time.
pub const AFTER_TRANSACTION: &str = "SIGHT_AFTER_TRANSACTION";

/// The place set and policy a writer judges against.
#[derive(Debug, Clone)]
pub struct WriterConfig {
    /// The calibrated named places.
    pub places: PlaceSet,
    /// The thresholds.
    pub policy: SightingPolicy,
}

/// Why the config file was refused. Each names what to fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sighting config: {}", self.0)
    }
}

fn field<'a>(o: &'a Value, key: &str) -> Result<&'a Value, String> {
    o.get(key).ok_or_else(|| format!("`{key}` is required"))
}
fn f64_field(o: &Value, key: &str) -> Result<f64, String> {
    field(o, key)?
        .as_f64()
        .ok_or_else(|| format!("`{key}` must be a number"))
}
fn u64_field(o: &Value, key: &str) -> Result<u64, String> {
    field(o, key)?
        .as_u64()
        .ok_or_else(|| format!("`{key}` must be a non-negative integer"))
}
fn str_field<'a>(o: &'a Value, key: &str) -> Result<&'a str, String> {
    field(o, key)?
        .as_str()
        .ok_or_else(|| format!("`{key}` must be a string"))
}

/// Parse the writer's config.
///
/// ```json
/// {"map": "r2-lab-v1", "frame": "map",
///  "places": [{"key": "workbench", "x_m": 2.0, "y_m": 0.0}],
///  "policy": {"min_score": 0.5, "snap_radius_m": 1.0,
///             "tie_epsilon_m": 0.05, "max_pose_skew_ms": 100,
///             "odometry_drift_rate": 0.05}}
/// ```
///
/// `odometry_drift_rate` is the one optional key: absent, the ruled
/// `RULED_ODOMETRY_DRIFT_RATE` applies.
///
/// # Errors
///
/// [`ConfigError`] on anything missing, mistyped, or refused by the domain's
/// own constructors. An unknown key under `policy` is refused too, so a
/// misspelt threshold is not silently ignored — and so is a travel budget in
/// metres (`max_odometry_travel_m`), which follows from the rate instead,
/// which is unruled (see the crate docs).
pub fn parse_config(text: &str) -> Result<WriterConfig, ConfigError> {
    let v: Value = serde_json::from_str(text).map_err(|e| ConfigError(e.to_string()))?;
    let map = MapId::new(str_field(&v, "map").map_err(ConfigError)?)
        .map_err(|e| ConfigError(format!("`map`: {e:?}")))?;
    let frame = FrameId::new(str_field(&v, "frame").map_err(ConfigError)?)
        .map_err(|e| ConfigError(format!("`frame`: {e:?}")))?;
    let raw_places = field(&v, "places")
        .map_err(ConfigError)?
        .as_array()
        .ok_or_else(|| ConfigError("`places` must be an array".into()))?;
    let mut anchors = Vec::with_capacity(raw_places.len());
    for p in raw_places {
        anchors.push(PlaceAnchor {
            key: str_field(p, "key").map_err(ConfigError)?.to_owned(),
            x_m: f64_field(p, "x_m").map_err(ConfigError)?,
            y_m: f64_field(p, "y_m").map_err(ConfigError)?,
        });
    }
    let places =
        PlaceSet::new(map, frame, anchors).map_err(|e| ConfigError(format!("`places`: {e:?}")))?;

    let p = field(&v, "policy").map_err(ConfigError)?;
    let known = [
        "min_score",
        "snap_radius_m",
        "tie_epsilon_m",
        "max_pose_skew_ms",
        "odometry_drift_rate",
    ];
    if let Some(obj) = p.as_object() {
        if let Some(extra) = obj.keys().find(|k| !known.contains(&k.as_str())) {
            return Err(ConfigError(format!(
                "`policy.{extra}` is not a recognised key (the odometry travel budget follows \
                 from `odometry_drift_rate` and `snap_radius_m`; it is not configured directly)"
            )));
        }
    } else {
        return Err(ConfigError("`policy` must be an object".into()));
    }
    #[allow(clippy::cast_possible_truncation)]
    let min_score = f64_field(p, "min_score").map_err(ConfigError)? as f32;
    let policy = SightingPolicy::new(
        min_score,
        f64_field(p, "snap_radius_m").map_err(ConfigError)?,
        f64_field(p, "tie_epsilon_m").map_err(ConfigError)?,
        u64_field(p, "max_pose_skew_ms").map_err(ConfigError)?,
    )
    .map_err(|e| ConfigError(format!("`policy`: {e:?}")))?;
    let drift_rate = match p.get("odometry_drift_rate") {
        None => RULED_ODOMETRY_DRIFT_RATE,
        Some(_) => f64_field(p, "odometry_drift_rate").map_err(ConfigError)?,
    };
    let policy = policy
        .with_drift_rate(drift_rate)
        .map_err(|e| ConfigError(format!("`policy.odometry_drift_rate`: {e:?}")))?;
    Ok(WriterConfig { places, policy })
}

/// A timestamp the store can hold. The log's columns are `i64`, so a `u64`
/// past `i64::MAX` is refused here, per line, rather than by the store,
/// where it would stop the whole replay.
fn ms_field(o: &Value, key: &str) -> Result<u64, String> {
    let ms = u64_field(o, key)?;
    if i64::try_from(ms).is_err() {
        return Err(format!("`{key}` is past the store's time range"));
    }
    Ok(ms)
}

fn system(ms: u64) -> DomainInstant {
    DomainInstant {
        ms,
        domain: ClockDomain::System,
    }
}

/// Parse one input line into a detection and the pose it was taken from.
///
/// ```json
/// {"label": "red cup", "x_m": 2.0, "y_m": 0.0, "score": 0.9,
///  "calibration": null, "seen_at_ms": 1700000000000,
///  "pose": {"x_m": 0.0, "y_m": 0.0, "heading_rad": 0.0,
///           "at_ms": 1700000000000, "map": "r2-lab-v1", "frame": "map",
///           "localization": "map_localized"}}
/// ```
///
/// `localization` is `map_localized`, `lost`, or `odometry_only` with a
/// `travelled_m` alongside. Values are passed to the domain as given: range
/// and finiteness are `decide_sighting`'s to judge, so they refuse there with
/// their own codes rather than here as "malformed".
///
/// # Errors
///
/// A description of what was missing or mistyped.
pub fn parse_record(line: &str) -> Result<(Detection, EgoPose), String> {
    let v: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let calibration = match v.get("calibration") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            Some(CalibrationRef::new(s.as_str()).map_err(|e| format!("`calibration`: {e:?}"))?)
        }
        Some(_) => return Err("`calibration` must be a string or null".into()),
    };
    #[allow(clippy::cast_possible_truncation)]
    let score = f64_field(&v, "score")? as f32;
    let detection = Detection {
        label: str_field(&v, "label")?.to_owned(),
        x_m: f64_field(&v, "x_m")?,
        y_m: f64_field(&v, "y_m")?,
        score,
        calibration,
        at: system(ms_field(&v, "seen_at_ms")?),
    };
    let p = field(&v, "pose")?;
    let localization = match str_field(p, "localization")? {
        "map_localized" => Localization::MapLocalized,
        "lost" => Localization::Lost,
        "odometry_only" => Localization::OdometryOnly {
            travelled_m: f64_field(p, "travelled_m")?,
        },
        other => return Err(format!("`pose.localization` `{other}` is not recognised")),
    };
    let pose = EgoPose {
        x_m: f64_field(p, "x_m")?,
        y_m: f64_field(p, "y_m")?,
        heading_rad: f64_field(p, "heading_rad")?,
        at: system(ms_field(p, "at_ms")?),
        map: MapId::new(str_field(p, "map")?).map_err(|e| format!("`pose.map`: {e:?}"))?,
        frame: FrameId::new(str_field(p, "frame")?).map_err(|e| format!("`pose.frame`: {e:?}"))?,
        localization,
    };
    Ok((detection, pose))
}

/// The row identity a line is recorded under: `sighting-` plus a digest of the
/// source and the exact line, so the same line from the same source always
/// lands on the same id.
#[must_use]
pub fn row_id(source: &str, line: &str) -> String {
    let mut h = Sha256::new();
    h.update(source.as_bytes());
    h.update([0u8]);
    h.update(line.as_bytes());
    format!("sighting-{}", &hex::encode(h.finalize())[..32])
}

/// What one replay did. Every non-blank line is counted exactly once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplayReport {
    /// Non-blank lines read.
    pub lines: u64,
    /// Sightings recorded.
    pub recorded: u64,
    /// Lines that did not become a sighting, by refusal code.
    pub refused: BTreeMap<&'static str, u64>,
}

impl ReplayReport {
    fn refuse(&mut self, code: &'static str) {
        *self.refused.entry(code).or_insert(0) += 1;
    }

    /// Total refused lines.
    #[must_use]
    pub fn refused_total(&self) -> u64 {
        self.refused.values().sum()
    }
}

impl std::fmt::Display for ReplayReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "lines={} recorded={} refused={}",
            self.lines,
            self.recorded,
            self.refused_total()
        )?;
        for (code, n) in &self.refused {
            write!(f, " {code}={n}")?;
        }
        Ok(())
    }
}

/// **Replay a source into the store.**
///
/// Reads `input` line by line; each non-blank line is parsed, judged by
/// `decide_sighting`, and — if admitted and not already recorded — written
/// through `RecordSighting` with transaction time `now_ms()`. Folds the
/// current-state projection once at the end.
///
/// # Errors
///
/// An I/O error reading the input, or a store error other than the per-line
/// refusals the report counts. Either stops the replay: a store that cannot
/// write is not a line to skip.
pub fn replay<R: BufRead>(
    store: &mut WorldStore,
    config: &WriterConfig,
    source: &str,
    input: R,
    mut now_ms: impl FnMut() -> i64,
) -> Result<ReplayReport, ReplayError> {
    let mut report = ReplayReport::default();
    let mut input = input;
    let mut buf: Vec<u8> = Vec::with_capacity(MAX_LINE_BYTES + 1);
    loop {
        // Bounded read: never hold more than MAX_LINE_BYTES + 1 bytes of a
        // line. An over-long physical line is drained without being kept and
        // counted once.
        buf.clear();
        let n = <&mut R as std::io::Read>::take(&mut input, MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut buf)
            .map_err(ReplayError::Io)?;
        if n == 0 {
            break;
        }
        let terminated = buf.last() == Some(&b'\n');
        if terminated {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
        }
        if !terminated && buf.len() > MAX_LINE_BYTES {
            input.skip_until(b'\n').map_err(ReplayError::Io)?;
            report.lines += 1;
            report.refuse(MALFORMED);
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            report.lines += 1;
            report.refuse(MALFORMED);
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        report.lines += 1;
        let Ok((detection, pose)) = parse_record(trimmed) else {
            report.refuse(MALFORMED);
            continue;
        };
        let claim = match decide_sighting(&detection, &pose, &config.places, &config.policy) {
            Ok(claim) => claim,
            Err(refusal) => {
                report.refuse(refusal.code());
                continue;
            }
        };
        let id = row_id(source, trimmed);
        let event_id = EventId::new(id.clone()).map_err(|e| ReplayError::Id(format!("{e:?}")))?;
        let observation_id =
            ObservationId::new(id).map_err(|e| ReplayError::Id(format!("{e:?}")))?;
        if store
            .event_recorded(&event_id)
            .map_err(ReplayError::Store)?
        {
            report.refuse(ALREADY_RECORDED);
            continue;
        }
        let outcome = CommandEngine::new(store).execute(RecordSighting {
            row: SightingRow {
                event_id: &event_id,
                observation_id: &observation_id,
                txn_time_ms: now_ms(),
                source: WRITER_SOURCE,
                source_version: WRITER_VERSION,
            },
            claim,
        });
        match outcome {
            Ok(_) => report.recorded += 1,
            Err(StoreError::SightingAfterTransaction { .. }) => report.refuse(AFTER_TRANSACTION),
            Err(e) => return Err(ReplayError::Store(e)),
        }
    }
    store.fold().map_err(ReplayError::Store)?;
    Ok(report)
}

/// Why a replay stopped.
#[derive(Debug)]
pub enum ReplayError {
    /// The input could not be read.
    Io(std::io::Error),
    /// The store refused something other than a per-line sighting refusal.
    Store(StoreError),
    /// A derived row id was refused. Unreachable for the digest form, kept so
    /// it would be reported rather than unwrapped.
    Id(String),
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "reading input: {e}"),
            Self::Store(e) => write!(f, "store: {e}"),
            Self::Id(e) => write!(f, "row id: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"{"map": "r2-lab-v1", "frame": "map",
        "places": [{"key": "workbench", "x_m": 2.0, "y_m": 0.0},
                   {"key": "dock", "x_m": -4.0, "y_m": 0.0}],
        "policy": {"min_score": 0.5, "snap_radius_m": 1.0,
                   "tie_epsilon_m": 0.05, "max_pose_skew_ms": 100}}"#;

    #[test]
    fn a_well_formed_config_parses() {
        let c = parse_config(CONFIG).expect("config");
        assert_eq!(c.places.anchors().len(), 2);
        // No drift rate given: the ruled 5 % at a 1 m snap radius -> 5 m.
        let budget = c.policy.max_odometry_travel_m().expect("ruled budget");
        assert!((budget - 5.0).abs() < 1e-9, "{budget}");
    }

    #[test]
    fn a_measured_drift_rate_replaces_the_ruled_one_and_a_bad_one_refuses() {
        let measured = CONFIG.replace(
            r#""max_pose_skew_ms": 100"#,
            r#""max_pose_skew_ms": 100, "odometry_drift_rate": 0.025"#,
        );
        let c = parse_config(&measured).expect("measured rate");
        assert!((c.policy.max_odometry_travel_m().unwrap() - 10.0).abs() < 1e-9);
        for bad in ["0", "-0.05", "1.5", "\"5%\"", "null"] {
            let cfg = CONFIG.replace(
                r#""max_pose_skew_ms": 100"#,
                &format!(r#""max_pose_skew_ms": 100, "odometry_drift_rate": {bad}"#),
            );
            assert!(parse_config(&cfg).is_err(), "drift rate {bad} must refuse");
        }
    }

    #[test]
    fn the_config_has_no_defaults_and_no_drift_budget() {
        let missing = CONFIG.replace(r#""min_score": 0.5, "#, "");
        assert!(
            parse_config(&missing).is_err(),
            "a missing threshold refuses"
        );
        let with_budget = CONFIG.replace(
            r#""max_pose_skew_ms": 100"#,
            r#""max_pose_skew_ms": 100, "max_odometry_travel_m": 5.0"#,
        );
        let err = parse_config(&with_budget).expect_err("a travel budget is never configured");
        assert!(err.0.contains("max_odometry_travel_m"), "{err}");
    }

    #[test]
    fn the_domain_judges_the_config_numbers() {
        let bad = CONFIG.replace(r#""snap_radius_m": 1.0"#, r#""snap_radius_m": -1.0"#);
        assert!(parse_config(&bad).is_err());
        let dup = CONFIG.replace(r#""key": "dock""#, r#""key": "workbench""#);
        assert!(parse_config(&dup).is_err());
    }

    #[test]
    fn a_record_parses_and_an_unknown_localization_does_not() {
        let line = r#"{"label": "red cup", "x_m": 2.0, "y_m": 0.0, "score": 0.9,
            "seen_at_ms": 10, "pose": {"x_m": 0.0, "y_m": 0.0, "heading_rad": 0.0,
            "at_ms": 10, "map": "r2-lab-v1", "frame": "map",
            "localization": "map_localized"}}"#
            .replace('\n', " ");
        let (d, p) = parse_record(&line).expect("record");
        assert_eq!(d.label, "red cup");
        assert_eq!(d.at.domain, ClockDomain::System);
        assert_eq!(p.localization, Localization::MapLocalized);
        let odd = line.replace("map_localized", "gps");
        assert!(parse_record(&odd).is_err());
    }

    #[test]
    fn a_row_id_is_stable_per_source_and_line() {
        assert_eq!(row_id("a", "x"), row_id("a", "x"));
        assert_ne!(row_id("a", "x"), row_id("b", "x"));
        assert_ne!(row_id("a", "x"), row_id("a", "y"));
        assert!(EventId::new(row_id("a", "x")).is_ok());
    }
}
