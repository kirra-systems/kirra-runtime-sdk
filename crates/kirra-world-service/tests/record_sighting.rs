//! **`KIRRA-WM-SIGHTING-001` slice 2 — the first production `last_seen_at`
//! writer, end to end.**
//!
//! A detection and a pose go through `decide_sighting`, the admitted claim goes
//! through `RecordSighting`, and the fact comes back out of the ordinary read
//! door with the ruled freshness. Three properties, each with its control:
//!
//! 1. **The command adds a door, not a decision** — the same differential
//!    chain-digest comparison `command_surface.rs` uses for every other
//!    command.
//! 2. **The sighting is readable and ages by its own row** — fresh inside five
//!    minutes, stale past it. Without the `(sighting, last_seen_at)` row the
//!    same read refuses `UnclassifiedFreshness`, so a pass here is the row, not
//!    a default.
//! 3. **Clock domains do not mix** — a Boundary-clock sighting is refused and
//!    nothing is written.

use kirra_world::observation::{ClockDomain, DomainInstant};
use kirra_world::reference::{EventId, FrameId, MapId, ObservationId};
use kirra_world::sighting::{
    decide_sighting, Detection, EgoPose, Localization, PlaceAnchor, PlaceSet, SightingClaim,
    SightingPolicy,
};
use kirra_world_service::command::{CommandEngine, RecordSighting};
use kirra_world_service::freshness::FreshnessSource;
use kirra_world_service::query::{Ask, QueryEngine};
use kirra_world_service::read_view::WorldLookup;
use kirra_world_store::sighting_record::SightingRow;
use kirra_world_store::{ClaimStatus, NewEvent, StoreError, Validity, WorldStore, WriterClass};

const T0: u64 = 1_700_000_000_000;
const MINUTE: i64 = 60 * 1_000;
const OBS: &str = "01ARZ3NDEKTSV4RRFFQ69G5SG1";
const EVT: &str = "01ARZ3NDEKTSV4RRFFQ69G5SG2";

fn tmp(name: &str) -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut p = std::env::temp_dir();
    p.push(format!(
        "kirra-sighting-{name}-{}-{n}.sqlite",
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

fn sighting(domain: ClockDomain) -> SightingClaim {
    sighting_at(T0, domain)
}

fn sighting_at(ms: u64, domain: ClockDomain) -> SightingClaim {
    let at = DomainInstant { ms, domain };
    let map = MapId::new("r2-lab-v1").expect("map");
    let frame = FrameId::new("map").expect("frame");
    let places = PlaceSet::new(
        map.clone(),
        frame.clone(),
        vec![
            PlaceAnchor {
                key: "workbench".into(),
                x_m: 3.0,
                y_m: 1.0,
            },
            PlaceAnchor {
                key: "dock".into(),
                x_m: -4.0,
                y_m: 0.0,
            },
        ],
    )
    .expect("places");
    let pose = EgoPose {
        x_m: 1.0,
        y_m: 1.0,
        heading_rad: 0.0,
        at,
        map,
        frame,
        localization: Localization::MapLocalized,
    };
    let detection = Detection {
        label: "  Red   Cup ".into(),
        x_m: 2.0,
        y_m: 0.0,
        score: 0.82,
        calibration: None,
        at,
    };
    let policy = SightingPolicy::new(0.5, 1.0, 0.05, 100).expect("policy");
    decide_sighting(&detection, &pose, &places, &policy).expect("admitted")
}

fn ids() -> (EventId, ObservationId) {
    (
        EventId::new(EVT.to_owned()).expect("event id"),
        ObservationId::new(OBS.to_owned()).expect("observation id"),
    )
}

fn row<'a>(event: &'a EventId, observation: &'a ObservationId) -> SightingRow<'a> {
    row_at(event, observation, i64::try_from(T0).expect("fits") + 50)
}

fn row_at<'a>(
    event: &'a EventId,
    observation: &'a ObservationId,
    txn_time_ms: i64,
) -> SightingRow<'a> {
    SightingRow {
        event_id: event,
        observation_id: observation,
        txn_time_ms,
        source: "kirra-sighting-writer",
        source_version: "0.1.0",
    }
}

fn validity_at(store: &WorldStore, now_ms: i64) -> Validity {
    let view = QueryEngine::new(store, FreshnessSource::Ruled);
    let composed = view
        .execute(Ask {
            subject: "red cup".to_owned(),
            now_ms,
        })
        .expect("a ruled sighting answers");
    let WorldLookup::Answered(answers) = composed.lookup() else {
        panic!("the sighting must answer, got {:?}", composed.lookup());
    };
    let seen = answers
        .iter()
        .find(|a| a.predicate() == Some("last_seen_at"))
        .expect("a last_seen_at answer");
    assert_eq!(seen.object(), Some("workbench"));
    seen.validity()
}

#[test]
fn record_sighting_writes_exactly_what_the_store_door_writes() {
    let (pa, pb) = (tmp("cmd"), tmp("direct"));
    let mut via_command = WorldStore::open(&pa).expect("open");
    let mut direct = WorldStore::open(&pb).expect("open");
    let (e, o) = ids();

    CommandEngine::new(&mut via_command)
        .execute(RecordSighting {
            row: row(&e, &o),
            claim: sighting(ClockDomain::System),
        })
        .expect("command");
    direct
        .append_sighting(&row(&e, &o), &sighting(ClockDomain::System))
        .expect("direct");

    assert_eq!(
        via_command.head_chain().expect("chain"),
        direct.head_chain().expect("chain"),
        "RecordSighting must add a door, not a decision"
    );
    drop((via_command, direct));
    cleanup(&pa);
    cleanup(&pb);
}

#[test]
fn a_recorded_sighting_is_answered_and_ages_by_its_ruled_row() {
    let path = tmp("answer");
    let mut store = WorldStore::open(&path).expect("open");
    let (e, o) = ids();
    CommandEngine::new(&mut store)
        .execute(RecordSighting {
            row: row(&e, &o),
            claim: sighting(ClockDomain::System),
        })
        .expect("record");
    store.fold().expect("fold");

    // Pinned at the exact boundary, measured from CAPTURE: the row's
    // transaction time is 50 ms later, so a writer that started the clock at
    // `txn_time_ms` would still read Fresh at the first stale millisecond.
    let seen = i64::try_from(T0).expect("fits");
    assert_eq!(validity_at(&store, seen + MINUTE), Validity::Fresh);
    assert_eq!(validity_at(&store, seen + 5 * MINUTE), Validity::Fresh);
    assert_eq!(
        validity_at(&store, seen + 5 * MINUTE + 1),
        Validity::Stale,
        "a sighting not renewed in five minutes is a guess and must say so"
    );
    drop(store);
    cleanup(&path);
}

#[test]
fn a_boundary_clock_sighting_is_refused_and_writes_nothing() {
    let path = tmp("boundary");
    let mut store = WorldStore::open(&path).expect("open");
    let (e, o) = ids();
    let err = CommandEngine::new(&mut store)
        .execute(RecordSighting {
            row: row(&e, &o),
            claim: sighting(ClockDomain::Boundary),
        })
        .expect_err("clock domains do not mix");
    assert!(
        matches!(
            err,
            StoreError::SightingClockDomain {
                domain: ClockDomain::Boundary,
                ms: T0
            }
        ),
        "wrong refusal: {err:?}"
    );
    assert_eq!(store.count().expect("count"), 0);
    drop(store);
    cleanup(&path);
}

/// A sighting captured after its row's transaction time would become the
/// label's head while not yet in force, hiding the previous sighting. It is
/// refused, and the previous sighting stays the answer.
#[test]
fn a_future_dated_sighting_is_refused_and_the_previous_one_still_answers() {
    let path = tmp("future");
    let mut store = WorldStore::open(&path).expect("open");
    let (e, o) = ids();
    CommandEngine::new(&mut store)
        .execute(RecordSighting {
            row: row(&e, &o),
            claim: sighting(ClockDomain::System),
        })
        .expect("record the first sighting");

    let seen = i64::try_from(T0).expect("fits");
    let e2 = EventId::new("01ARZ3NDEKTSV4RRFFQ69G5SG3".to_owned()).expect("event id");
    let o2 = ObservationId::new("01ARZ3NDEKTSV4RRFFQ69G5SG4".to_owned()).expect("obs id");
    let err = CommandEngine::new(&mut store)
        .execute(RecordSighting {
            row: row_at(&e2, &o2, seen + 1_000),
            claim: sighting_at(T0 + 2_000, ClockDomain::System),
        })
        .expect_err("a sighting cannot be learned before it happened");
    assert!(
        matches!(
            err,
            StoreError::SightingAfterTransaction { seen_ms, txn_time_ms }
                if seen_ms == seen + 2_000 && txn_time_ms == seen + 1_000
        ),
        "wrong refusal: {err:?}"
    );
    assert_eq!(store.count().expect("count"), 1);

    store.fold().expect("fold");
    assert_eq!(validity_at(&store, seen + 1_500), Validity::Fresh);
    drop(store);
    cleanup(&path);
}

/// The raw door cannot write a `sighting` row, so every stored sighting passed
/// `decide_sighting` — what makes its unstored trust axes derivable.
#[test]
fn the_raw_append_door_refuses_the_sighting_kind() {
    let path = tmp("reserved");
    let mut store = WorldStore::open(&path).expect("open");
    let (e, o) = ids();
    let err = store
        .append(&NewEvent {
            event_id: &e,
            observation_id: &o,
            txn_time_ms: 1,
            valid_from_ms: 1,
            valid_to_ms: None,
            source: "not-the-writer",
            source_version: "0",
            writer_class: WriterClass::Sensor,
            claim_status: ClaimStatus::Confirmed,
            provenance: &[],
            frame_id: None,
            map_id: None,
            kind: "sighting",
            subject: "red cup",
            subject_ref: None,
            predicate: Some("last_seen_at"),
            object: Some("workbench"),
            payload: "{}",
            payload_schema: 1,
            retention_class: "raw",
            trust: None,
        })
        .expect_err("kind `sighting` is reserved for append_sighting");
    assert!(
        matches!(err, StoreError::SightingKindReserved),
        "wrong refusal: {err:?}"
    );
    assert_eq!(store.count().expect("count"), 0);
    drop(store);
    cleanup(&path);
}
