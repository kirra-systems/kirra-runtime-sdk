//! **The shipped example config parses** (`KIRRA-WM-SIGHTING-001` slice 5).
//!
//! `deploy/systemd/install_world.sh` copies
//! `deploy/systemd/world-sighting-config.example.json` next to where the real
//! config goes, as the thing an operator edits. An example the writer refuses
//! would send that operator hunting, so it is parsed here by the same
//! `parse_config` the binary uses — a config-format change that forgets the
//! example goes red.

use kirra_world_sighting_writer::parse_config;

const EXAMPLE: &str = include_str!("../../../deploy/systemd/world-sighting-config.example.json");

#[test]
fn the_deployed_example_config_is_accepted_by_the_writer() {
    if let Err(e) = parse_config(EXAMPLE) {
        panic!("the shipped example sighting config is refused: {e}");
    }
}

#[test]
fn the_example_carries_no_drift_budget() {
    // The odometry drift budget is an open ruling; the example must not
    // answer it (and parse_config refuses the key anyway).
    assert!(!EXAMPLE.contains("drift"));
}
