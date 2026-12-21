#!/usr/bin/env python3
"""Mutation tests for ci/check_abi_mirrors.py.

A drift gate that has only ever been pointed at an in-sync tree has only ever
said "OK", and a false NEGATIVE looks exactly like success. Every case here
takes the REAL sources, injects one realistic drift into one side, and asserts
the gate reports it (or refuses to evaluate, for a definition that moved out of
reach). The unmutated tree must be clean.

Run: python3 ci/test_abi_mirrors.py
"""

from __future__ import annotations

import copy
import importlib.util
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent


def load_gate():
    path = REPO / "ci" / "check_abi_mirrors.py"
    spec = importlib.util.spec_from_file_location("abi_mirror_gate", path)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


gate = load_gate()


def sub(text: str, old: str, new: str) -> str:
    """Replace exactly one occurrence, so a fixture that stops matching the
    real file fails the test instead of silently mutating nothing."""
    n = text.count(old)
    if n != 1:
        raise AssertionError(f"fixture anchor found {n} times (want 1): {old!r}")
    return text.replace(old, new)


def mutate(sources, key, old, new, subkey=None, index=None):
    s = copy.deepcopy(sources)
    if subkey is not None:
        s[key][subkey] = sub(s[key][subkey], old, new)
    elif index is not None:
        hits = [i for i, t in enumerate(s[key]) if old in t]
        if len(hits) != 1:
            raise AssertionError(f"fixture anchor in {len(hits)} files: {old!r}")
        s[key][hits[0]] = sub(s[key][hits[0]], old, new)
    else:
        s[key] = sub(s[key], old, new)
    return s


# (description, mutation args, substring expected in some reported error)
CASES = [
    # --- C header vs src/ffi.rs ---------------------------------------------
    ("renumbered verdict code in the header",
     ("header", "#define KIRRA_VERDICT_SHADOW_HOLD             7", "#define KIRRA_VERDICT_SHADOW_HOLD             8"),
     "KIRRA_VERDICT_SHADOW_HOLD = 8"),
    ("verdict code dropped from the header",
     ("header", "#define KIRRA_VERDICT_LOCK_POISONED           9", ""),
     "missing #define KIRRA_VERDICT_LOCK_POISONED"),
    ("new Rust verdict code never added to the header",
     ("ffi_rs", "pub const KIRRA_VERDICT_LOCK_POISONED: i32 = 9;",
      "pub const KIRRA_VERDICT_LOCK_POISONED: i32 = 9;\npub const KIRRA_VERDICT_NEW_THING: i32 = 10;"),
     "missing #define KIRRA_VERDICT_NEW_THING"),
    ("release code sign flipped in Rust",
     ("ffi_rs", "pub const KIRRA_RELEASE_BAD_ARGS: i32 = -1;", "pub const KIRRA_RELEASE_BAD_ARGS: i32 = 3;"),
     "KIRRA_RELEASE_BAD_ARGS = -1"),
    ("header struct fields reordered",
     ("header",
      "    double sanitized_value; /* what to actuate — ALWAYS finite, inside envelope */\n"
      "    int32_t code;           /* one of the KIRRA_VERDICT_* codes                 */",
      "    int32_t code;\n    double sanitized_value;"),
     "struct KirraVerdict"),
    ("header struct field resized",
     ("header", "    double fallback_linear_velocity_mps;", "    float fallback_linear_velocity_mps;"),
     "struct KirraEnvelope"),
    ("prototype return type drifted",
     ("header", "int32_t kirra_posture(void);", "uint32_t kirra_posture(void);"),
     "kirra_posture() returns"),
    ("prototype lost a parameter",
     ("header", "int kirra_reset_state(const uint8_t *token_ptr, size_t token_len);",
      "int kirra_reset_state(const uint8_t *token_ptr);"),
     "kirra_reset_state() params"),
    ("new Rust export missing from the header",
     ("ffi_rs", "pub extern \"C\" fn kirra_posture() -> i32 {",
      "pub extern \"C\" fn kirra_new_api(x: f64) -> f64 { x }\n#[no_mangle]\npub extern \"C\" fn kirra_posture() -> i32 {"),
     "exports kirra_new_api()"),
    # --- robot/kirra_ffi.py vs kirra-consumer-ffi ---------------------------
    ("V2 refusal code renumbered in Python",
     ("py", '    113: "EPOCH_BINDING_REQUIRED",', '    114: "EPOCH_BINDING_REQUIRED",'),
     "BOUND_REFUSAL_NAMES lacks 113"),
    ("V2 refusal renamed in Python",
     ("py", '    112: "TOKEN_EPOCH_MISMATCH",', '    112: "EPOCH_MISMATCH",'),
     "BOUND_REFUSAL_NAMES[112]"),
    ("new Rust refusal code never mirrored",
     ("consumer_rs", "const BOUND_REF_EPOCH_BINDING_REQUIRED: i32 = 113;",
      "const BOUND_REF_EPOCH_BINDING_REQUIRED: i32 = 113;\nconst BOUND_REF_NEW_THING: i32 = 114;"),
     "lacks 114"),
    ("V1 refusal code drifted in Rust",
     ("consumer_rs", "const REF_STALE: i32 = 4;", "const REF_STALE: i32 = 6;"),
     "REFUSAL_NAMES"),
    ("wire length drifted in Python",
     ("py", "BOUND_PAYLOAD_LEN = 176\n", "BOUND_PAYLOAD_LEN = 172\n"),
     "BOUND_PAYLOAD_LEN = 172"),
    ("wire length drifted at its Rust root (resolved through two crates)",
     ("release_token", "pub const ROS_BOUND_COMMAND_PAYLOAD_LEN: usize = 176;",
      "pub const ROS_BOUND_COMMAND_PAYLOAD_LEN: usize = 180;", None, True),
     "KIRRA_BOUND_V3_PAYLOAD_LEN = 188"),
    ("ctypes field resized",
     ("py", '        ("perception_frame_superseded", ctypes.c_uint64),\n'
            '        ("consecutive_signature_invalid", ctypes.c_uint32),',
      '        ("perception_frame_superseded", ctypes.c_uint64),\n'
      '        ("consecutive_signature_invalid", ctypes.c_uint64),'),
     "class KirraBoundHealth"),
    ("ctypes fields reordered",
     ("py", '        ("token_epoch_mismatch", ctypes.c_uint64),\n        ("epoch_binding_required", ctypes.c_uint64),',
      '        ("epoch_binding_required", ctypes.c_uint64),\n        ("token_epoch_mismatch", ctypes.c_uint64),'),
     "class KirraBoundEpochHealth"),
    ("Rust repr(C) field added without a ctypes mirror",
     ("consumer_rs", "    pub tracker_generation: u64,\n", "    pub tracker_generation: u64,\n    pub extra: u32,\n"),
     "class KirraBoundFrameResult"),
    ("argtypes lost a parameter",
     ("py", "    lib.kirra_consumer_on_tick.argtypes = [\n        ctypes.c_void_p,\n        ctypes.c_uint64,\n",
      "    lib.kirra_consumer_on_tick.argtypes = [\n        ctypes.c_void_p,\n"),
     "lib.kirra_consumer_on_tick.argtypes"),
    ("argtypes pointer to the wrong struct",
     ("py", "        ctypes.POINTER(KirraBoundEpochHealth),", "        ctypes.POINTER(KirraBoundHealth),"),
     "lib.kirra_bound_consumer_epoch_health.argtypes"),
    ("restype narrowed",
     ("py", "lib.kirra_bound_consumer_epoch.restype = ctypes.c_uint64",
      "lib.kirra_bound_consumer_epoch.restype = ctypes.c_uint32"),
     "lib.kirra_bound_consumer_epoch.restype"),
    ("new consumer export never bound in Python",
     ("consumer_rs", "pub extern \"C\" fn kirra_consumer_alarm_explanation() -> *const c_char {",
      "pub extern \"C\" fn kirra_consumer_new_api() -> u32 { 0 }\n"
      "pub extern \"C\" fn kirra_consumer_alarm_explanation() -> *const c_char {"),
     "no ctypes binding for"),
    # --- console/lib/api/types.ts vs the verifier serde shapes --------------
    ("console posture union lost a variant",
     ("ts", "export type FleetPostureState = 'Nominal' | 'Degraded' | 'LockedOut'",
      "export type FleetPostureState = 'Nominal' | 'Degraded' | 'Lockedout'"),
     "lacks 'LockedOut'"),
    ("Rust FleetPosture gained a variant",
     ("rust", "    Nominal,\n    Degraded,\n    LockedOut,\n}", "    Nominal,\n    Degraded,\n    Shadow,\n    LockedOut,\n}",
      "crates/kirra-core/src/lib.rs"),
     "lacks 'Shadow'"),
    ("console trust union renamed the newtype variant",
     ("ts", "| { Untrusted: string }", "| { Distrusted: string }"),
     "lacks { Untrusted"),
    ("console FleetNodePosture lost a field",
     ("ts", "  propagated_status: FleetPostureState\n  blocked_by: string[]\n}",
      "  propagated_status: FleetPostureState\n}"),
     "FleetNodePosture lacks always-serialized field blocked_by"),
    ("Rust PostureStreamEvent gained an always-serialized field",
     ("rust", "    pub emitted_at_ms: u64,\n    pub posture: Option<FleetNodePosture>,",
      "    pub emitted_at_ms: u64,\n    pub severity: u8,\n    pub posture: Option<FleetNodePosture>,",
      "src/verifier.rs"),
     "PostureStreamEvent lacks always-serialized field severity"),
    ("console runtime mode typo",
     ("ts", "mode: 'Active' | 'PassiveStandby'", "mode: 'Active' | 'Passive'"),
     "lacks 'PassiveStandby'"),
]

# Definitions moved out of the gate's reach must make it refuse, not pass.
UNREACHABLE = [
    ("Rust enum renamed", ("rust", "pub enum FleetPosture {", "pub enum FleetPostureKind {",
                           "crates/kirra-core/src/lib.rs")),
    ("Python refusal dict renamed", ("py", "BOUND_REFUSAL_NAMES = {", "V2_REFUSAL_NAMES = {")),
    ("serde rename on a mirrored enum",
     ("rust", "pub enum VerifierOperationMode {",
      "#[serde(rename_all = \"snake_case\")]\npub enum VerifierOperationMode {", "src/verifier.rs")),
]


def apply(sources, args):
    key, old, new, *rest = args
    subkey = rest[0] if rest else None
    by_index = len(rest) > 1 and rest[1]
    if by_index:
        return mutate(sources, key, old, new, index=True)
    return mutate(sources, key, old, new, subkey=subkey)


def main() -> int:
    sources = gate.load_sources()
    failures = []

    clean = gate.run_all(sources)
    if clean:
        failures.append(f"real tree is not clean: {clean}")

    for desc, args, expect in CASES:
        try:
            errs = gate.run_all(apply(sources, args))
        except gate.GateError as e:
            failures.append(f"{desc}: gate refused instead of reporting drift ({e})")
            continue
        except AssertionError as e:
            failures.append(f"{desc}: {e}")
            continue
        if not any(expect in e for e in errs):
            failures.append(f"{desc}: expected an error containing {expect!r}, got {errs}")

    for desc, args in UNREACHABLE:
        try:
            errs = gate.run_all(apply(sources, args))
        except gate.GateError:
            continue
        except AssertionError as e:
            failures.append(f"{desc}: {e}")
            continue
        failures.append(f"{desc}: gate did not refuse (errors: {errs})")

    total = 1 + len(CASES) + len(UNREACHABLE)
    if failures:
        print(f"test_abi_mirrors: {len(failures)} of {total} cases FAILED")
        for f in failures:
            print(f"  - {f}")
        return 1
    print(f"test_abi_mirrors: all {total} cases pass (clean tree + {len(CASES)} drifts + {len(UNREACHABLE)} refusals)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
