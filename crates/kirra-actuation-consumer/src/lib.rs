//! ADR-0033 — the verifying motor-consumer core: the last hop between the
//! checker's verdict and the serial port, with fail-closed liveness.
//!
//! Composition (all verification lives in ONE place — this crate adds none):
//!
//! - **Gate**: [`RosReleaseGate`] (re-exported from
//!   `kirra-release-token::ros_twist`) — token → strict Ed25519 over the exact
//!   presented bytes → finite decode → freshness → strictly-advancing
//!   sequence. Refusals never advance the watermark.
//! - **Liveness** (SS-002 / ADR-0033 "safe state on the motor side"): no valid
//!   release within the deadline window (≈ [`DEFAULT_MISSED_PERIODS`] control
//!   periods) → **active commanded stop** (decel-to-zero ramp from the last
//!   released speed, at the deployed class's MRC decel rate), then **output
//!   silence**. **Never hold-last-command** — hold-last is the Cruise-drag
//!   failure mode SS-002 exists to prevent.
//! - 🔴 **A refusal must NOT reset the liveness window.** Refusals are not
//!   liveness: a flood of invalid tokens starves into the safe stop exactly
//!   as silence does (mirrors `ReleaseRefusal` never advancing the release
//!   watermark on the SHM path).
//! - **Serial seam**: [`MotorSerial`] — the `NvbootctrlRunner` command-seam
//!   precedent. The real Rosmaster serial protocol is deliberately NOT here
//!   (it needs the physical robot; do not guess a motor protocol). Everything
//!   above the seam is built, tested, and CI-gated now; hardware bringup
//!   implements one trait.

#![forbid(unsafe_code)]

/// Consumer verifying-key enrollment + rotation (the #891 key-distribution
/// gap): pin/load/rotate the governor verifying key on a consumer host. See
/// [`enrollment`].
pub mod enrollment;

pub use kirra_release_token::ros_bound_command::{
    RosBoundCommandGate, RosBoundCommandPayload, RosBoundCommandRefusal,
    ROS_BOUND_COMMAND_PAYLOAD_LEN, ROS_BOUND_COMMAND_V3_PAYLOAD_LEN,
};
pub use kirra_release_token::ros_twist::{
    RosReleaseGate, RosReleaseRefusal, RosTwistPayload, ROS_TWIST_PAYLOAD_LEN,
};
pub use kirra_release_token::{ReleaseDenied, ReleaseToken};

use ed25519_dalek::VerifyingKey;

/// ADR-0033: the liveness deadline is ≈ 3 missed control periods.
pub const DEFAULT_MISSED_PERIODS: u32 = 3;

/// Consecutive `SignatureInvalid` refusals before the key-mismatch alarm
/// latches. An OPERABILITY threshold, not a safety number: refusals already
/// fail closed regardless; this only decides when the consumer starts saying
/// "my pinned key doesn't match the signer" out loud. At the R2's 10–20 Hz
/// command rate, 10 consecutive failures ≈ ½–1 s of uniform signature
/// failure — long enough to rule out a stray corrupt frame, short enough
/// that the diagnosis is up before anyone starts reading logs.
pub const DEFAULT_SIGNATURE_INVALID_ALARM_STREAK: u32 = 10;

/// The operator sentence the key-mismatch alarm carries. Fail-closed is
/// correct; fail-closed-and-MUTE is a defect — a robot in a permanent safe
/// stop must say why. This names the likely cause (rotation misorder) and
/// the recovery.
pub const KEY_MISMATCH_ALARM_EXPLANATION: &str =
    "KEY MISMATCH: every release token is failing Ed25519 verification against this \
     consumer's pinned governor verifying key. Likely cause: key rotation done out of \
     order (the verifier is signing under a new key but this consumer was not re-enrolled \
     first), or a wrong/stale consumer pin. The platform is holding its safe stop and will \
     not move until this is fixed. Recovery: re-enroll the pin with the CURRENT governor \
     verifying key (kirra-consumer-ctl enroll --rotate), restart the consumer. See \
     docs/safety/GOVERNOR_KEY_PROVISIONING.md §7.";

/// The one hardware seam. The real implementation owns the Rosmaster
/// expansion-board serial device (dedicated user/group, mode 0600 — the
/// Tier-3 startup sentinel asserts this) and speaks the vendor protocol.
/// Until hardware access exists, tests drive a recording mock.
///
/// A `write_twist` call is ALREADY past the fence: implementations must not
/// second-guess, buffer-and-replay, or reorder — one call, one frame, in
/// call order.
pub trait MotorSerial {
    type Error: core::fmt::Debug;
    /// Drive the platform at exactly this twist.
    fn write_twist(&mut self, linear_mps: f64, angular_rad_s: f64) -> Result<(), Self::Error>;
}

/// Consumer configuration. Deliberately WITHOUT defaults for the physical
/// numbers — they come from the deployment, not this crate:
#[derive(Clone, Copy, Debug)]
pub struct ConsumerConfig {
    /// ADR-0033 decision-3 freshness window (proposed ≈ 2 control periods).
    /// Load-bearing across consumer restarts — see `RosReleaseGate` docs.
    pub freshness_window_ms: u64,
    /// The control period (the R2's `/cmd_vel` rate is 10–20 Hz → 50–100 ms).
    pub control_period_ms: u64,
    /// Liveness deadline in missed control periods (ADR-0033: ≈ 3;
    /// [`DEFAULT_MISSED_PERIODS`]).
    pub missed_periods: u32,
    /// The decel rate (m/s², > 0, finite) for the active commanded stop —
    /// supply the deployed vehicle class's MRC decel (the "last valid
    /// envelope" of SS-002; see `docs/CONTRACT_PROFILES.md`). There is
    /// deliberately no default: inventing a braking number here would bypass
    /// the class-profile provenance discipline (EP-09).
    pub stop_decel_mps2: f64,
}

/// Constructor-time config refusal — fail-closed before any frame flows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// `stop_decel_mps2` must be finite and > 0 (it authors the safe stop).
    InvalidStopDecel,
    /// `control_period_ms` and `missed_periods` must be non-zero (a zero
    /// deadline window would stop-on-every-tick; zero period divides time out
    /// of the ramp).
    InvalidDeadline,
}

/// What one ingest frame produced.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FrameOutcome {
    /// Gate passed; the enforced twist was written to the serial seam.
    Released { sequence: u64 },
    /// Gate passed but the serial write itself failed. The watermark HAS
    /// advanced (the release was legitimate) and liveness HAS been fed (the
    /// governor is alive); the failure is a hardware fault surfaced to the
    /// supervisor, not a verification event.
    SerialError,
    /// Gate refused — nothing was written, the watermark is untouched, and
    /// the liveness window was NOT fed.
    Refused(RosReleaseRefusal),
}

/// Where the drive layer is in its life cycle. Motion states carry the last
/// RELEASED twist only as the starting point of a future stop ramp — it is
/// never re-emitted as-is (never hold-last-command).
#[derive(Clone, Copy, Debug, PartialEq)]
enum DriveState {
    /// Nothing valid has ever released: the platform has never been commanded
    /// to move, so starvation means SILENCE, not a stop ramp.
    NeverReleased,
    /// Last frame(s) released; `last_linear` is the ramp seed if we starve.
    Driving { last_linear: f64 },
    /// Starved: actively ramping to zero at `stop_decel_mps2`.
    Stopping { current_linear: f64 },
    /// Ramp complete (a final zero twist was written): output silence.
    Silent,
}

/// Per-class refusal counters — the distinguishable diagnostic surface
/// (Tier-2's rogue-flood test watches `no_token`; the key-rotation drill
/// watches `signature_invalid`). A refusal is never just "refused".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefusalBreakdown {
    pub no_token: u64,
    pub digest_mismatch: u64,
    pub signature_invalid: u64,
    pub undecodable: u64,
    pub stale: u64,
    pub sequence_not_advanced: u64,
}

impl RefusalBreakdown {
    fn count(&mut self, refusal: &RosReleaseRefusal) {
        match refusal {
            RosReleaseRefusal::NoToken => self.no_token += 1,
            RosReleaseRefusal::Denied(ReleaseDenied::DigestMismatch) => self.digest_mismatch += 1,
            RosReleaseRefusal::Denied(ReleaseDenied::SignatureInvalid) => {
                self.signature_invalid += 1
            }
            RosReleaseRefusal::Undecodable(_) => self.undecodable += 1,
            RosReleaseRefusal::Stale { .. } => self.stale += 1,
            RosReleaseRefusal::SequenceNotAdvanced { .. } => self.sequence_not_advanced += 1,
        }
    }

    #[must_use]
    pub fn total(&self) -> u64 {
        self.no_token
            + self.digest_mismatch
            + self.signature_invalid
            + self.undecodable
            + self.stale
            + self.sequence_not_advanced
    }
}

/// The consumer's health surface — what a supervisor/monitor reads and what
/// the field engineer sees. Read-only telemetry; nothing here gates the
/// fence (the gate already failed closed before any of this is consulted).
#[derive(Clone, Debug, PartialEq)]
pub struct ConsumerHealth {
    pub releases: u64,
    pub refusals: RefusalBreakdown,
    pub serial_errors: u64,
    /// Consecutive `SignatureInvalid` refusals with no intervening release
    /// or other-class refusal (uniform signature failure is the rotation-
    /// misorder signature; a mixed stream is not).
    pub consecutive_signature_invalid: u32,
    /// LATCHED once `consecutive_signature_invalid` crosses the alarm
    /// streak; cleared only by a VALID release (proof the pin works again).
    /// While true, [`ConsumerHealth::alarm_explanation`] returns the loud
    /// operator sentence.
    pub key_mismatch_alarm: bool,
    /// The starve path finished its ramp — the platform is in output
    /// silence.
    pub silent: bool,
}

impl ConsumerHealth {
    /// The operator sentence for the latched alarm, if any.
    #[must_use]
    pub fn alarm_explanation(&self) -> Option<&'static str> {
        self.key_mismatch_alarm
            .then_some(KEY_MISMATCH_ALARM_EXPLANATION)
    }
}

/// Result of ingesting one V2 evidence-bound frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BoundFrameOutcome {
    /// The V2 gate passed and the exact signed twist reached the serial seam.
    Released {
        sequence: u64,
        nonce: u64,
        scan_sequence: u64,
        tracker_generation: u64,
    },
    /// The release was valid, but the serial write failed.
    SerialError,
    /// The V2 gate refused. Nothing was written and liveness was not fed.
    Refused(RosBoundCommandRefusal),
}

/// Per-class V2 refusal telemetry.
///
/// Kept separate from the deployed V1 `RefusalBreakdown` so adding the richer
/// evidence-binding taxonomy does not alter an existing telemetry contract.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BoundRefusalBreakdown {
    pub no_token: u64,
    pub digest_mismatch: u64,
    pub signature_invalid: u64,
    pub undecodable: u64,
    pub future_issued: u64,
    /// #1230 Part B: tokens minted before this process booted (a restart is a
    /// new trust epoch). Counted separately from `expired` because the two
    /// answer different operator questions: expired = the loop is slow;
    /// predates-boot = a restart happened and pre-boot traffic is being
    /// correctly discarded.
    pub token_predates_boot: u64,
    /// #1230 Part A: a V3 token signed for a different consumer epoch — minted
    /// for a previous process (a restart happened) or another consumer.
    /// Structural, clock-independent.
    pub token_epoch_mismatch: u64,
    /// #1230 Part A: an epoch-less V2 frame reached an epoch-armed consumer
    /// (refused outright: admitting it would be a downgrade around the epoch).
    pub epoch_binding_required: u64,
    pub expired: u64,
    pub lifetime_too_long: u64,
    pub sequence_not_advanced: u64,
    pub nonce_not_advanced: u64,
    pub profile_digest_mismatch: u64,
    pub perception_frame_superseded: u64,
}

impl BoundRefusalBreakdown {
    fn count(&mut self, refusal: &RosBoundCommandRefusal) {
        match refusal {
            RosBoundCommandRefusal::NoToken => self.no_token += 1,
            RosBoundCommandRefusal::Denied(ReleaseDenied::DigestMismatch) => {
                self.digest_mismatch += 1
            }
            RosBoundCommandRefusal::Denied(ReleaseDenied::SignatureInvalid) => {
                self.signature_invalid += 1
            }
            RosBoundCommandRefusal::Undecodable(_) => self.undecodable += 1,
            RosBoundCommandRefusal::FutureIssued { .. } => self.future_issued += 1,
            RosBoundCommandRefusal::TokenPredatesBoot { .. } => self.token_predates_boot += 1,
            RosBoundCommandRefusal::TokenEpochMismatch { .. } => self.token_epoch_mismatch += 1,
            RosBoundCommandRefusal::EpochBindingRequired => self.epoch_binding_required += 1,
            RosBoundCommandRefusal::Expired { .. } => self.expired += 1,
            RosBoundCommandRefusal::LifetimeTooLong { .. } => self.lifetime_too_long += 1,
            RosBoundCommandRefusal::SequenceNotAdvanced { .. } => self.sequence_not_advanced += 1,
            RosBoundCommandRefusal::NonceNotAdvanced { .. } => self.nonce_not_advanced += 1,
            RosBoundCommandRefusal::ProfileDigestMismatch => self.profile_digest_mismatch += 1,
            RosBoundCommandRefusal::PerceptionFrameSuperseded { .. } => {
                self.perception_frame_superseded += 1
            }
        }
    }

    #[must_use]
    pub fn total(&self) -> u64 {
        self.no_token
            + self.digest_mismatch
            + self.signature_invalid
            + self.undecodable
            + self.future_issued
            + self.token_predates_boot
            + self.token_epoch_mismatch
            + self.epoch_binding_required
            + self.expired
            + self.lifetime_too_long
            + self.sequence_not_advanced
            + self.nonce_not_advanced
            + self.profile_digest_mismatch
            + self.perception_frame_superseded
    }
}

/// Health surface for the parallel V2 evidence-bound consumer.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundConsumerHealth {
    pub releases: u64,
    pub refusals: BoundRefusalBreakdown,
    pub serial_errors: u64,
    pub consecutive_signature_invalid: u32,
    pub key_mismatch_alarm: bool,
    pub silent: bool,
}

impl BoundConsumerHealth {
    #[must_use]
    pub fn alarm_explanation(&self) -> Option<&'static str> {
        self.key_mismatch_alarm
            .then_some(KEY_MISMATCH_ALARM_EXPLANATION)
    }
}

/// The consumer: gate + liveness + serial seam. Single-owner, single-thread —
/// exactly one instance per actuation path (the same discipline as the gate).
pub struct MotorConsumer<S: MotorSerial> {
    gate: RosReleaseGate,
    serial: S,
    cfg: ConsumerConfig,
    state: DriveState,
    /// Wall-clock (ms) of the last VALID release. Refusals never touch this.
    last_valid_at_ms: Option<u64>,
    releases: u64,
    refusal_breakdown: RefusalBreakdown,
    consecutive_signature_invalid: u32,
    key_mismatch_alarm: bool,
    serial_errors: u64,
}

impl<S: MotorSerial> MotorConsumer<S> {
    pub fn new(
        governor_vk: VerifyingKey,
        cfg: ConsumerConfig,
        serial: S,
    ) -> Result<Self, ConfigError> {
        if !(cfg.stop_decel_mps2.is_finite() && cfg.stop_decel_mps2 > 0.0) {
            return Err(ConfigError::InvalidStopDecel);
        }
        if cfg.control_period_ms == 0 || cfg.missed_periods == 0 {
            return Err(ConfigError::InvalidDeadline);
        }
        Ok(Self {
            gate: RosReleaseGate::new(governor_vk, cfg.freshness_window_ms),
            serial,
            cfg,
            state: DriveState::NeverReleased,
            last_valid_at_ms: None,
            releases: 0,
            refusal_breakdown: RefusalBreakdown::default(),
            consecutive_signature_invalid: 0,
            key_mismatch_alarm: false,
            serial_errors: 0,
        })
    }

    /// Ingest one frame from the bus: the 32-byte signed payload image plus
    /// the (optional) 96-byte token. Writes to the serial seam ONLY on a full
    /// gate pass — this call IS the chokepoint.
    pub fn on_frame(
        &mut self,
        payload_bytes: &[u8; ROS_TWIST_PAYLOAD_LEN],
        token: Option<&ReleaseToken>,
        now_ms: u64,
    ) -> FrameOutcome {
        match self.gate.release(payload_bytes, token, now_ms) {
            Ok(released) => {
                // Validity restored/confirmed: feed liveness, (re)enter Driving
                // — a valid release during a stop ramp legitimately resumes.
                self.last_valid_at_ms = Some(now_ms);
                self.state = DriveState::Driving {
                    last_linear: released.linear_mps,
                };
                self.releases += 1;
                // A valid release proves the pinned key matches the signer:
                // the uniform-signature-failure evidence is void — clear it.
                self.consecutive_signature_invalid = 0;
                self.key_mismatch_alarm = false;
                match self
                    .serial
                    .write_twist(released.linear_mps, released.angular_rad_s)
                {
                    Ok(()) => FrameOutcome::Released {
                        sequence: released.sequence,
                    },
                    Err(_) => {
                        self.serial_errors += 1;
                        FrameOutcome::SerialError
                    }
                }
            }
            Err(refusal) => {
                // 🔴 Refusals are NOT liveness: last_valid_at_ms untouched.
                self.refusal_breakdown.count(&refusal);
                // Key-mismatch detection: only an UNBROKEN run of
                // SignatureInvalid is the rotation-misorder signature. Any
                // other refusal class breaks the run (tokens that fail for
                // other reasons still parsed/verified structure under the
                // pinned key path, or carry no signature at all).
                if matches!(
                    refusal,
                    RosReleaseRefusal::Denied(ReleaseDenied::SignatureInvalid)
                ) {
                    self.consecutive_signature_invalid =
                        self.consecutive_signature_invalid.saturating_add(1);
                    if self.consecutive_signature_invalid >= DEFAULT_SIGNATURE_INVALID_ALARM_STREAK
                    {
                        // LATCHED (until a valid release): the loud, distinct
                        // diagnostic — see KEY_MISMATCH_ALARM_EXPLANATION.
                        self.key_mismatch_alarm = true;
                    }
                } else {
                    self.consecutive_signature_invalid = 0;
                }
                FrameOutcome::Refused(refusal)
            }
        }
    }

    /// The read-only health surface (the Part-1 loud diagnostic): per-class
    /// refusal counters, the consecutive-`SignatureInvalid` streak, and the
    /// latched key-mismatch alarm with its operator sentence.
    #[must_use]
    pub fn health(&self) -> ConsumerHealth {
        ConsumerHealth {
            releases: self.releases,
            refusals: self.refusal_breakdown,
            serial_errors: self.serial_errors,
            consecutive_signature_invalid: self.consecutive_signature_invalid,
            key_mismatch_alarm: self.key_mismatch_alarm,
            silent: self.state == DriveState::Silent,
        }
    }

    /// The liveness clock — call once per control period. Drives the SS-002
    /// safe state: past the deadline window with no valid release → active
    /// commanded stop (decel ramp), then silence. Idempotent in `Silent`.
    pub fn on_tick(&mut self, now_ms: u64) {
        let deadline_ms = self.cfg.control_period_ms * u64::from(self.cfg.missed_periods);
        let starved = match self.last_valid_at_ms {
            // Never released → nothing ever moved → silence IS the safe state.
            None => false,
            Some(t) => now_ms.saturating_sub(t) > deadline_ms,
        };
        if !starved {
            return;
        }
        // Transition Driving → Stopping exactly once, seeding the ramp from
        // the last RELEASED speed (the last valid envelope's bound).
        if let DriveState::Driving { last_linear } = self.state {
            self.state = DriveState::Stopping {
                current_linear: last_linear,
            };
        }
        if let DriveState::Stopping { current_linear } = self.state {
            let step = self.cfg.stop_decel_mps2 * (self.cfg.control_period_ms as f64 / 1000.0);
            let next = if current_linear.abs() <= step {
                0.0
            } else {
                current_linear - step * current_linear.signum()
            };
            // Active commanded stop: an explicit decreasing twist each period
            // (never a re-emit of the last command), zero angular.
            if self.serial.write_twist(next, 0.0).is_err() {
                self.serial_errors += 1;
            }
            self.state = if next == 0.0 {
                // The zero twist was the final frame; silence from here on.
                DriveState::Silent
            } else {
                DriveState::Stopping {
                    current_linear: next,
                }
            };
        }
        // NeverReleased / Silent: no writes — output silence.
    }

    /// True once the starve path has completed its ramp (final zero written).
    #[must_use]
    pub fn is_silent(&self) -> bool {
        self.state == DriveState::Silent
    }

    /// Valid releases (observability; Tier-2 asserts the refusal counter).
    #[must_use]
    pub fn release_count(&self) -> u64 {
        self.releases
    }

    /// Total gate refusals — the counter the Tier-2 rogue-flood test
    /// watches. Per-class detail is on [`MotorConsumer::health`].
    #[must_use]
    pub fn refusal_count(&self) -> u64 {
        self.refusal_breakdown.total()
    }

    /// Serial write failures on legitimately released frames.
    #[must_use]
    pub fn serial_error_count(&self) -> u64 {
        self.serial_errors
    }

    /// Borrow the serial seam (tests inspect the recording mock through this;
    /// the real consumer never needs it).
    #[must_use]
    pub fn serial(&self) -> &S {
        &self.serial
    }

    /// Mutably borrow the serial seam. Used by the C-ABI surface
    /// (`kirra-consumer-ffi`) to reset its one-slot capture record between
    /// `on_frame`/`on_tick` calls so it can tell whether the core wrote this
    /// call. This lends the seam ONLY — it cannot reach the gate, the
    /// watermark, or the liveness state (those stay private), so it grants no
    /// path to bypass verification.
    pub fn serial_mut(&mut self) -> &mut S {
        &mut self.serial
    }
}

/// Parallel V2 evidence-bound motor consumer.
///
/// This is intentionally separate from `MotorConsumer` during migration:
/// - V1 remains ABI-compatible for current FFI and ROS deployments;
/// - V2 cannot silently fall back to V1;
/// - all V2 evidence, proposal, nonce, expiration, and profile checks occur
///   before the serial seam.
///
/// Like the V1 consumer, refusals never feed liveness. A flood of invalid V2
/// frames therefore starves into the active stop ramp and then output silence.
pub struct BoundMotorConsumer<S: MotorSerial> {
    gate: RosBoundCommandGate,
    serial: S,
    cfg: ConsumerConfig,
    state: DriveState,
    last_valid_at_ms: Option<u64>,
    releases: u64,
    refusal_breakdown: BoundRefusalBreakdown,
    consecutive_signature_invalid: u32,
    key_mismatch_alarm: bool,
    serial_errors: u64,
}

impl<S: MotorSerial> BoundMotorConsumer<S> {
    pub fn new(
        governor_vk: VerifyingKey,
        expected_profile_digest: [u8; 32],
        maximum_token_lifetime_ms: u64,
        boot_wall_ms: u64,
        cfg: ConsumerConfig,
        serial: S,
    ) -> Result<Self, ConfigError> {
        if !(cfg.stop_decel_mps2.is_finite() && cfg.stop_decel_mps2 > 0.0) {
            return Err(ConfigError::InvalidStopDecel);
        }
        if cfg.control_period_ms == 0 || cfg.missed_periods == 0 || maximum_token_lifetime_ms == 0 {
            return Err(ConfigError::InvalidDeadline);
        }

        Ok(Self {
            gate: RosBoundCommandGate::new(
                governor_vk,
                expected_profile_digest,
                maximum_token_lifetime_ms,
                boot_wall_ms,
            ),
            serial,
            cfg,
            state: DriveState::NeverReleased,
            last_valid_at_ms: None,
            releases: 0,
            refusal_breakdown: BoundRefusalBreakdown::default(),
            consecutive_signature_invalid: 0,
            key_mismatch_alarm: false,
            serial_errors: 0,
        })
    }

    /// #1230 Part A — an epoch-armed consumer. `consumer_epoch` is this
    /// process's per-boot epoch (drawn once at startup from the OS random
    /// generator by the caller, never persisted, never reused). The consumer
    /// then admits ONLY V3 frames signed for that epoch
    /// ([`Self::on_bound_frame_v3`]) and refuses every V2 frame with
    /// `EpochBindingRequired`.
    pub fn new_epoch_bound(
        governor_vk: VerifyingKey,
        expected_profile_digest: [u8; 32],
        maximum_token_lifetime_ms: u64,
        boot_wall_ms: u64,
        consumer_epoch: core::num::NonZeroU64,
        cfg: ConsumerConfig,
        serial: S,
    ) -> Result<Self, ConfigError> {
        let mut consumer = Self::new(
            governor_vk,
            expected_profile_digest,
            maximum_token_lifetime_ms,
            boot_wall_ms,
            cfg,
            serial,
        )?;
        consumer.gate = RosBoundCommandGate::new_epoch_bound(
            governor_vk,
            expected_profile_digest,
            maximum_token_lifetime_ms,
            boot_wall_ms,
            consumer_epoch,
        );
        Ok(consumer)
    }

    /// The epoch this consumer publishes for the governor to bind, or `None`
    /// for a V2-only consumer.
    #[must_use]
    pub fn consumer_epoch(&self) -> Option<core::num::NonZeroU64> {
        self.gate.consumer_epoch()
    }

    /// Ingest one 176-byte V2 evidence-bound command and optional 96-byte token.
    ///
    /// Only a complete `RosBoundCommandGate` pass can reach `MotorSerial`. On
    /// an epoch-armed consumer every V2 frame is refused.
    pub fn on_bound_frame(
        &mut self,
        payload_bytes: &[u8; ROS_BOUND_COMMAND_PAYLOAD_LEN],
        token: Option<&ReleaseToken>,
        now_ms: u64,
    ) -> BoundFrameOutcome {
        let result = self.gate.release(payload_bytes, token, now_ms);
        self.settle(result, now_ms)
    }

    /// #1230 Part A — ingest one 184-byte V3 (epoch-bound) command and
    /// optional 96-byte token. Same chokepoint semantics as V2: only a full
    /// gate pass, including the epoch match, can reach `MotorSerial`.
    pub fn on_bound_frame_v3(
        &mut self,
        payload_bytes: &[u8; ROS_BOUND_COMMAND_V3_PAYLOAD_LEN],
        token: Option<&ReleaseToken>,
        now_ms: u64,
    ) -> BoundFrameOutcome {
        let result = self
            .gate
            .release_v3(payload_bytes, token, now_ms)
            .map(|released| released.bound);
        self.settle(result, now_ms)
    }

    /// Shared post-gate handling: a pass feeds liveness and writes the exact
    /// signed twist; a refusal is counted and never feeds liveness.
    fn settle(
        &mut self,
        result: Result<RosBoundCommandPayload, RosBoundCommandRefusal>,
        now_ms: u64,
    ) -> BoundFrameOutcome {
        match result {
            Ok(released) => {
                self.last_valid_at_ms = Some(now_ms);
                self.state = DriveState::Driving {
                    last_linear: released.linear_mps,
                };
                self.releases += 1;
                self.consecutive_signature_invalid = 0;
                self.key_mismatch_alarm = false;

                match self
                    .serial
                    .write_twist(released.linear_mps, released.angular_rad_s)
                {
                    Ok(()) => BoundFrameOutcome::Released {
                        sequence: released.sequence,
                        nonce: released.nonce,
                        scan_sequence: released.scan_sequence,
                        tracker_generation: released.tracker_generation,
                    },
                    Err(_) => {
                        self.serial_errors += 1;
                        BoundFrameOutcome::SerialError
                    }
                }
            }
            Err(refusal) => {
                // Refusals are not liveness.
                self.refusal_breakdown.count(&refusal);

                if matches!(
                    refusal,
                    RosBoundCommandRefusal::Denied(ReleaseDenied::SignatureInvalid)
                ) {
                    self.consecutive_signature_invalid =
                        self.consecutive_signature_invalid.saturating_add(1);

                    if self.consecutive_signature_invalid >= DEFAULT_SIGNATURE_INVALID_ALARM_STREAK
                    {
                        self.key_mismatch_alarm = true;
                    }
                } else {
                    self.consecutive_signature_invalid = 0;
                }

                BoundFrameOutcome::Refused(refusal)
            }
        }
    }

    /// Same SS-002 liveness behavior as V1: starve → active decreasing stop →
    /// final zero → silence. Never hold the last released command.
    pub fn on_tick(&mut self, now_ms: u64) {
        let deadline_ms = self.cfg.control_period_ms * u64::from(self.cfg.missed_periods);

        let starved = match self.last_valid_at_ms {
            None => false,
            Some(last) => now_ms.saturating_sub(last) > deadline_ms,
        };

        if !starved {
            return;
        }

        if let DriveState::Driving { last_linear } = self.state {
            self.state = DriveState::Stopping {
                current_linear: last_linear,
            };
        }

        if let DriveState::Stopping { current_linear } = self.state {
            let step = self.cfg.stop_decel_mps2 * (self.cfg.control_period_ms as f64 / 1000.0);

            let next = if current_linear.abs() <= step {
                0.0
            } else {
                current_linear - step * current_linear.signum()
            };

            if self.serial.write_twist(next, 0.0).is_err() {
                self.serial_errors += 1;
            }

            self.state = if next == 0.0 {
                DriveState::Silent
            } else {
                DriveState::Stopping {
                    current_linear: next,
                }
            };
        }
    }

    #[must_use]
    pub fn health(&self) -> BoundConsumerHealth {
        BoundConsumerHealth {
            releases: self.releases,
            refusals: self.refusal_breakdown,
            serial_errors: self.serial_errors,
            consecutive_signature_invalid: self.consecutive_signature_invalid,
            key_mismatch_alarm: self.key_mismatch_alarm,
            silent: self.state == DriveState::Silent,
        }
    }

    #[must_use]
    pub fn is_silent(&self) -> bool {
        self.state == DriveState::Silent
    }

    #[must_use]
    pub fn release_count(&self) -> u64 {
        self.releases
    }

    #[must_use]
    pub fn refusal_count(&self) -> u64 {
        self.refusal_breakdown.total()
    }

    #[must_use]
    pub fn serial_error_count(&self) -> u64 {
        self.serial_errors
    }

    #[must_use]
    pub fn serial(&self) -> &S {
        &self.serial
    }

    pub fn serial_mut(&mut self) -> &mut S {
        &mut self.serial
    }

    #[must_use]
    pub fn last_released_sequence(&self) -> Option<u64> {
        self.gate.last_released_sequence()
    }

    #[must_use]
    pub fn last_released_nonce(&self) -> Option<u64> {
        self.gate.last_released_nonce()
    }

    #[must_use]
    pub fn latest_perception_frame(&self) -> Option<(u64, u64)> {
        self.gate.latest_perception_frame()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use kirra_release_token::ros_bound_command::issue_ros_bound_command_release;
    use kirra_release_token::ros_twist::issue_ros_release;

    /// Records every write; the Tier-1 assertion surface.
    #[derive(Default)]
    pub struct RecordingSerial {
        pub writes: Vec<(f64, f64)>,
    }
    impl MotorSerial for RecordingSerial {
        type Error = core::convert::Infallible;
        fn write_twist(&mut self, linear: f64, angular: f64) -> Result<(), Self::Error> {
            self.writes.push((linear, angular));
            Ok(())
        }
    }

    fn sk() -> SigningKey {
        SigningKey::from_bytes(&[42u8; 32])
    }

    // Test fixture values only (a real deployment sources stop_decel from its
    // class MRC profile — see ConsumerConfig docs).
    fn cfg() -> ConsumerConfig {
        ConsumerConfig {
            freshness_window_ms: 200,
            control_period_ms: 100,
            missed_periods: DEFAULT_MISSED_PERIODS,
            stop_decel_mps2: 1.0,
        }
    }

    fn consumer() -> MotorConsumer<RecordingSerial> {
        MotorConsumer::new(sk().verifying_key(), cfg(), RecordingSerial::default()).unwrap()
    }

    fn frame(seq: u64, issued: u64, linear: f64) -> ([u8; 32], ReleaseToken) {
        let p = RosTwistPayload {
            sequence: seq,
            issued_at_ms: issued,
            linear_mps: linear,
            angular_rad_s: 0.0,
        };
        (p.encode(), issue_ros_release(&p, &sk()))
    }

    const TEST_PROFILE_DIGEST: [u8; 32] = [0x11; 32];

    fn bound_consumer() -> BoundMotorConsumer<RecordingSerial> {
        BoundMotorConsumer::new(
            sk().verifying_key(),
            TEST_PROFILE_DIGEST,
            200,
            // Boot epoch 0: admits every test token, so the existing scenario
            // matrix keeps exercising the checks it was written for. The
            // predates-boot behavior has its own dedicated tests.
            0,
            cfg(),
            RecordingSerial::default(),
        )
        .unwrap()
    }

    fn bound_payload(
        sequence: u64,
        nonce: u64,
        issued_at_ms: u64,
        linear_mps: f64,
    ) -> RosBoundCommandPayload {
        RosBoundCommandPayload {
            sequence,
            nonce,
            issued_at_ms,
            expires_at_ms: issued_at_ms + 200,
            linear_mps,
            angular_rad_s: 0.1,
            scan_sequence: 77,
            camera_sequence: Some(88),
            tracker_generation: 3,
            profile_digest: TEST_PROFILE_DIGEST,
            evidence_digest: [0x22; 32],
            proposal_digest: [0x33; 32],
        }
    }

    fn bound_frame(
        sequence: u64,
        nonce: u64,
        issued_at_ms: u64,
        linear_mps: f64,
    ) -> ([u8; ROS_BOUND_COMMAND_PAYLOAD_LEN], ReleaseToken) {
        let payload = bound_payload(sequence, nonce, issued_at_ms, linear_mps);
        let token = issue_ros_bound_command_release(&payload, &sk());
        (payload.encode(), token)
    }

    #[test]
    fn bound_consumer_releases_only_after_full_v2_gate_pass() {
        let mut consumer = bound_consumer();
        let (bytes, token) = bound_frame(1, 1001, 10_000, 0.25);

        assert!(matches!(
            consumer.on_bound_frame(&bytes, Some(&token), 10_050),
            BoundFrameOutcome::Released {
                sequence: 1,
                nonce: 1001,
                scan_sequence: 77,
                tracker_generation: 3,
            }
        ));

        assert_eq!(consumer.serial().writes, vec![(0.25, 0.1)]);
        assert_eq!(consumer.release_count(), 1);
        assert_eq!(consumer.last_released_sequence(), Some(1));
        assert_eq!(consumer.last_released_nonce(), Some(1001));
        assert_eq!(consumer.latest_perception_frame(), Some((3, 77)));
    }

    #[test]
    fn bound_consumer_tampered_proposal_never_reaches_serial() {
        let mut consumer = bound_consumer();

        let original = bound_payload(1, 1001, 10_000, 0.25);
        let token = issue_ros_bound_command_release(&original, &sk());

        let mut tampered = original;
        tampered.proposal_digest[0] ^= 1;

        assert!(matches!(
            consumer.on_bound_frame(&tampered.encode(), Some(&token), 10_050),
            BoundFrameOutcome::Refused(RosBoundCommandRefusal::Denied(
                ReleaseDenied::DigestMismatch
            ))
        ));

        assert!(consumer.serial().writes.is_empty());
        assert_eq!(consumer.release_count(), 0);
        assert_eq!(consumer.refusal_count(), 1);
        assert_eq!(consumer.health().refusals.digest_mismatch, 1);
    }

    #[test]
    fn bound_consumer_rejects_replay_and_superseded_evidence() {
        let mut consumer = bound_consumer();

        let first = bound_payload(1, 1001, 10_000, 0.25);
        let first_token = issue_ros_bound_command_release(&first, &sk());
        consumer.on_bound_frame(&first.encode(), Some(&first_token), 10_050);

        let replay_token = issue_ros_bound_command_release(&first, &sk());
        assert!(matches!(
            consumer.on_bound_frame(&first.encode(), Some(&replay_token), 10_060),
            BoundFrameOutcome::Refused(RosBoundCommandRefusal::SequenceNotAdvanced { .. })
        ));

        let mut newer = first;
        newer.sequence = 2;
        newer.nonce = 1002;
        newer.scan_sequence = 78;
        newer.issued_at_ms = 10_060;
        newer.expires_at_ms = 10_260;
        let newer_token = issue_ros_bound_command_release(&newer, &sk());

        assert!(matches!(
            consumer.on_bound_frame(&newer.encode(), Some(&newer_token), 10_070),
            BoundFrameOutcome::Released { sequence: 2, .. }
        ));

        let mut old_frame = newer;
        old_frame.sequence = 3;
        old_frame.nonce = 1003;
        old_frame.scan_sequence = 77;
        old_frame.issued_at_ms = 10_070;
        old_frame.expires_at_ms = 10_270;
        let old_token = issue_ros_bound_command_release(&old_frame, &sk());

        assert!(matches!(
            consumer.on_bound_frame(&old_frame.encode(), Some(&old_token), 10_080),
            BoundFrameOutcome::Refused(RosBoundCommandRefusal::PerceptionFrameSuperseded { .. })
        ));

        assert_eq!(consumer.serial().writes.len(), 2);
        assert_eq!(consumer.health().refusals.perception_frame_superseded, 1);
    }

    #[test]
    fn bound_refusal_flood_does_not_feed_liveness() {
        let mut consumer = bound_consumer();
        let (valid, token) = bound_frame(1, 1001, 10_000, 0.25);

        assert!(matches!(
            consumer.on_bound_frame(&valid, Some(&token), 10_000),
            BoundFrameOutcome::Released { .. }
        ));

        let (rogue, _) = bound_frame(99, 9999, 10_050, 3.0);
        let mut stop_started = false;

        for step in 1..=12u64 {
            let now = 10_000 + step * 50;

            assert!(matches!(
                consumer.on_bound_frame(&rogue, None, now),
                BoundFrameOutcome::Refused(RosBoundCommandRefusal::NoToken)
            ));

            consumer.on_tick(now);

            if consumer.serial().writes.len() > 1 {
                stop_started = true;
                assert!(now >= 10_350);
                break;
            }
        }

        assert!(stop_started);
        assert_eq!(consumer.release_count(), 1);
        assert!(consumer.refusal_count() > 0);
    }

    #[test]
    fn bound_consumer_starvation_ramps_then_silences() {
        let mut consumer = bound_consumer();
        let (bytes, token) = bound_frame(1, 1001, 10_000, 0.25);

        consumer.on_bound_frame(&bytes, Some(&token), 10_000);

        for step in 1..=10u64 {
            consumer.on_tick(10_000 + 300 + step * 100);
        }

        let writes = &consumer.serial().writes;
        assert_eq!(writes[0], (0.25, 0.1));

        let ramp: Vec<f64> = writes[1..].iter().map(|(linear, _)| *linear).collect();

        assert!(!ramp.is_empty());
        assert_eq!(*ramp.last().unwrap(), 0.0);
        assert!(writes[1..].iter().all(|(_, angular)| *angular == 0.0));
        assert!(consumer.is_silent());
        assert!(consumer.health().silent);
    }

    #[test]
    fn config_is_fail_closed() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut c = cfg();
            c.stop_decel_mps2 = bad;
            assert_eq!(
                MotorConsumer::new(sk().verifying_key(), c, RecordingSerial::default()).err(),
                Some(ConfigError::InvalidStopDecel)
            );
        }
        let mut c = cfg();
        c.control_period_ms = 0;
        assert!(MotorConsumer::new(sk().verifying_key(), c, RecordingSerial::default()).is_err());
    }

    #[test]
    fn never_released_means_silence_not_a_stop_ramp() {
        let mut m = consumer();
        for t in (0..2_000).step_by(100) {
            m.on_tick(t);
        }
        assert!(m.serial.writes.is_empty(), "never commanded → never writes");
    }

    #[test]
    fn starvation_ramps_to_zero_then_goes_silent_never_holds_last() {
        let mut m = consumer();
        let (p, t) = frame(1, 10_000, 0.25);
        assert!(matches!(
            m.on_frame(&p, Some(&t), 10_000),
            FrameOutcome::Released { sequence: 1 }
        ));
        // Silence past the 300 ms deadline → ramp: 0.25 → 0.15 → 0.05 → 0 → silent.
        for k in 1..=10u64 {
            m.on_tick(10_000 + 300 + k * 100);
        }
        let w = &m.serial.writes;
        assert_eq!(w[0], (0.25, 0.0), "the released command itself");
        // Every post-starve write strictly decreases in magnitude and the
        // ramp ends at exactly zero — never a re-emit of the last command
        // (never hold-last), never a residual crawl.
        let ramp: Vec<f64> = w[1..].iter().map(|(l, _)| *l).collect();
        assert!(!ramp.is_empty(), "starvation must produce an ACTIVE stop");
        let mut prev = 0.25f64;
        for v in &ramp {
            assert!(
                v.abs() < prev.abs(),
                "ramp must strictly decrease: {ramp:?}"
            );
            prev = *v;
        }
        assert_eq!(*ramp.last().unwrap(), 0.0, "ramp must end at zero");
        assert!(
            w[1..].iter().all(|(_, a)| *a == 0.0),
            "zero angular in stop"
        );
        assert!(m.is_silent());
        // Silent means SILENT: further ticks write nothing.
        let n = m.serial.writes.len();
        m.on_tick(20_000);
        assert_eq!(m.serial.writes.len(), n);
    }

    /// 🔴 The invariant flag: a refusal must NOT reset the liveness window —
    /// a flood of invalid tokens starves into the safe stop exactly as
    /// silence does.
    #[test]
    fn refusal_flood_does_not_reset_the_liveness_window() {
        let mut m = consumer();
        let (p, t) = frame(1, 10_000, 0.25);
        m.on_frame(&p, Some(&t), 10_000);

        // A rogue floods unsigned frames every 50 ms, well past the deadline.
        let (rogue, _) = frame(99, 10_050, 3.0);
        let mut stop_started = false;
        for k in 1..=12u64 {
            let now = 10_000 + k * 50;
            assert!(matches!(
                m.on_frame(&rogue, None, now),
                FrameOutcome::Refused(RosReleaseRefusal::NoToken)
            ));
            m.on_tick(now);
            if m.serial.writes.len() > 1 {
                stop_started = true;
                // The first starve write must come at ~10_350 (deadline 300 ms
                // after the last VALID release at 10_000) — the flood did not
                // push it out.
                assert!(now >= 10_350, "stop must not start before the deadline");
                break;
            }
        }
        assert!(
            stop_started,
            "refusal flood must starve into the stop ramp: refusals are not liveness"
        );
        assert_eq!(m.release_count(), 1);
        assert!(m.refusal_count() >= 1);
    }

    /// Part 1.3 — fail-closed-and-mute is a defect: a sustained run of
    /// SignatureInvalid (the rotation-misorder signature) must latch the
    /// DISTINCT key-mismatch alarm with its operator sentence; mixed
    /// refusals must not; a valid release clears it.
    #[test]
    fn sustained_signature_invalid_latches_the_loud_key_mismatch_alarm() {
        let mut m = consumer();
        // Tokens signed by a DIFFERENT governor key — exactly what a
        // rotation done out of order produces.
        let wrong = SigningKey::from_bytes(&[9u8; 32]);
        for k in 0..DEFAULT_SIGNATURE_INVALID_ALARM_STREAK as u64 {
            let p = RosTwistPayload {
                sequence: k + 1,
                issued_at_ms: 10_000 + k,
                linear_mps: 0.2,
                angular_rad_s: 0.0,
            };
            let t = kirra_release_token::ros_twist::issue_ros_release(&p, &wrong);
            let out = m.on_frame(&p.encode(), Some(&t), 10_000 + k);
            assert!(matches!(
                out,
                FrameOutcome::Refused(RosReleaseRefusal::Denied(ReleaseDenied::SignatureInvalid))
            ));
        }
        let h = m.health();
        assert!(h.key_mismatch_alarm, "alarm must latch at the streak");
        assert_eq!(
            h.alarm_explanation(),
            Some(KEY_MISMATCH_ALARM_EXPLANATION),
            "the alarm must carry the operator sentence"
        );
        assert_eq!(
            h.refusals.signature_invalid,
            u64::from(DEFAULT_SIGNATURE_INVALID_ALARM_STREAK),
            "per-class counter must be distinguishable from other refusals"
        );
        // Nothing was actuated and the fence is intact.
        assert!(m.serial.writes.is_empty());

        // A VALID release (correct key again) clears the alarm.
        let (p_ok, t_ok) = frame(100, 11_000, 0.2);
        assert!(matches!(
            m.on_frame(&p_ok, Some(&t_ok), 11_000),
            FrameOutcome::Released { .. }
        ));
        assert!(!m.health().key_mismatch_alarm);
        assert_eq!(m.health().consecutive_signature_invalid, 0);
    }

    /// A MIXED refusal stream (unsigned frames interleaved with wrong-key
    /// tokens) is not the rotation-misorder signature and must not alarm.
    #[test]
    fn mixed_refusals_do_not_latch_the_key_mismatch_alarm() {
        let mut m = consumer();
        let wrong = SigningKey::from_bytes(&[9u8; 32]);
        for k in 0..(2 * DEFAULT_SIGNATURE_INVALID_ALARM_STREAK as u64) {
            let p = RosTwistPayload {
                sequence: k + 1,
                issued_at_ms: 10_000 + k,
                linear_mps: 0.2,
                angular_rad_s: 0.0,
            };
            if k % 2 == 0 {
                let t = kirra_release_token::ros_twist::issue_ros_release(&p, &wrong);
                m.on_frame(&p.encode(), Some(&t), 10_000 + k);
            } else {
                m.on_frame(&p.encode(), None, 10_000 + k); // NoToken breaks the run
            }
        }
        let h = m.health();
        assert!(!h.key_mismatch_alarm);
        assert!(h.refusals.signature_invalid > 0 && h.refusals.no_token > 0);
    }

    #[test]
    fn valid_release_during_stop_ramp_resumes_driving() {
        let mut m = consumer();
        let (p1, t1) = frame(1, 10_000, 0.25);
        m.on_frame(&p1, Some(&t1), 10_000);
        m.on_tick(10_400); // starved → first ramp write
        assert!(!m.is_silent());
        // Governor recovers: a fresh, advancing release arrives.
        let (p2, t2) = frame(2, 10_500, 0.30);
        assert!(matches!(
            m.on_frame(&p2, Some(&t2), 10_500),
            FrameOutcome::Released { sequence: 2 }
        ));
        // Liveness fed again: the next tick inside the window writes nothing.
        let n = m.serial.writes.len();
        m.on_tick(10_600);
        assert_eq!(m.serial.writes.len(), n);
    }

    // ------------------------------------------------------------------
    // #1230 Part A — epoch-armed consumer
    // ------------------------------------------------------------------

    const EPOCH: u64 = 0x0123_4567_89AB_CDEF;

    fn epoch_consumer(epoch: u64) -> BoundMotorConsumer<RecordingSerial> {
        BoundMotorConsumer::new_epoch_bound(
            sk().verifying_key(),
            TEST_PROFILE_DIGEST,
            200,
            0,
            core::num::NonZeroU64::new(epoch).unwrap(),
            cfg(),
            RecordingSerial::default(),
        )
        .unwrap()
    }

    fn v3_frame(
        epoch: u64,
        sequence: u64,
        nonce: u64,
        issued: u64,
    ) -> ([u8; ROS_BOUND_COMMAND_V3_PAYLOAD_LEN], ReleaseToken) {
        use kirra_release_token::ros_bound_command::{
            issue_ros_bound_command_v3_release, RosBoundCommandPayloadV3,
        };
        let p = RosBoundCommandPayloadV3 {
            bound: bound_payload(sequence, nonce, issued, 0.4),
            consumer_epoch: epoch,
        };
        (p.encode(), issue_ros_bound_command_v3_release(&p, &sk()))
    }

    #[test]
    fn epoch_armed_consumer_drives_only_on_its_own_epoch() {
        let mut c = epoch_consumer(EPOCH);
        assert_eq!(c.consumer_epoch().map(|e| e.get()), Some(EPOCH));

        // A token for a previous process's epoch: refused, nothing written.
        let (old, old_token) = v3_frame(EPOCH ^ 1, 10, 10, 10_000);
        assert!(matches!(
            c.on_bound_frame_v3(&old, Some(&old_token), 10_050),
            BoundFrameOutcome::Refused(RosBoundCommandRefusal::TokenEpochMismatch { .. })
        ));
        assert!(c.serial().writes.is_empty());

        // The first token for THIS epoch releases (no bootstrap deadlock).
        let (own, own_token) = v3_frame(EPOCH, 11, 11, 10_000);
        assert!(matches!(
            c.on_bound_frame_v3(&own, Some(&own_token), 10_060),
            BoundFrameOutcome::Released { sequence: 11, .. }
        ));
        assert_eq!(c.serial().writes, vec![(0.4, 0.1)]);

        let h = c.health();
        assert_eq!(h.refusals.token_epoch_mismatch, 1);
        assert_eq!(c.refusal_count(), 1, "epoch refusals count in the total");
    }

    #[test]
    fn epoch_armed_consumer_refuses_v2_and_counts_it() {
        let mut c = epoch_consumer(EPOCH);
        let p = bound_payload(10, 10, 10_000, 0.4);
        let token = issue_ros_bound_command_release(&p, &sk());
        assert_eq!(
            c.on_bound_frame(&p.encode(), Some(&token), 10_050),
            BoundFrameOutcome::Refused(RosBoundCommandRefusal::EpochBindingRequired)
        );
        assert!(c.serial().writes.is_empty());
        assert_eq!(c.health().refusals.epoch_binding_required, 1);
        assert_eq!(c.refusal_count(), 1);
    }

    /// `total()` previously omitted `token_predates_boot`, so a restart storm
    /// was invisible in the aggregate refusal count. Pinned here.
    #[test]
    fn predates_boot_refusals_count_in_the_total() {
        let mut c = BoundMotorConsumer::new(
            sk().verifying_key(),
            TEST_PROFILE_DIGEST,
            200,
            20_000,
            cfg(),
            RecordingSerial::default(),
        )
        .unwrap();
        let p = bound_payload(10, 10, 10_000, 0.4);
        let token = issue_ros_bound_command_release(&p, &sk());
        let _ = c.on_bound_frame(&p.encode(), Some(&token), 20_050);
        assert_eq!(c.health().refusals.token_predates_boot, 1);
        assert_eq!(c.refusal_count(), 1);
    }
}
