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
fn the_example_admits_odometry_for_the_ruled_five_metres() {
    // KIRRA-WM-SIGHTING-001 drift ruling: 5 % drift and a 1 m snap radius
    // admit odometry-only poses for 5 m since the last map fix. The example
    // states the ruled rate explicitly so an operator sees what to replace
    // with a measured one.
    let config = parse_config(EXAMPLE).expect("example parses");
    let budget = config
        .policy
        .max_odometry_travel_m()
        .expect("the ruled budget applies");
    assert!((budget - 5.0).abs() < 1e-9, "budget {budget}");
    assert!(!EXAMPLE.contains("max_odometry_travel_m"));
}
