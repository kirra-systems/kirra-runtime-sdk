//! **checker_probe** — offline CLI: run the KIRRA slow-loop checker on an
//! INJECTED trajectory. Used by the R2 refusal drill (`robot/refusal_drill.py`,
//! scenario `out_of_corridor`) to show the checker refusing a proposal that
//! leaves drivable space — a proposal the Occy doer will not author itself.
//!
//!   checker_probe < probe.json
//!   probe.json = {"world": <the /plan request body>, "trajectory": [{"x","y","heading","v","t"}, ..]}
//!   stdout     = {"verdict","admitted","reason_code","reason","advisory": true}
//!
//! Exit 0 when the checker produced a verdict (admitted or not), 2 on a seam
//! rejection (malformed / non-finite input), 1 on unreadable input. No network
//! listener and no actuation path: stdin in, one JSON line out.

use std::io::Read;

use kirra_sidecars::planner::{check_injected_trajectory, PlanRequest, TrajPt};
use serde::Deserialize;

#[derive(Deserialize)]
struct Probe {
    world: PlanRequest,
    trajectory: Vec<TrajPt>,
}

fn main() {
    let mut raw = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut raw) {
        eprintln!("checker_probe: read stdin: {e}");
        std::process::exit(1);
    }
    let probe: Probe = match serde_json::from_slice(&raw) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("checker_probe: malformed probe JSON: {e}");
            std::process::exit(1);
        }
    };
    match check_injected_trajectory(&probe.world, &probe.trajectory) {
        Ok(check) => {
            println!(
                "{}",
                serde_json::to_string(&check).unwrap_or_else(|_| "{}".into())
            );
        }
        Err(rej) => {
            println!("{}", rej.to_json());
            std::process::exit(2);
        }
    }
}
