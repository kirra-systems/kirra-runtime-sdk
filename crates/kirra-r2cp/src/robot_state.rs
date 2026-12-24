//! ROBOT_STATE payload, layout 1 — the host half of `robot_state.hpp`.
//!
//! `PROTOCOL.md` §ROBOT_STATE binds the layout. Unknown layouts and states are
//! refused, never guessed: this is what an operator is told about the robot.

use std::fmt::Write as _;

pub const ROBOT_STATE_PAYLOAD_LEN: usize = 32;

/// `safety_manager.hpp` discriminants, in order.
const SAFETY_STATES: [&str; 8] = [
    "boot",
    "self_test",
    "standby",
    "armed",
    "active",
    "controlled_stop",
    "fault_latched",
    "firmware_update",
];

/// `safety_manager.hpp` fault bits, in order.
const FAULTS: [&str; 15] = [
    "emergency_stop",
    "command_timeout",
    "brownout",
    "battery_undervoltage",
    "battery_overcurrent",
    "motor_overtemperature",
    "control_deadline_missed",
    "encoder_implausible",
    "motor_runaway",
    "steering_implausible",
    "imu_invalid",
    "communication_corrupt",
    "configuration_invalid",
    "watchdog_precursor",
    "self_test_failed",
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RobotState {
    pub safety_state: u8,
    /// This firmware cannot move the motors or the steering at all.
    pub actuation_locked: bool,
    pub active_faults: u32,
    pub latched_faults: u32,
    pub left_count: i32,
    pub right_count: i32,
    pub left_mm_s: Option<i16>,
    pub right_mm_s: Option<i16>,
    pub battery_mv: Option<u16>,
    /// The angle last requested; the board cannot measure it.
    pub steering_mrad: Option<i16>,
    pub command_age_ms: Option<u16>,
}

impl RobotState {
    #[must_use]
    pub fn parse(p: &[u8]) -> Option<Self> {
        if p.len() != ROBOT_STATE_PAYLOAD_LEN
            || p[0] != 1
            || usize::from(p[1]) >= SAFETY_STATES.len()
        {
            return None;
        }
        let u16_at = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
        let i16_at = |i: usize| i16::from_le_bytes([p[i], p[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
        let i32_at = |i: usize| i32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
        let known = |v: i16| (v != i16::MIN).then_some(v);
        let present = |v: u16| (v != u16::MAX).then_some(v);
        Some(Self {
            safety_state: p[1],
            actuation_locked: u16_at(2) & 1 != 0,
            active_faults: u32_at(4),
            latched_faults: u32_at(8),
            left_count: i32_at(12),
            right_count: i32_at(16),
            left_mm_s: known(i16_at(20)),
            right_mm_s: known(i16_at(22)),
            battery_mv: present(u16_at(24)),
            steering_mrad: known(i16_at(26)),
            command_age_ms: present(u16_at(28)),
        })
    }

    #[must_use]
    pub fn state_name(&self) -> &'static str {
        SAFETY_STATES
            .get(usize::from(self.safety_state))
            .unwrap_or(&"unknown")
    }

    /// Active and latched faults by name.
    #[must_use]
    pub fn fault_names(&self) -> Vec<String> {
        let faults = self.active_faults | self.latched_faults;
        (0..32usize)
            .filter(|bit| faults >> bit & 1 != 0)
            .map(|bit| {
                FAULTS
                    .get(bit)
                    .map_or_else(|| format!("fault_{bit}"), |name| (*name).to_string())
            })
            .collect()
    }

    /// One JSON object with the same field names as the bench host tool. Every
    /// string in it is one of the fixed names above, so nothing needs escaping.
    #[must_use]
    pub fn to_json(&self, age_ms: u64) -> String {
        fn or_null<T: std::fmt::Display>(v: Option<T>) -> String {
            v.map_or_else(|| "null".to_string(), |v| v.to_string())
        }
        let speed = self
            .left_mm_s
            .zip(self.right_mm_s)
            .map(|(l, r)| (f64::from(l) + f64::from(r)) / 2000.0);
        let faults: Vec<String> = self
            .fault_names()
            .iter()
            .map(|f| format!("\"{f}\""))
            .collect();
        let mut out = String::new();
        let _ = write!(
            out,
            "{{\"state\":\"{}\",\"faults\":[{}],\"actuation_locked\":{},\"counts\":[{},{}],\
             \"speed_mps\":{},\"battery_v\":{},\"steering_rad\":{},\"command_age_ms\":{},\
             \"age_ms\":{age_ms}}}",
            self.state_name(),
            faults.join(","),
            self.actuation_locked,
            self.left_count,
            self.right_count,
            or_null(speed),
            or_null(self.battery_mv.map(|v| f64::from(v) / 1000.0)),
            or_null(self.steering_mrad.map(|v| f64::from(v) / 1000.0)),
            or_null(self.command_age_ms),
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> [u8; 32] {
        let mut p = [0u8; 32];
        p[0] = 1;
        p[1] = 6;
        p[2] = 1;
        p[5] = 0x10; // configuration_invalid
        p[8] = 1; // emergency_stop
        p[12..16].copy_from_slice(&(-2i32).to_le_bytes());
        p[20..22].copy_from_slice(&100i16.to_le_bytes());
        p[22..24].copy_from_slice(&300i16.to_le_bytes());
        p[24..26].copy_from_slice(&11_100u16.to_le_bytes());
        p[26..28].copy_from_slice(&i16::MIN.to_le_bytes());
        p[28..30].copy_from_slice(&u16::MAX.to_le_bytes());
        p
    }

    #[test]
    fn reads_values_and_unknowns() {
        let state = RobotState::parse(&payload()).unwrap();
        assert_eq!(state.left_count, -2);
        assert_eq!(
            state.to_json(5),
            "{\"state\":\"fault_latched\",\"faults\":[\"emergency_stop\",\
             \"configuration_invalid\"],\"actuation_locked\":true,\"counts\":[-2,0],\
             \"speed_mps\":0.2,\"battery_v\":11.1,\"steering_rad\":null,\
             \"command_age_ms\":null,\"age_ms\":5}"
        );
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        for (at, value) in [(0, 2), (1, 8)] {
            let mut p = payload();
            p[at] = value;
            assert_eq!(RobotState::parse(&p), None);
        }
        assert_eq!(RobotState::parse(&payload()[..31]), None);
    }
}
