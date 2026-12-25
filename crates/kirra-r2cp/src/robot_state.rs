//! ROBOT_STATE and IMU payloads, layout 1 — the host half of `robot_state.hpp`
//! and `imu_report.hpp`.
//!
//! `PROTOCOL.md` binds both layouts. Unknown layouts and states are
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
}

/// One IMU reading, in the sensor's own axes. Acceleration includes gravity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImuReading {
    pub acceleration_mps2: [f32; 3],
    pub rotation_rad_s: [f32; 3],
    pub temperature_c: f32,
}

impl ImuReading {
    /// `None` for an unknown layout, a sensor without a reading, or a value that
    /// is not finite.
    #[must_use]
    pub fn parse(p: &[u8]) -> Option<Self> {
        if p.len() != 32 || p[0] != 1 || p[1] & 1 == 0 {
            return None;
        }
        let mut values = [0f32; 7];
        for (value, bytes) in values.iter_mut().zip(p[4..].chunks_exact(4)) {
            *value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        let [ax, ay, az, rx, ry, rz, temperature_c] = values;
        values.iter().all(|v| v.is_finite()).then_some(Self {
            acceleration_mps2: [ax, ay, az],
            rotation_rad_s: [rx, ry, rz],
            temperature_c,
        })
    }
}

/// Everything an operator or a ROS node is told about the board. Times are the
/// board's own clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoardReport {
    pub boot: u32,
    pub attempt: u32,
    pub state: RobotState,
    pub state_time_us: u64,
    pub age_ms: u64,
    pub imu: Option<(ImuReading, u64)>,
}

impl BoardReport {
    /// One JSON object with the same field names as the bench host tool. Every
    /// string in it is one of the fixed names above, so nothing needs escaping.
    #[must_use]
    pub fn to_json(&self) -> String {
        fn or_null<T: std::fmt::Display>(v: Option<T>) -> String {
            v.map_or_else(|| "null".to_string(), |v| v.to_string())
        }
        let state = &self.state;
        let speed = state
            .left_mm_s
            .zip(state.right_mm_s)
            .map(|(l, r)| (f64::from(l) + f64::from(r)) / 2000.0);
        let faults: Vec<String> = state
            .fault_names()
            .iter()
            .map(|f| format!("\"{f}\""))
            .collect();
        let mut out = String::new();
        let _ = write!(
            out,
            "{{\"state\":\"{}\",\"faults\":[{}],\"actuation_locked\":{},\"counts\":[{},{}],\
             \"speed_mps\":{},\"battery_v\":{},\"steering_rad\":{},\"command_age_ms\":{},\
             \"age_ms\":{},\"time_us\":{},\"boot\":{},\"attempt\":{},\"imu\":",
            state.state_name(),
            faults.join(","),
            state.actuation_locked,
            state.left_count,
            state.right_count,
            or_null(speed),
            or_null(state.battery_mv.map(|v| f64::from(v) / 1000.0)),
            or_null(state.steering_mrad.map(|v| f64::from(v) / 1000.0)),
            or_null(state.command_age_ms),
            self.age_ms,
            self.state_time_us,
            self.boot,
            self.attempt,
        );
        let _ = match &self.imu {
            None => write!(out, "null}}"),
            // Debug of an array of finite f32 is a valid JSON array.
            Some((imu, time_us)) => write!(
                out,
                "{{\"acceleration\":{:?},\"rotation\":{:?},\"temperature_c\":{},\
                 \"time_us\":{time_us}}}}}",
                imu.acceleration_mps2, imu.rotation_rad_s, imu.temperature_c,
            ),
        };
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
        let mut report = BoardReport {
            boot: 7,
            attempt: 2,
            state,
            state_time_us: 90,
            age_ms: 5,
            imu: None,
        };
        assert_eq!(
            report.to_json(),
            "{\"state\":\"fault_latched\",\"faults\":[\"emergency_stop\",\
             \"configuration_invalid\"],\"actuation_locked\":true,\"counts\":[-2,0],\
             \"speed_mps\":0.2,\"battery_v\":11.1,\"steering_rad\":null,\
             \"command_age_ms\":null,\"age_ms\":5,\"time_us\":90,\"boot\":7,\
             \"attempt\":2,\"imu\":null}"
        );
        report.imu = ImuReading::parse(&imu_payload()).map(|imu| (imu, 80));
        assert!(report.to_json().ends_with(
            "\"imu\":{\"acceleration\":[1.5, 0.0, -9.5],\"rotation\":[0.0, 0.0, 0.25],\
             \"temperature_c\":30,\"time_us\":80}}"
        ));
    }

    fn imu_payload() -> [u8; 32] {
        let mut p = [0u8; 32];
        p[..2].copy_from_slice(&[1, 1]);
        for (i, value) in [1.5f32, 0.0, -9.5, 0.0, 0.0, 0.25, 30.0]
            .into_iter()
            .enumerate()
        {
            p[4 + 4 * i..8 + 4 * i].copy_from_slice(&value.to_le_bytes());
        }
        p
    }

    #[test]
    fn refuses_an_imu_reading_it_cannot_use() {
        let good = imu_payload();
        assert!(ImuReading::parse(&good).is_some());
        for (at, value) in [(0, 2), (1, 0)] {
            let mut p = good;
            p[at] = value;
            assert_eq!(ImuReading::parse(&p), None);
        }
        let mut p = good;
        p[4..8].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(ImuReading::parse(&p), None);
        assert_eq!(ImuReading::parse(&good[..31]), None);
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
