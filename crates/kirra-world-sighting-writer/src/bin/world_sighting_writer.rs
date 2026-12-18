//! **`world_sighting_writer`** — replay detection+pose records into Kirra World.
//!
//! ```text
//! world_sighting_writer <records.jsonl | ->
//! ```
//!
//! Config: `KIRRA_WORLD_DB` (required — the store to write), and
//! `KIRRA_SIGHTING_CONFIG` (required — the place set and thresholds; see
//! `kirra_world_sighting_writer::parse_config`). Neither has a default: a
//! defaulted store is one nobody chose, and defaulted thresholds would be the
//! writer deciding where things are.
//!
//! Prints one summary line, `lines=… recorded=… refused=…` with a count per
//! refusal code, and exits 0. Refused lines are an outcome, not a failure; a
//! store that cannot be written is, and exits 1.

use std::io::BufReader;
use std::time::{SystemTime, UNIX_EPOCH};

use kirra_world_sighting_writer::{
    parse_config, replay, SIGHTING_CONFIG_ENV, WORLD_DB_ENV, WRITER_SOURCE,
};
use kirra_world_store::WorldStore;

fn fail(msg: &str) -> ! {
    eprintln!("world_sighting_writer: {msg}");
    std::process::exit(1)
}

fn required_env(key: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => v,
        _ => fail(&format!("{key} is required; there is no default")),
    }
}

fn wall_clock_ms() -> i64 {
    // Before the epoch is a clock too wrong to stamp evidence with.
    let Ok(d) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        fail("the system clock is before the Unix epoch");
    };
    i64::try_from(d.as_millis()).unwrap_or_else(|_| fail("the system clock is out of range"))
}

fn main() {
    let db = required_env(WORLD_DB_ENV);
    let config_path = required_env(SIGHTING_CONFIG_ENV);
    let Some(input) = std::env::args().nth(1) else {
        fail("usage: world_sighting_writer <records.jsonl | ->");
    };

    let config_text = std::fs::read_to_string(&config_path)
        .unwrap_or_else(|e| fail(&format!("read {config_path}: {e}")));
    let config = parse_config(&config_text).unwrap_or_else(|e| fail(&e.to_string()));
    let mut store = WorldStore::open(std::path::Path::new(&db))
        .unwrap_or_else(|e| fail(&format!("open {db}: {e}")));

    // The input's own name is part of each row's identity, so the same file
    // replayed twice is recognised; stdin is one source, named as such.
    let source = format!("{WRITER_SOURCE}:{input}");
    let result = if input == "-" {
        replay(
            &mut store,
            &config,
            &source,
            std::io::stdin().lock(),
            wall_clock_ms,
        )
    } else {
        let file =
            std::fs::File::open(&input).unwrap_or_else(|e| fail(&format!("open {input}: {e}")));
        replay(
            &mut store,
            &config,
            &source,
            BufReader::new(file),
            wall_clock_ms,
        )
    };
    match result {
        Ok(report) => println!("world_sighting_writer: {report}"),
        Err(e) => fail(&e.to_string()),
    }
}
