#!/usr/bin/env python3
"""
Pure response -> decision logic for the Kirra cmd_vel interceptor.

No ROS / rclpy dependency — mirrors the pure-transform / ROS-shim split used in
the parko sensor mappings, so the fail-closed decision is unit-testable without
booting ROS.

CONTRACT: a 200 from the gateway is REQUIRED to carry the canonical enforcement
keys (`action`, `enforced_linear_velocity_mps`, `enforced_steering_angle_deg`)
with FINITE enforced values. Anything else — a non-200 status, a malformed or
missing key, or a non-finite enforced value — is a FAULT and yields `Stop`.

There is deliberately NO fallback to the original (unclamped) command: a 200
that does not carry a valid enforced command stops the robot rather than
forwarding the original. Forwarding the original would be the exact fail-OPEN
this interceptor exists to prevent (it would push the un-clamped command to the
motors), so it is removed entirely.
"""

import math
from collections import namedtuple

# Forward the ENFORCED command to the motors.
Forward = namedtuple("Forward", ["action", "enforced_v", "enforced_s"])
# Stop the robot (fail-closed); `reason` is a short tag for logging/monitoring.
Stop = namedtuple("Stop", ["reason"])


def _is_finite_number(x):
    """True only for a real, finite int/float.

    Rejects None, bool (an int subclass but not a measurement), non-numeric
    types (e.g. a JSON string), NaN, and +/-Inf — none of which may ever be
    turned into a motor command.
    """
    if isinstance(x, bool):
        return False
    if not isinstance(x, (int, float)):
        return False
    return math.isfinite(x)


def decide_enforcement(status_code, parsed, proposed=None):
    """Map an HTTP (status_code, parsed-body) pair to a fail-closed decision.

    Returns `Forward(action, enforced_v, enforced_s)` ONLY for a valid 200 that
    carries the canonical enforcement keys with finite enforced values; returns
    `Stop(reason)` for every other case.

    `proposed` is accepted for signature/compat but intentionally UNUSED: the
    original-command fallback has been removed (see module docstring).
    """
    del proposed  # explicitly unused — no fallback to the original command

    if status_code != 200:
        if status_code in (403, 503):
            return Stop("POSTURE_BLOCKED_HTTP_{}".format(status_code))
        return Stop("HTTP_{}".format(status_code))

    if not isinstance(parsed, dict):
        return Stop("MALFORMED_200_NOT_JSON_OBJECT")

    action = parsed.get("action")
    enforced_v = parsed.get("enforced_linear_velocity_mps")
    enforced_s = parsed.get("enforced_steering_angle_deg")

    # All three canonical keys are REQUIRED on a 200.
    if action is None or enforced_v is None or enforced_s is None:
        return Stop("MALFORMED_200_MISSING_CANONICAL_KEYS")

    # Never build a Twist from a non-finite / non-numeric enforced value.
    if not _is_finite_number(enforced_v) or not _is_finite_number(enforced_s):
        return Stop("MALFORMED_200_NONFINITE_ENFORCED_VALUE")

    return Forward(str(action), float(enforced_v), float(enforced_s))


# ---------------------------------------------------------------------------
# Track-A A3 — single wheelbase source
# ---------------------------------------------------------------------------

# Absolute tolerance for the wheelbase cross-check (meters). The two values are
# the SAME physical constant carried through config and one JSON float
# round-trip, so any real difference is a config error, not noise; 1e-6 m
# (a micrometer) admits float serialization jitter and nothing else.
WHEELBASE_TOLERANCE_M = 1e-6


def wheelbase_consistent(param_m, reported_m):
    """True iff the interceptor's configured wheelbase matches the wheelbase the
    verifier reports it used for the steering→angular conversion (the active
    class contract's wheelbase — the same L the P6 lateral-accel check runs
    against).

    FAIL-CLOSED shape: a missing/non-finite/non-numeric REPORTED value returns
    False (a verifier that mints releases but cannot say which wheelbase it
    used is a fault, not a pass). The caller latches a permanent stop on False:
    a mismatch means executed yaw = commanded yaw × (param/reported) — what
    Kirra approved is not what the motors would do.
    """
    if not _is_finite_number(param_m) or not _is_finite_number(reported_m):
        return False
    return abs(float(param_m) - float(reported_m)) <= WHEELBASE_TOLERANCE_M


# ---------------------------------------------------------------------------
# Live-loop relay — gateway `release` object -> /kirra/release wire frame
# ---------------------------------------------------------------------------

# ADR-0033 wire shape, epoch-bound V3 (#1230 Part A): payload(184) ||
# token(96) = one 280-byte governed frame. The payload is
# `RosBoundCommandPayloadV3::encode`
# (crates/kirra-release-token/src/ros_bound_command.rs) — the evidence-bound V2
# image (the enforced twist PLUS the perception/profile/proposal identity it
# was authored against) followed by the motor consumer's per-boot epoch; the
# token is digest(32) || signature(64) over exactly those bytes.
#
# Neither the 32-byte V1 `RosTwistPayload` nor the 176-byte V2 payload is
# accepted here. V1 carries no evidence binding; V2 carries no consumer epoch,
# so a V2 token minted before a consumer restart would stay usable after it.
# The epoch-armed consumer refuses both anyway; this relay refuses to even
# offer them, so a stale verifier or a request that lost its epoch cannot put
# a downgraded frame on the wire.
RELEASE_PAYLOAD_LEN = 184
RELEASE_TOKEN_LEN = 96

_U64_MAX = (1 << 64) - 1


def valid_consumer_epoch(value):
    """The consumer's published boot epoch as a plain int, or None.

    #1230 Part A. The interceptor relays this value to the verifier, which
    signs it into the V3 release. Fail-closed: anything other than an int in
    1..2**64-1 (bool refused — `True` is an int subclass) is None, and the
    caller then makes no request at all. This is CARRIAGE, not trust: a wrong
    epoch can only make the consumer refuse, because the consumer compares
    against the epoch it holds in memory, never one it received.
    """
    if isinstance(value, bool) or not isinstance(value, int):
        return None
    if value <= 0 or value > _U64_MAX:
        return None
    return value


def release_frame(release):
    """Build the 280-byte `payload(184) || token(96)` V3 wire frame from a
    gateway 200's `release` object, or return None when no valid frame exists.

    STRICT: `release` must be a dict whose `payload_hex` / `token_hex` are hex
    strings decoding to EXACTLY 184 and 96 bytes. Anything else -> None, and
    the relay publishes NOTHING — the verifying motor consumer then starves
    into its decel-to-zero, the same fail-closed outcome as a verifier with no
    signer provisioned. Never publish a "best effort" frame: the consumer's
    strict parser would discard a malformed one anyway, but a sliced/padded
    frame must not even be offered (review #901's oversized-token lesson).

    This is pure CARRIAGE: the bytes are relayed exactly as the verifier
    hex-encoded them. The trust path is the consumer's Ed25519 verify over
    exactly these bytes — this function never re-encodes floats, rebuilds the
    evidence identity, or otherwise reinterprets the payload.
    """
    if not isinstance(release, dict):
        return None
    payload_hex = release.get("payload_hex")
    token_hex = release.get("token_hex")
    if not isinstance(payload_hex, str) or not isinstance(token_hex, str):
        return None
    try:
        payload = bytes.fromhex(payload_hex)
        token = bytes.fromhex(token_hex)
    except ValueError:
        return None
    if len(payload) != RELEASE_PAYLOAD_LEN or len(token) != RELEASE_TOKEN_LEN:
        return None
    return payload + token
