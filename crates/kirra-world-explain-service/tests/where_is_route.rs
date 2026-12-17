//! **`POST /where-is/current`, end to end over real sightings.**
//!
//! `KIRRA-WM-SIGHTING-001` slice 4. Sightings go in the way production writes
//! them — `decide_sighting`, then `RecordSighting`, then a fold — and come out
//! of the producer's route table as a place and a recency category. Every
//! outcome is exercised, and each refusal is checked to stay distinct from
//! "not seen".

use kirra_explain_types::{SightingRecency, WhereIsOutcome, WHERE_IS_PATH};
use kirra_world::observation::{ClockDomain, DomainInstant};
use kirra_world::reference::{EventId, FrameId, MapId, ObservationId};
use kirra_world::sighting::{
    decide_sighting, Detection, EgoPose, Localization, PlaceAnchor, PlaceSet, SightingPolicy,
};
use kirra_world_explain_service::service::{dispatch, dispatch_at};
use kirra_world_service::command::{CommandEngine, RecordSighting};
use kirra_world_store::sighting_record::SightingRow;
use kirra_world_store::WorldStore;

const T0: u64 = 1_700_000_000_000;
const MINUTE: i64 = 60_000;

fn tmp(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "kirra-where-is-{name}-{}.sqlite",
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

/// Record `label` seen 1 m ahead of an ego at the origin (→ the workbench).
fn see(store: &mut WorldStore, n: u32, label: &str) {
    let at = DomainInstant {
        ms: T0,
        domain: ClockDomain::System,
    };
    let map = MapId::new("r2-lab-v1").expect("map");
    let frame = FrameId::new("map").expect("frame");
    let places = PlaceSet::new(
        map.clone(),
        frame.clone(),
        vec![PlaceAnchor {
            key: "workbench".into(),
            x_m: 1.0,
            y_m: 0.0,
        }],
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
        x_m: 1.0,
        y_m: 0.0,
        score: 0.9,
        calibration: None,
        at,
    };
    let policy = SightingPolicy::new(0.5, 1.0, 0.05, 100).expect("policy");
    let claim = decide_sighting(&detection, &pose, &places, &policy).expect("admitted");
    let event = EventId::new(format!("where-evt-{n}")).expect("event id");
    let observation = ObservationId::new(format!("where-obs-{n}")).expect("observation id");
    CommandEngine::new(store)
        .execute(RecordSighting {
            row: SightingRow {
                event_id: &event,
                observation_id: &observation,
                txn_time_ms: i64::try_from(T0).expect("ms") + 10,
                source: "where-is-test",
                source_version: "0",
            },
            claim,
        })
        .expect("recorded");
}

fn ask(store: &WorldStore, body: &str, now_ms: i64) -> (&'static str, WhereIsOutcome) {
    let r = dispatch_at(store, "POST", WHERE_IS_PATH, body.as_bytes(), now_ms);
    let outcome = serde_json::from_str(&r.body).expect("every response is a WhereIsOutcome");
    (r.status, outcome)
}

fn seen_plus(ms: i64) -> i64 {
    i64::try_from(T0).expect("ms") + ms
}

#[test]
fn a_recorded_sighting_is_located_and_ages_from_recent_to_stale() {
    let path = tmp("located");
    let mut store = WorldStore::open(&path).expect("open");
    see(&mut store, 1, "Red Cup");
    store.fold().expect("fold");

    let (status, recent) = ask(&store, r#"{"name": "red_cup"}"#, seen_plus(MINUTE));
    assert_eq!(status, "200 OK");
    assert_eq!(
        recent,
        WhereIsOutcome::Located {
            subject: "red cup".into(),
            place: "workbench".into(),
            recency: SightingRecency::Recent,
        }
    );
    let (_, stale) = ask(&store, r#"{"name": "RED CUP"}"#, seen_plus(6 * MINUTE));
    assert!(
        matches!(
            stale,
            WhereIsOutcome::Located {
                recency: SightingRecency::Stale,
                ..
            }
        ),
        "past the ruled 5-minute row the same sighting is stale: {stale:?}"
    );
    drop(store);
    cleanup(&path);
}

#[test]
fn an_unseen_thing_is_an_answer_and_a_partial_name_does_not_match() {
    let path = tmp("unseen");
    let mut store = WorldStore::open(&path).expect("open");
    see(&mut store, 1, "red cup");
    store.fold().expect("fold");
    for name in ["blue box", "cup", "red cup handle"] {
        let (status, outcome) = ask(
            &store,
            &format!(r#"{{"name": "{name}"}}"#),
            seen_plus(MINUTE),
        );
        assert_eq!(
            (status, outcome),
            ("200 OK", WhereIsOutcome::NotSeen),
            "{name}"
        );
    }
    drop(store);
    cleanup(&path);
}

#[test]
fn two_labels_with_one_name_are_ambiguous_not_a_guess() {
    let path = tmp("ambiguous");
    let mut store = WorldStore::open(&path).expect("open");
    see(&mut store, 1, "red cup");
    see(&mut store, 2, "red_cup");
    store.fold().expect("fold");
    let (status, outcome) = ask(&store, r#"{"name": "red cup"}"#, seen_plus(MINUTE));
    assert_eq!(status, "200 OK");
    assert_eq!(
        outcome,
        WhereIsOutcome::Ambiguous {
            candidates: vec!["red cup".into(), "red_cup".into()],
        }
    );
    drop(store);
    cleanup(&path);
}

#[test]
fn the_request_carries_a_name_and_nothing_else() {
    let path = tmp("contract");
    let store = WorldStore::open(&path).expect("open");
    let r = dispatch_at(
        &store,
        "POST",
        WHERE_IS_PATH,
        br#"{"name": "red cup", "now_ms": 1}"#,
        seen_plus(0),
    );
    assert_eq!(
        r.status, "400 Bad Request",
        "a steering field is refused: {}",
        r.body
    );
    let (status, outcome) = ask(&store, r#"{"name": "?!"}"#, seen_plus(0));
    assert_eq!(status, "400 Bad Request");
    assert!(matches!(outcome, WhereIsOutcome::Unavailable { .. }));
    assert_eq!(
        dispatch_at(&store, "GET", WHERE_IS_PATH, b"", seen_plus(0)).status,
        "405 Method Not Allowed"
    );
    // An empty store has nothing seen, and says so as an answer.
    assert_eq!(
        ask(&store, r#"{"name": "red cup"}"#, seen_plus(0)),
        ("200 OK", WhereIsOutcome::NotSeen)
    );
    // The clocked entry point still serves every clock-free route.
    assert_eq!(
        dispatch_at(&store, "GET", "/health", b"", 0),
        dispatch(&store, "GET", "/health", b"")
    );
    drop(store);
    cleanup(&path);
}
