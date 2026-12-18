//! #1230 — what a consumer restart does to replay protection.
//!
//! HISTORY: this file originally pinned the UNDESIRED behaviour — a restarted
//! consumer accepted any pre-restart token still inside its own wall-clock
//! lifetime, because all three gate watermarks are in-memory and expiry was
//! the only refusal left standing. That made the post-restart replay window
//! exactly `maximum_lifetime_ms` wide, i.e. a function of the CONFIGURABLE
//! `KIRRA_FRESHNESS_WINDOW_MS` rather than of restart itself.
//!
//! #1230 Part B (interim) added `boot_wall_ms`: a token ISSUED before this
//! process booted is refused with `TokenPredatesBoot`. That comparison is
//! time-anchored, so a backward wall step DURING the restart re-opened the
//! window — which this file then pinned as expected-but-undesired.
//!
//! #1230 Part A (structural) closes it: the consumer draws a random per-boot
//! epoch, the governor binds it into the SIGNED V3 payload, and an
//! epoch-armed gate refuses any other epoch with `TokenEpochMismatch` and any
//! epoch-less V2 frame with `EpochBindingRequired`. No clock is consulted, so
//! the clock-step case now flips to a refusal. The Part B tests below still
//! hold for V2-only gates; the V3 tests are the deployed invariant.

use core::num::NonZeroU64;
use ed25519_dalek::SigningKey;
use kirra_release_token::ros_bound_command::{
    issue_ros_bound_command_release, issue_ros_bound_command_v3_release, RosBoundCommandGate,
    RosBoundCommandPayload, RosBoundCommandPayloadV3, RosBoundCommandRefusal,
};

const MAXIMUM_LIFETIME_MS: u64 = 200;
const PROFILE: [u8; 32] = [0x11; 32];

fn key() -> SigningKey {
    SigningKey::from_bytes(&[42u8; 32])
}

fn payload() -> RosBoundCommandPayload {
    RosBoundCommandPayload {
        sequence: 10,
        nonce: 9001,
        issued_at_ms: 10_000,
        expires_at_ms: 10_000 + MAXIMUM_LIFETIME_MS,
        linear_mps: 0.75,
        angular_rad_s: -0.25,
        scan_sequence: 77,
        camera_sequence: Some(88),
        tracker_generation: 3,
        profile_digest: PROFILE,
        evidence_digest: [0x22; 32],
        proposal_digest: [0x33; 32],
    }
}

/// A consumer process with a stated boot instant: same key, same pinned
/// profile, no watermarks. This is what "restart" means throughout this file —
/// every in-memory watermark is gone, and only `boot_wall_ms` distinguishes
/// the new epoch from the old.
fn consumer_booted_at(boot_wall_ms: u64) -> RosBoundCommandGate {
    RosBoundCommandGate::new(
        key().verifying_key(),
        PROFILE,
        MAXIMUM_LIFETIME_MS,
        boot_wall_ms,
    )
}

/// THE FLIP (#1230 acceptance): a pre-restart token is refused after restart
/// REGARDLESS of its remaining lifetime, with the distinct predates-boot code
/// — not incidentally by expiry.
///
/// This test previously asserted the opposite, deliberately, so that the fix
/// would force this edit rather than leave a stale expectation.
#[test]
fn a_pre_restart_token_is_refused_after_restart_despite_remaining_lifetime() {
    let payload = payload();
    let token = issue_ros_bound_command_release(&payload, &key());
    let bytes = payload.encode();

    // Epoch A: consumer booted before the mint; releases normally.
    let mut before = consumer_booted_at(9_000);
    before
        .release(&bytes, Some(&token), 10_050)
        .expect("released normally under epoch A");

    // Restart at 10_055 — AFTER the mint. The token still has ~140 ms of
    // signed lifetime at now=10_060; that lifetime no longer matters.
    let mut after = consumer_booted_at(10_055);
    let replayed = after.release(&bytes, Some(&token), 10_060);

    assert_eq!(
        replayed,
        Err(RosBoundCommandRefusal::TokenPredatesBoot {
            issued_at_ms: 10_000,
            boot_wall_ms: 10_055,
        }),
        "a restart is a new trust epoch: pre-boot mints are refused at the \
         boundary, not by waiting out their expiry"
    );
}

/// No bootstrap deadlock (#1230 acceptance): the first legitimately fresh
/// token after a restart — minted at or after the boot instant — is admitted
/// on the first cycle, and the gate then enforces its watermarks normally
/// within the new epoch (non-vacuity: the refusals above must not be a gate
/// that refuses everything).
#[test]
fn a_fresh_post_restart_token_is_admitted_and_the_epoch_then_enforces_normally() {
    let mut consumer = consumer_booted_at(10_055);

    let mut fresh = payload();
    fresh.sequence = 500;
    fresh.nonce = 90_000;
    fresh.scan_sequence = 900;
    fresh.tracker_generation = 9;
    fresh.issued_at_ms = 50_000;
    fresh.expires_at_ms = 50_000 + MAXIMUM_LIFETIME_MS;
    let fresh_token = issue_ros_bound_command_release(&fresh, &key());

    consumer
        .release(&fresh.encode(), Some(&fresh_token), 50_050)
        .expect("the new epoch's first token is accepted — no deadlock");

    // The watermark is live again: the same frame replayed is refused.
    assert!(
        consumer
            .release(&fresh.encode(), Some(&fresh_token), 50_060)
            .is_err(),
        "the restarted gate must enforce replay protection within its own epoch"
    );
}

/// The boundary is strict `<`: a token minted at EXACTLY the boot instant is
/// admitted. The verifier minting in the same millisecond the consumer comes
/// up is the current epoch, not the previous one.
#[test]
fn a_token_minted_at_the_boot_instant_is_admitted() {
    let mut consumer = consumer_booted_at(10_000);
    let p = payload(); // issued_at_ms == 10_000 == boot
    let token = issue_ros_bound_command_release(&p, &key());
    consumer
        .release(&p.encode(), Some(&token), 10_050)
        .expect("issued_at == boot is the current epoch");
}

/// A token that is BOTH pre-boot and expired is refused on every path.
/// Pinned so a future reordering of the gate's checks cannot silently admit
/// one of the two cases.
#[test]
fn a_pre_boot_and_expired_token_is_refused() {
    let p = payload();
    let token = issue_ros_bound_command_release(&p, &key());
    let mut consumer = consumer_booted_at(10_055);
    let refused = consumer.release(&p.encode(), Some(&token), p.expires_at_ms + 10);
    assert!(refused.is_err(), "no path admits it: {refused:?}");
}

/// The exposure statement, updated: the window no longer scales with the
/// configured token lifetime. Pre-Part-B, "one ms before expiry" was the
/// just-inside acceptance that made the window equal the lifetime; now the
/// boot instant refuses it however much lifetime remains — including under a
/// ten-fold longer configured lifetime.
#[test]
fn the_exposure_window_no_longer_scales_with_the_configured_lifetime() {
    let p = payload();
    let token = issue_ros_bound_command_release(&p, &key());
    let mut just_after_boot = consumer_booted_at(p.issued_at_ms + 1);
    assert!(matches!(
        just_after_boot.release(&p.encode(), Some(&token), p.expires_at_ms - 1),
        Err(RosBoundCommandRefusal::TokenPredatesBoot { .. })
    ));

    let mut long = payload();
    long.expires_at_ms = long.issued_at_ms + 10 * MAXIMUM_LIFETIME_MS;
    let long_token = issue_ros_bound_command_release(&long, &key());
    let mut consumer = RosBoundCommandGate::new(
        key().verifying_key(),
        PROFILE,
        10 * MAXIMUM_LIFETIME_MS,
        long.issued_at_ms + 1,
    );
    assert!(matches!(
        consumer.release(&long.encode(), Some(&long_token), long.issued_at_ms + 500),
        Err(RosBoundCommandRefusal::TokenPredatesBoot { .. })
    ));
}

/// LEGACY SCOPE, kept visible: a V2-only gate (no epoch) still relies on the
/// time-anchored Part B fence alone, so a backward wall step during the
/// restart defeats it. This is why the deployed consumer is epoch-armed (and
/// refuses V2 outright); the V3 test below is the flip of this case.
#[test]
fn a_v2_only_gate_is_still_blind_to_a_backward_clock_step_across_restart() {
    let p = payload(); // minted at 10_000
    let token = issue_ros_bound_command_release(&p, &key());

    // The restart happens after the mint, but the wall clock stepped back:
    // the consumer records boot at 9_990 — BEFORE the mint it should fence.
    let mut consumer = consumer_booted_at(9_990);
    assert!(
        consumer.release(&p.encode(), Some(&token), 10_050).is_ok(),
        "V2-only gates carry no epoch; only the epoch-armed V3 gate closes this"
    );
}

// ---------------------------------------------------------------------------
// #1230 Part A — the structural fix (V3, epoch-armed gate)
// ---------------------------------------------------------------------------

const EPOCH_A: u64 = 0x1111_2222_3333_4444;
const EPOCH_B: u64 = 0x5555_6666_7777_8888;

fn v3_payload(epoch: u64) -> RosBoundCommandPayloadV3 {
    RosBoundCommandPayloadV3 {
        bound: payload(),
        consumer_epoch: epoch,
    }
}

/// A consumer process with a boot instant AND a per-boot epoch, built the way
/// the deployed consumer is: epoch-armed.
fn epoch_consumer(boot_wall_ms: u64, epoch: u64) -> RosBoundCommandGate {
    RosBoundCommandGate::new_epoch_bound(
        key().verifying_key(),
        PROFILE,
        MAXIMUM_LIFETIME_MS,
        boot_wall_ms,
        NonZeroU64::new(epoch).unwrap(),
    )
}

/// THE FLIP of the former expected-but-undesired pin: with the boot epoch in
/// the signed payload, a backward clock step across the restart no longer
/// re-opens the window. The restarted process drew a new epoch, so the
/// pre-restart token is refused STRUCTURALLY — the clock is never consulted.
#[test]
fn a_backward_clock_step_across_restart_no_longer_reopens_the_window() {
    let p = v3_payload(EPOCH_A); // minted at 10_000 for epoch A
    let token = issue_ros_bound_command_v3_release(&p, &key());

    // Epoch A releases it normally.
    epoch_consumer(9_000, EPOCH_A)
        .release_v3(&p.encode(), Some(&token), 10_050)
        .expect("released normally under epoch A");

    // Restart with the clock stepped back (boot recorded at 9_990, BEFORE the
    // mint — the case that defeats Part B) and a new epoch B.
    let mut after = epoch_consumer(9_990, EPOCH_B);
    assert_eq!(
        after.release_v3(&p.encode(), Some(&token), 10_050),
        Err(RosBoundCommandRefusal::TokenEpochMismatch {
            presented_epoch: EPOCH_A,
            consumer_epoch: EPOCH_B,
        }),
        "a restart is a new trust epoch: pre-restart tokens are refused by \
         epoch identity, whatever the clock did"
    );
}

/// Acceptance: refused REGARDLESS of remaining lifetime, with the distinct
/// epoch code (not Expired, not TokenPredatesBoot) — even with a normal clock.
#[test]
fn a_pre_restart_v3_token_is_refused_by_epoch_regardless_of_lifetime() {
    let p = v3_payload(EPOCH_A);
    let token = issue_ros_bound_command_v3_release(&p, &key());
    let mut after = epoch_consumer(9_000, EPOCH_B); // boot fence would admit it
    assert!(matches!(
        after.release_v3(&p.encode(), Some(&token), p.bound.issued_at_ms + 1),
        Err(RosBoundCommandRefusal::TokenEpochMismatch { .. })
    ));
}

/// The downgrade path is closed: an epoch-armed consumer refuses an
/// epoch-less V2 token outright, so a pre-restart V2 token cannot be replayed
/// around the binding — even under the clock step that blinds Part B.
#[test]
fn an_epoch_armed_consumer_refuses_a_v2_downgrade() {
    let p = payload();
    let token = issue_ros_bound_command_release(&p, &key());
    let mut after = epoch_consumer(9_990, EPOCH_B);
    assert_eq!(
        after.release(&p.encode(), Some(&token), 10_050),
        Err(RosBoundCommandRefusal::EpochBindingRequired)
    );
}

/// No bootstrap deadlock: the first token minted for the NEW epoch is
/// admitted on the first post-restart cycle, and the epoch then enforces its
/// watermarks normally.
#[test]
fn the_first_token_for_the_new_epoch_is_admitted_and_then_enforced() {
    let mut consumer = epoch_consumer(10_055, EPOCH_B);

    let mut fresh = v3_payload(EPOCH_B);
    fresh.bound.sequence = 500;
    fresh.bound.nonce = 90_000;
    fresh.bound.issued_at_ms = 50_000;
    fresh.bound.expires_at_ms = 50_000 + MAXIMUM_LIFETIME_MS;
    let token = issue_ros_bound_command_v3_release(&fresh, &key());

    consumer
        .release_v3(&fresh.encode(), Some(&token), 50_050)
        .expect("the new epoch's first token is accepted — no deadlock");
    assert!(matches!(
        consumer.release_v3(&fresh.encode(), Some(&token), 50_060),
        Err(RosBoundCommandRefusal::SequenceNotAdvanced { .. })
    ));
}
