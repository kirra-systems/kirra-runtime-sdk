//! **Slice 3 — the writer, end to end.** A JSONL source goes in; every line
//! comes out as exactly one outcome; admitted sightings are answerable from the
//! ordinary read door; and a second replay of the same source writes nothing.

use std::io::Cursor;

use kirra_world_service::freshness::FreshnessSource;
use kirra_world_service::query::{Ask, QueryEngine};
use kirra_world_service::read_view::WorldLookup;
use kirra_world_sighting_writer::{
    parse_config, replay, ReplayReport, AFTER_TRANSACTION, ALREADY_RECORDED, MALFORMED,
};
use kirra_world_store::WorldStore;

const T0: u64 = 1_700_000_000_000;

const CONFIG: &str = r#"{"map": "r2-lab-v1", "frame": "map",
    "places": [{"key": "workbench", "x_m": 2.0, "y_m": 0.0},
               {"key": "dock", "x_m": -4.0, "y_m": 0.0}],
    "policy": {"min_score": 0.5, "snap_radius_m": 1.0,
               "tie_epsilon_m": 0.05, "max_pose_skew_ms": 100}}"#;

fn tmp(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "kirra-sighting-writer-{name}-{}.sqlite",
        std::process::id()
    ));
    cleanup(&p);
    p
}

fn cleanup(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut q = path.as_os_str().to_os_string();
        q.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(q));
    }
}

/// One record: `label` seen `dx` metres ahead of an ego at the origin facing +x.
fn record(label: &str, dx: f64, score: f64, seen_ms: u64, localization: &str) -> String {
    format!(
        r#"{{"label": "{label}", "x_m": {dx}, "y_m": 0.0, "score": {score}, "seen_at_ms": {seen_ms}, "pose": {{"x_m": 0.0, "y_m": 0.0, "heading_rad": 0.0, "at_ms": {seen_ms}, "map": "r2-lab-v1", "frame": "map", "localization": "{localization}"}}}}"#
    )
}

fn source() -> String {
    [
        record("red cup", 2.0, 0.9, T0, "map_localized"),
        record("blue box", -4.1, 0.8, T0 + 1_000, "map_localized"),
        String::new(),
        record("faint thing", 2.0, 0.1, T0 + 2_000, "map_localized"),
        record("lost thing", 2.0, 0.9, T0 + 3_000, "lost"),
        "{ not json".to_owned(),
        record("future cup", 2.0, 0.9, T0 + 3_600_000, "map_localized"),
    ]
    .join("\n")
}

fn where_is(store: &WorldStore, subject: &str, now_ms: i64) -> Option<String> {
    let view = QueryEngine::new(store, FreshnessSource::Ruled);
    let composed = view
        .execute(Ask {
            subject: subject.to_owned(),
            now_ms,
        })
        .ok()?;
    let WorldLookup::Answered(answers) = composed.lookup() else {
        return None;
    };
    answers
        .iter()
        .find(|a| a.predicate() == Some("last_seen_at"))
        .and_then(|a| a.object().map(str::to_owned))
}

fn run(store: &mut WorldStore, src: &str) -> ReplayReport {
    let config = parse_config(CONFIG).expect("config");
    let txn = i64::try_from(T0).expect("ms") + 10_000;
    replay(store, &config, "test-source", Cursor::new(src), || txn).expect("replay")
}

#[test]
fn every_line_ends_in_exactly_one_outcome_and_admitted_ones_answer() {
    let path = tmp("outcomes");
    let mut store = WorldStore::open(&path).expect("open");
    let report = run(&mut store, &source());

    assert_eq!(report.lines, 6, "the blank line is not a line");
    assert_eq!(report.recorded, 2, "{report}");
    assert_eq!(report.refused.get(MALFORMED), Some(&1), "{report}");
    assert_eq!(report.refused.get(AFTER_TRANSACTION), Some(&1), "{report}");
    assert_eq!(
        report.lines,
        report.recorded + report.refused_total(),
        "every line is counted exactly once: {report}"
    );
    // The two domain refusals carry the domain's own codes, not ours.
    assert_eq!(report.refused_total() - 2, 2, "{report}");
    assert!(!report.refused.contains_key(ALREADY_RECORDED));

    let now = i64::try_from(T0).expect("ms") + 60_000;
    assert_eq!(
        where_is(&store, "red cup", now).as_deref(),
        Some("workbench")
    );
    assert_eq!(where_is(&store, "blue box", now).as_deref(), Some("dock"));
    assert_eq!(where_is(&store, "faint thing", now), None);
    assert_eq!(where_is(&store, "future cup", now), None);
    store.verify_chain().expect("chain verifies");
    drop(store);
    cleanup(&path);
}

#[test]
fn replaying_the_same_source_again_writes_nothing() {
    let path = tmp("idempotent");
    let mut store = WorldStore::open(&path).expect("open");
    let first = run(&mut store, &source());

    let second = run(&mut store, &source());
    assert_eq!(second.recorded, 0, "{second}");
    assert_eq!(
        second.refused.get(ALREADY_RECORDED),
        Some(&first.recorded),
        "each recorded line is recognised: {second}"
    );
    drop(store);
    cleanup(&path);
}

#[test]
fn an_overlong_line_is_refused_unparsed() {
    let path = tmp("overlong");
    let mut store = WorldStore::open(&path).expect("open");
    let long_label = "x".repeat(kirra_world_sighting_writer::MAX_LINE_BYTES);
    let report = run(
        &mut store,
        &record(&long_label, 2.0, 0.9, T0, "map_localized"),
    );
    assert_eq!(report.refused.get(MALFORMED), Some(&1), "{report}");
    assert_eq!(report.recorded, 0);
    drop(store);
    cleanup(&path);
}

#[test]
fn bad_lines_are_refused_one_by_one_and_the_rest_still_record() {
    let path = tmp("per-line");
    let mut store = WorldStore::open(&path).expect("open");
    let max = kirra_world_sighting_writer::MAX_LINE_BYTES;
    let padded = format!(
        "{}{}",
        " ".repeat(max),
        record("pad", 2.0, 0.9, T0, "map_localized")
    );
    let huge_unterminated_tail = "y".repeat(3 * max);
    let past_i64 = record("far cup", 2.0, 0.9, T0, "map_localized")
        .replace(&T0.to_string(), "9223372036854775808");
    let src = [
        padded,
        past_i64,
        record("red cup", 2.0, 0.9, T0, "map_localized"),
        huge_unterminated_tail,
    ]
    .join("\n");
    let report = run(&mut store, &src);
    assert_eq!(report.lines, 4, "{report}");
    assert_eq!(report.recorded, 1, "{report}");
    assert_eq!(report.refused.get(MALFORMED), Some(&3), "{report}");
    let now = i64::try_from(T0).expect("ms") + 60_000;
    assert_eq!(
        where_is(&store, "red cup", now).as_deref(),
        Some("workbench")
    );
    drop(store);
    cleanup(&path);
}

/// A record whose pose is dead-reckoned `travelled_m` since the last map fix.
fn odometry_record(label: &str, seen_ms: u64, travelled_m: f64) -> String {
    record(label, 2.0, 0.9, seen_ms, "odometry_only").replace(
        r#""localization": "odometry_only""#,
        &format!(r#""localization": "odometry_only", "travelled_m": {travelled_m}"#),
    )
}

#[test]
fn odometry_only_records_within_the_ruled_five_metres_and_refuses_past_them() {
    // KIRRA-WM-SIGHTING-001 drift ruling: the config sets no drift rate, so the
    // ruled 5 % applies; with a 1 m snap radius that is 5 m since the last fix.
    let path = tmp("odometry");
    let mut store = WorldStore::open(&path).expect("open");
    let src = [
        odometry_record("near cup", T0, 4.9),
        odometry_record("far cup", T0 + 1_000, 5.1),
    ]
    .join("\n");
    let report = run(&mut store, &src);
    assert_eq!(report.recorded, 1, "{report}");
    assert_eq!(
        report.refused.get("SIGHT_ODOMETRY_DRIFT_EXCEEDED"),
        Some(&1),
        "{report}"
    );
    let now = i64::try_from(T0).expect("ms") + 60_000;
    assert_eq!(
        where_is(&store, "near cup", now).as_deref(),
        Some("workbench")
    );
    assert_eq!(where_is(&store, "far cup", now), None);
    drop(store);
    cleanup(&path);
}
