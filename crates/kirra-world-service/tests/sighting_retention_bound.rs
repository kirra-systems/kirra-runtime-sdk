//! **`KIRRA-WM-SIGHTING-001` slice 3 precondition — retention stays bounded
//! under continuous sighting.**
//!
//! The writer process will record sightings around the clock. Sightings are
//! `raw`, so OQ2's 30-day horizon should bound the store — except that
//! compaction never removes a projection head, and the oldest-prefix rule
//! stopped at the first head it met. A label sighted ONCE and never again (a
//! cup that left the room) keeps that sighting as its head forever, so every
//! later row sat behind it and nothing was ever compacted again.
//!
//! This drives exactly that: one "ghost" sighting on day 0, then a sighting of
//! a cup every hour for 90 days, with a fold and a retention pass each day. It
//! holds the store to the 30-day horizon's worth of rows plus the heads. With
//! the oldest-prefix rule alone it would hold all 2,161 rows: every daily pass
//! after day 30 reports `FullyBlocked` at the ghost's generation, which the
//! test also asserts, so the bound is met by §11.3's compact-around-heads
//! escalation and by nothing else.

use kirra_world::observation::{ClockDomain, DomainInstant};
use kirra_world::reference::{EventId, FrameId, MapId, ObservationId};
use kirra_world::retention::{Blocker, RetentionDecision, RetentionPolicy};
use kirra_world::sighting::{
    decide_sighting, Detection, EgoPose, Localization, PlaceAnchor, PlaceSet, SightingPolicy,
};
use kirra_world_service::freshness::FreshnessSource;
use kirra_world_service::query::{Ask, QueryEngine};
use kirra_world_service::read_view::WorldLookup;
use kirra_world_store::sighting_record::SightingRow;
use kirra_world_store::{Validity, WorldStore};

const HOUR_MS: u64 = 60 * 60 * 1_000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// Well clear of the epoch, so a 30-day cutoff is never clamped at zero.
const T0: u64 = 1_700_000_000_000;
const DAYS: u64 = 90;

fn tmp(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "kirra-sighting-retention-{name}-{}.sqlite",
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

fn places() -> PlaceSet {
    PlaceSet::new(
        MapId::new("r2-lab-v1").expect("map"),
        FrameId::new("map").expect("frame"),
        vec![PlaceAnchor {
            key: "workbench".into(),
            x_m: 2.0,
            y_m: 0.0,
        }],
    )
    .expect("places")
}

fn record(store: &mut WorldStore, n: u64, label: &str, at_ms: u64) {
    let at = DomainInstant {
        ms: at_ms,
        domain: ClockDomain::System,
    };
    let pose = EgoPose {
        x_m: 0.0,
        y_m: 0.0,
        heading_rad: 0.0,
        at,
        map: MapId::new("r2-lab-v1").expect("map"),
        frame: FrameId::new("map").expect("frame"),
        localization: Localization::MapLocalized,
    };
    let detection = Detection {
        label: label.to_owned(),
        x_m: 2.0,
        y_m: 0.0,
        score: 0.9,
        calibration: None,
        at,
    };
    let policy = SightingPolicy::new(0.5, 1.0, 0.05, 100).expect("policy");
    let claim = decide_sighting(&detection, &pose, &places(), &policy).expect("admitted");
    let txn = i64::try_from(at_ms).expect("fits");
    store
        .append_sighting(
            &SightingRow {
                event_id: &EventId::new(format!("ev-{n}")).expect("event id"),
                observation_id: &ObservationId::new(format!("obs-{n}")).expect("obs id"),
                txn_time_ms: txn,
                source: "kirra-sighting-writer",
                source_version: "0.1.0",
            },
            &claim,
        )
        .expect("record");
}

#[test]
fn continuous_sighting_keeps_the_store_within_the_horizon() {
    let path = tmp("bound");
    let mut store = WorldStore::open(&path).expect("open");
    let policy = RetentionPolicy::oq2();

    let mut n = 0_u64;
    record(&mut store, n, "ghost", T0);
    // Thirty days of hourly rows, one slack day for the cutoff falling
    // mid-day, plus the two heads.
    let bound: i64 = 31 * 24 + 2;
    let mut peak = 0_i64;
    let mut pinned_by_the_ghost = 0_u32;

    for day in 0..DAYS {
        for hour in 0..24 {
            n += 1;
            record(
                &mut store,
                n,
                "red cup",
                T0 + day * DAY_MS + hour * HOUR_MS + 1,
            );
        }
        store.fold().expect("fold");
        let end_of_day = DomainInstant {
            ms: T0 + (day + 1) * DAY_MS,
            domain: ClockDomain::System,
        };
        let report = store
            .run_retention_pass(&policy, end_of_day)
            .expect("retention pass");
        if report.decision
            == (RetentionDecision::FullyBlocked {
                blocker: Blocker::ProjectionHead,
                at_generation: 1,
            })
        {
            pinned_by_the_ghost += 1;
        }
        assert!(!report.is_pinned(), "day {day}: retention made no progress");

        let rows = store.count().expect("count");
        peak = peak.max(rows);
        assert!(
            rows <= bound,
            "day {day}: {rows} rows retained, over the 30-day bound of {bound}"
        );
    }

    let written = i64::try_from(n + 1).expect("fits");
    assert!(
        written > 2 * bound,
        "the run must write well past the bound for the bound to mean anything"
    );
    assert!(
        pinned_by_the_ghost >= 50,
        "the oldest-prefix rule alone should be stuck at the ghost on every pass \
         after day 30 (was {pinned_by_the_ghost}); otherwise this test is not \
         exercising the escalation"
    );
    store
        .verify_chain()
        .expect("chain intact across every citation");

    // The ghost's sighting is still evidence: retained, answered, and Stale.
    let now = i64::try_from(T0 + DAYS * DAY_MS).expect("fits");
    let view = QueryEngine::new(&store, FreshnessSource::Ruled);
    let composed = view
        .execute(Ask {
            subject: "ghost".to_owned(),
            now_ms: now,
        })
        .expect("ask");
    let WorldLookup::Answered(answers) = composed.lookup() else {
        panic!(
            "the ghost's head must still answer, got {:?}",
            composed.lookup()
        );
    };
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].object(), Some("workbench"));
    assert_eq!(answers[0].validity(), Validity::Stale);

    eprintln!("wrote {written} sightings over {DAYS} days; peak retained {peak} (bound {bound})");
    drop(store);
    cleanup(&path);
}
