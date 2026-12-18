//! **`KIRRA-WM-SIGHTING-001` slice 5 — several processes share one store file.**
//!
//! On the robot the sighting writer, the retention service and the explanation
//! producer each open their own connection to ONE world file. SQLite admits one
//! writer at a time; with no busy handler the loser of a race is refused at
//! once with `SQLITE_BUSY`, so a sighting replay would exit non-zero merely
//! because a retention pass was mid-commit. [`WorldStore::open`] therefore
//! sets a bounded busy wait ([`BUSY_TIMEOUT`]) explicitly rather than relying
//! on the driver's default, and this test pins the behaviour either way.
//!
//! The lock is held here by a raw second connection inside `BEGIN IMMEDIATE`
//! — exactly what another `WorldStore` holds during a fold or a compaction —
//! and released from a thread after a short delay. The append must WAIT and
//! land, not fail. The non-vacuity guard: the same contention with the wait
//! switched off (a raw connection with no busy handler) is refused, so the
//! test would go red if the lock were not actually held.

use kirra_world::reference::{EventId, ObservationId};
use kirra_world_store::{ClaimStatus, NewEvent, WorldStore, WriterClass, BUSY_TIMEOUT};
use std::time::{Duration, Instant};

const T0: i64 = 1_700_000_000_000;
const HOLD: Duration = Duration::from_millis(300);

fn tmp(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "kirra-shared-file-writers-{name}-{}.sqlite",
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

fn append_claim(s: &mut WorldStore, tag: &str) -> Result<(), kirra_world_store::StoreError> {
    let event_id = EventId::new(format!("ev-shared-{tag}")).expect("event id");
    let observation_id = ObservationId::new(format!("obs-shared-{tag}")).expect("obs");
    s.append(&NewEvent {
        event_id: &event_id,
        observation_id: &observation_id,
        txn_time_ms: T0,
        valid_from_ms: T0,
        valid_to_ms: None,
        source: "warehouse-scanner",
        source_version: "1.0.0",
        writer_class: WriterClass::Sensor,
        claim_status: ClaimStatus::Confirmed,
        provenance: &[],
        frame_id: None,
        map_id: None,
        kind: "mission",
        subject: "package_17",
        subject_ref: None,
        predicate: Some("last_seen_at"),
        object: Some("dock_a"),
        payload: "{}",
        payload_schema: 1,
        retention_class: "raw",
        trust: None,
    })
    .map(|_| ())
}

/// Takes the write lock on `path` from a second connection and releases it
/// after [`HOLD`]. Returns once the lock is held.
fn hold_write_lock(path: &std::path::Path) -> std::thread::JoinHandle<()> {
    let path = path.to_path_buf();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let conn = rusqlite::Connection::open(&path).expect("open holder");
        conn.execute_batch("BEGIN IMMEDIATE").expect("take lock");
        held_tx.send(()).expect("signal");
        std::thread::sleep(HOLD);
        conn.execute_batch("COMMIT").expect("release lock");
    });
    held_rx.recv().expect("lock held");
    handle
}

#[test]
fn the_busy_wait_is_bounded_and_covers_a_short_transaction() {
    assert!(BUSY_TIMEOUT >= Duration::from_secs(1));
    assert!(BUSY_TIMEOUT <= Duration::from_secs(30));
    assert!(HOLD < BUSY_TIMEOUT);
}

#[test]
fn an_append_waits_out_another_writer_instead_of_failing() {
    let path = tmp("waits");
    let mut store = WorldStore::open(&path).expect("open store");
    let holder = hold_write_lock(&path);
    let started = Instant::now();
    append_claim(&mut store, "waits").expect("append must wait for the lock, not fail");
    let waited = started.elapsed();
    holder.join().expect("holder thread");
    // It really did contend: the append could not land before the holder let go.
    assert!(
        waited >= HOLD / 2,
        "append returned after {waited:?}; the lock was not contended"
    );
    drop(store);
    cleanup(&path);
}

#[test]
fn without_the_wait_the_same_contention_is_refused() {
    let path = tmp("refused");
    drop(WorldStore::open(&path).expect("install schema"));
    let holder = hold_write_lock(&path);
    let raw = rusqlite::Connection::open(&path).expect("open raw");
    raw.busy_timeout(Duration::ZERO).expect("no wait");
    let refused = raw.execute_batch("BEGIN IMMEDIATE");
    assert!(
        refused.is_err(),
        "a writer with no busy wait must be refused while the lock is held"
    );
    holder.join().expect("holder thread");
    drop(raw);
    cleanup(&path);
}
