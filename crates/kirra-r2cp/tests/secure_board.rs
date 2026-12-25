//! **The secure link against the real firmware code**, built for this machine.
//!
//! `simulation/snapper_board.cpp` runs the firmware's own handshake, Application
//! and safety manager on a pty with simulated sensors. What passes here is
//! agreement between the two implementations, not evidence about a board.
//!
//! Skips when no C++ compiler is available, like the differential test, except
//! in CI.
#![cfg(feature = "pty")]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use kirra_r2cp::handshake::HandshakeError;
use kirra_r2cp::link::{ack_result, LinkError, SerialLink};
use kirra_r2cp::secure::SecureError;
use kirra_r2cp::sim::{MotionCommand, MODE_TRACK};
use kirra_r2cp::{Frame, MessageType};

const KEY: [u8; 32] = [0x31; 32];
const IMAGE: [u8; 32] = [0x52; 32];

fn simulator() -> Option<&'static Path> {
    static BUILT: OnceLock<Option<PathBuf>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../firmware/rosmaster-r2");
            let have = Command::new("g++").arg("--version").output().is_ok();
            if !have {
                assert!(std::env::var_os("CI").is_none(), "CI needs g++");
                eprintln!("SKIP: no g++");
                return None;
            }
            let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("snapper_board");
            let mut build = Command::new("g++");
            build.args(["-std=c++17", "-O2"]);
            for dir in [
                "protocol/include",
                "safety/include",
                "hal/include",
                "kinematics/include",
                "control/include",
                "firmware/include",
                "drivers/include",
                "boards/snapper",
                "tests",
            ] {
                build.arg("-I").arg(root.join(dir));
            }
            for source in [
                "simulation/snapper_board.cpp",
                "firmware/src/control_loop.cpp",
                "firmware/src/runner.cpp",
                "firmware/src/configuration.cpp",
                "safety/src/safety_manager.cpp",
                "safety/src/wheel_monitor.cpp",
                "protocol/src/wire.cpp",
                "protocol/src/command_ack.cpp",
                "kinematics/src/ackermann.cpp",
                "control/src/motion_controller.cpp",
            ] {
                build.arg(root.join(source));
            }
            let status = build.arg("-o").arg(&out).status().expect("run g++");
            assert!(status.success(), "the simulated board does not build");
            Some(out)
        })
        .as_deref()
}

struct Board {
    child: Child,
    device: PathBuf,
    lines: Receiver<String>,
}

impl Board {
    fn start(program: &Path, args: &[&str]) -> Self {
        let hex = |k: [u8; 32]| k.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let mut child = Command::new(program)
            .args([hex(KEY), hex(IMAGE)])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the simulated board");
        let (send, lines) = channel();
        let out = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    return;
                }
            }
        });
        let device = lines.recv_timeout(Duration::from_secs(5)).expect("a path");
        Self {
            child,
            device: device.into(),
            lines,
        }
    }

    fn connect(&self) -> SerialLink {
        let mut link = SerialLink::open(&self.device, None).unwrap();
        let board = link.handshake_secure(&KEY, &IMAGE, 2_000).unwrap();
        assert_eq!((board.version, board.boot), (0x0001_0203, 7));
        link
    }

    /// Wait for the board to print a line that starts with `state` and satisfies
    /// `moving`.
    fn reaches(&self, state: u8, moving: bool) {
        let prefix = format!("state {state} ");
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Ok(line) = self
            .lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            seen.push(line.clone());
            if line.starts_with(&prefix) && moving != line.ends_with("left 0 right 0") {
                return;
            }
        }
        panic!("never reached state {state}, moving {moving}: {seen:?}");
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn track(velocity_mps: f32) -> MotionCommand {
    MotionCommand {
        command_id: 1,
        valid_for_us: 100_000,
        velocity_mps,
        curvature_per_m: 0.0,
        acceleration_limit_mps2: 0.0,
        jerk_limit_mps3: 0.0,
        mode: MODE_TRACK,
    }
}

/// Send one command and return the board's result code.
fn command(link: &mut SerialLink, velocity: f32) -> Option<u16> {
    let seq = link.send_motion(&track(velocity), 0).unwrap();
    ack_result(&link.await_ack(seq, 500).unwrap()?)
}

#[test]
fn arms_drives_and_stops_when_commands_stop() {
    let Some(program) = simulator() else { return };
    let board = Board::start(program, &[]);
    let mut link = board.connect();
    link.arm_and_activate(500).unwrap();
    for _ in 0..40 {
        assert_eq!(command(&mut link, 0.3), Some(0));
        std::thread::sleep(Duration::from_millis(20));
    }
    board.reaches(4, true);
    let (state, age) = link.robot_state().unwrap();
    assert_eq!((state.safety_state, state.active_faults), (4, 0));
    assert!(age < Duration::from_millis(500));
    let report = link.board_report().unwrap();
    assert!(state.left_count > 0 && report.state_time_us > 0);
    let (imu, _) = report.imu.unwrap();
    assert!((imu.acceleration_mps2[2] - 9.81).abs() < 1e-3);
    // Silence from this end stops the robot.
    board.reaches(2, false);
}

#[test]
fn a_command_sent_again_too_late_is_refused() {
    let Some(program) = simulator() else { return };
    let board = Board::start(program, &[]);
    let mut link = board.connect();
    let now = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).unwrap();
    let made = Duration::from(now).as_micros() as u64;
    std::thread::sleep(Duration::from_millis(120));
    link.arm_and_activate(500).unwrap(); // the board is ready, the command is too old
    let seq = link.send_motion(&track(0.3), made).unwrap();
    let ack = link.await_ack(seq, 500).unwrap().unwrap();
    assert_eq!(ack_result(&ack), Some(2), "stale");
    assert_eq!(
        command(&mut link, 0.3),
        Some(0),
        "a new command still drives"
    );
}

#[test]
fn unread_reports_do_not_upset_the_clock() {
    let Some(program) = simulator() else { return };
    let board = Board::start(program, &[]);
    let mut link = board.connect();
    // Reports pile up unread for a while; the clock must survive that.
    std::thread::sleep(Duration::from_millis(1_500));
    link.arm_and_activate(500).unwrap();
    assert_eq!(command(&mut link, 0.1), Some(0));
}

#[test]
fn a_new_session_ends_the_old_one() {
    let Some(program) = simulator() else { return };
    let board = Board::start(program, &[]);
    let mut first = board.connect();
    first.arm_and_activate(500).unwrap();
    assert_eq!(command(&mut first, 0.3), Some(0));
    drop(first);
    let mut second = board.connect();
    assert_ne!(second.robot_state().unwrap().0.safety_state, 4);
    // Plain frames mean nothing to a board in a secure session.
    let plain = kirra_r2cp::encode(&Frame::new(MessageType::Arm, 900, 0)).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&board.device)
        .map(|mut port| port.write_all(&plain))
        .ok(); // only root may open an exclusive port twice
    assert!(second.receive(200).unwrap().frames.is_empty());
}

#[test]
fn refuses_another_key_or_image() {
    let Some(program) = simulator() else { return };
    let board = Board::start(program, &[]);
    let mut link = SerialLink::open(&board.device, None).unwrap();
    assert!(matches!(
        link.handshake_secure(&[9; 32], &IMAGE, 300),
        Err(LinkError::Handshake(HandshakeError::NoResponse))
    ));
    assert!(matches!(
        link.handshake_secure(&KEY, &[9; 32], 1_000),
        Err(LinkError::Secure(SecureError::WrongImage {
            reported: IMAGE
        }))
    ));
    assert!(link.peer().is_none());
    assert!(matches!(
        link.send_motion(&track(0.1), 0),
        Err(LinkError::NotHandshaken)
    ));
    link.handshake_secure(&KEY, &IMAGE, 1_000).unwrap();
}

#[test]
fn a_locked_board_reports_and_will_not_arm() {
    let Some(program) = simulator() else { return };
    let board = Board::start(program, &["--uncalibrated"]);
    let mut link = board.connect();
    let (state, _) = link.robot_state().unwrap();
    assert!(state.actuation_locked);
    assert_eq!(state.fault_names(), ["configuration_invalid"]);
    assert!(matches!(
        link.arm_and_activate(500),
        Err(LinkError::NotAcknowledged(MessageType::Arm))
    ));
}

#[test]
fn the_stop_key_stops_a_moving_robot() {
    let Some(program) = simulator() else { return };
    let mut board = Board::start(program, &[]);
    let mut link = board.connect();
    link.arm_and_activate(500).unwrap();
    for _ in 0..20 {
        assert_eq!(command(&mut link, 0.3), Some(0));
        std::thread::sleep(Duration::from_millis(20));
    }
    writeln!(board.child.stdin.as_mut().unwrap(), "stop").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(command(&mut link, 0.3), Some(7));
    board.reaches(6, false);
}
