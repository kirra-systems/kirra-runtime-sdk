# R2 Control Protocol (R2CP) v1

> **Specification status:** framing/CRC/sequence core is implemented and
> host-tested. The link-layer MAC seam (`encode_authenticated` /
> `decode_authenticated`, AUTH_TAG flag) is implemented with a reference
> portable HMAC-SHA-256 (see `protocol/include/r2/protocol/mac.hpp`); a
> reviewed, target-benchmarked library is a named phase gate before hardware
> deployment. The Snapper images also implement §Session, and the driving image
> implements MOTION_COMMAND, COMMAND_ACK, ROBOT_STATE and IMU. The rest is design
> requirement, not shipped MCU capability.

## Scope

R2CP is the bounded point-to-point protocol between the Linux hardware bridge
and the MCU. It is independent of ROS, DDS and the Yahboom legacy protocol.
UART is the first carrier; CAN-FD may carry the same logical messages later.

## Carrier

- UART candidate: 8-N-1, DMA RX/TX, initially ≥921600 baud; target validation is
  required before claiming the latency target.
- Frame: COBS-encoded canonical bytes followed by `0x00`.
- Maximum decoded frame: 216 bytes; maximum payload: 192 bytes.
- Multi-byte integers: little-endian; IEEE-754 binary32 is allowed only in
  specified payload fields and must be finite.
- CRC: CRC32C Castagnoli over header + payload.
- Queueing: commands use one latest-value slot; reliable management traffic uses
  a bounded four-entry window.

## Canonical header

| Offset | Size | Field |
|---:|---:|---|
| 0 | 2 | magic `0x3252` |
| 2 | 1 | protocol major |
| 3 | 1 | protocol minor |
| 4 | 1 | message type |
| 5 | 1 | flags |
| 6 | 2 | payload length |
| 8 | 4 | sequence |
| 12 | 8 | source monotonic time, µs |
| 20 | N | payload |
| 20+N | 4 | CRC32C |

The checked implementation is `protocol/src/wire.cpp`. COBS bounds
resynchronization to one delimiter. A malformed/oversize/CRC-invalid frame is
discarded without changing command freshness or sequence state.

## Flags

| Bit | Name | Meaning |
|---:|---|---|
| 0 | ACK_REQUIRED | Receiver must return command or management ACK |
| 1 | RESPONSE | Response to a request |
| 2 | AUTH_TAG | Payload ends with a 16-byte session authentication tag |
| 3 | FAULT_LATCHED | Sender has a latched fault |
| 4–7 | — | Must be zero in v1 |

CRC detects corruption; it does **not** authenticate. In production,
`MOTION_COMMAND`, configuration mutation, calibration and update messages require
`AUTH_TAG`. The tag is HMAC-SHA-256 truncated to 128 bits over the complete
canonical header and payload-before-tag under a per-device session key. Session
keys are derived from a provisioned device key and both hello nonces using
HKDF-SHA-256. Keys never traverse R2CP. Commands without a valid tag are not
liveness events. Crypto requires a reviewed library and on-target WCET tests;
the framing layer intentionally contains no home-grown crypto.

STM32F103 has no hardware TRNG. The SBC supplies a CSPRNG challenge; the MCU
must first transactionally advance a persistent boot counter, then derives its
unique nonce as `HMAC(device_key, "R2CP-MCU-NONCE" || boot_counter ||
sbc_nonce)`. Failure to read, advance and verify that counter prevents arming.
HELLO and CAPABILITIES are transcript-authenticated before either side accepts
capabilities. HKDF uses separate `R2CP-SBC-TO-MCU-V1` and
`R2CP-MCU-TO-SBC-V1` labels, and both sides exchange key-confirmation tags over
the full transcript. Nonce uniqueness, rather than MCU entropy, is required.

Link authentication is not Kirra authorization. The production target also
binds every motion payload to Kirra's exact enforced command: either the MCU
verifies the Kirra release token, or a dedicated Kirra signer emits an
authorization MAC under a per-device key unavailable to the bridge. Until that
path is target-benchmarked, ADR-0033's privileged Linux token-verifying consumer,
serial ACL and startup sentinel are the explicit interim trust boundary.

## Session (Snapper)

`protocol/include/r2/protocol/session.hpp` is normative; the hosts are
`crates/kirra-r2cp/src/secure.rs` and `bench/drive/host/drive_bench.py`. The
carrier is 115200 baud. Every frame carries `AUTH_TAG`.

| Step | Frame | Key | Payload |
|---|---|---|---|
| 1 | HELLO, sequence 1, SBC→MCU | device | §HELLO with a random nonce, majors 1–1, maximum frame 192 |
| 2 | CAPABILITIES, sequence 1, RESPONSE | device | `"SNPR"`, SBC nonce[16], MCU nonce[16], `boot:u32, attempt:u32, features:u32, version:u32`, image SHA-256[32] |
| 3 | HELLO, sequence 2, SBC→MCU | session | `"HFIN"`, transcript[32] |
| 4 | CAPABILITIES, sequence 2, RESPONSE | session | `"MFIN"`, transcript[32] |

- MCU nonce: the first 16 bytes of HMAC(device key, `"R2CP-SNPR-MCU-NONCE" ||
  boot || attempt || SBC nonce`). A boot number is used once; without a new one the
  board does not answer.
- Session keys: HKDF-SHA-256 with the device key as input and both nonces as salt,
  one label for each direction.
- Transcript: SHA-256 over frames 1 and 2 as sent, delimiters included.
- `features` bits 0 and 1 mean the image runs timed motor and servo pulses (the
  bench image). The driving image reports 0.

A new authentic HELLO stops the robot and ends the running session. After step 4
each direction's sequence starts at 3 and must increase with every frame; the
receiver refuses anything else (`replay` in the MCU's answer).

**No session, no commands.** While no session is open the board discards every frame
except a HELLO, without an answer. A session's keys are erased when it ends, and
ending it also drops the last command and disarms the board.

**Command age.** `source_time_us` of a command is the board's own clock, as the host
estimates it: the time in the latest board frame plus the host time since that frame
arrived. The board answers `stale` to a command from its future, or one older than
the smaller of `valid_for_us` and its command timeout (ARM and ACTIVATE: one second). The estimate must therefore never run ahead. A frame can only arrive late,
and the host subtracts 2% of the time since the frame because the board's oscillator
is off by up to 1%. DISARM is never stale. A command that is sent again keeps the time
it was first made, so the board judges its real age.

**Arming order.** ARM, then a HOLD_ZERO command, then ACTIVATE. The board answers a
motion command `disarmed` while it is not active. It keeps the command only as proof
that commands are arriving.

## Message catalogue

| ID | Name | Direction | Reliability |
|---:|---|---|---|
| `0x01` | HELLO | either | retry |
| `0x02` | CAPABILITIES | MCU→SBC | response |
| `0x03/04` | TIME_SYNC_REQUEST/RESPONSE | SBC↔MCU | correlated |
| `0x10` | MOTION_COMMAND | SBC→MCU | latest-value + ACK |
| `0x11` | COMMAND_ACK | MCU→SBC | best effort |
| `0x12` | ARM | SBC→MCU | authenticated request/response |
| `0x13` | ACTIVATE | SBC→MCU | authenticated request/response |
| `0x14` | DISARM | SBC→MCU | authenticated request/response |
| `0x15` | ACKNOWLEDGE_FAULT | SBC→MCU | authenticated clear request |
| `0x20` | ROBOT_STATE | MCU→SBC | best effort |
| `0x21` | ODOMETRY | MCU→SBC | best effort |
| `0x22` | IMU | MCU→SBC | best effort |
| `0x23` | BATTERY | MCU→SBC | best effort |
| `0x24` | DIAGNOSTICS | MCU→SBC | best effort |
| `0x25` | FAULT_EVENT | MCU→SBC | retry until acknowledged |
| `0x30/31` | CONFIG_GET/SET | either | request/response |
| `0x32` | CALIBRATION | SBC→MCU | transactional |
| `0x40` | ENTER_BOOTLOADER | SBC→MCU | authenticated, standby only |
| `0x41` | FIRMWARE_BLOCK | SBC→bootloader | selective ACK |
| `0x42` | FIRMWARE_COMMIT | SBC→bootloader | authenticated |

Unknown IDs, reserved flag bits or unsupported mandatory capabilities are
rejected explicitly. Major mismatch prevents arming. Minor mismatch is allowed
only through advertised capabilities.

## Core payloads

All command values are SI units and finite.

### HELLO

`nonce[16], implementation_id:u32, firmware_semver:u32, minimum_major:u8,
maximum_major:u8, maximum_frame:u16`.

### CAPABILITIES

Fixed bitset plus board revision, MCU ID, IMU type, carrier baud, control rate,
encoder snapshot rate, telemetry rates, active configuration generation,
bootloader version and feature limits. Capability discovery reports facts; it
does not relax a required Linux deployment profile.

### MOTION_COMMAND

`command_id:u32, valid_for_us:u32, velocity_mps:f32, curvature_per_m:f32,
acceleration_limit_mps2:f32, jerk_limit_mps3:f32, mode:u8, reserved[3],
auth_tag[16]`.

`valid_for_us` is bounded to 20–1000 ms by configuration. MCU reception time and
source-time mapping both must show freshness. `mode` is STOP, TRACK or HOLD_ZERO;
there is no raw PWM or servo-pulse command in normal operation.
The lowest speed driven is 0.05 m/s; a TRACK command below that is a stop.
Command acceleration and jerk may only tighten the calibrated MCU envelope:
`effective = min(valid_positive_command_limit, calibrated_hard_limit)`. They
can never raise a hard limit.

- Zero means the calibrated limit. A negative limit, or one gentler than 0.1 m/s² or
  1.0 m/s³, is `invalid`: with less, a dead wheel encoder could go unnoticed.
- The acceleration limit applies to speeding up and slowing down of a TRACK command,
  also to a TRACK of zero speed. STOP, HOLD_ZERO, DISARM, a timeout and the end of a
  session always slow down at the calibrated deceleration.
- The jerk limit applies while acceleration builds up. Easing off uses the calibrated
  jerk, so a gentle command does not keep speeding up after it asks for less.

ARM, ACTIVATE, DISARM and ACKNOWLEDGE_FAULT carry a session epoch, request ID and
authorization tag. They invoke only legal local state transitions; DISARM from
Active requests controlled stop rather than jumping to Standby. A self-test or
configuration fault requires reboot and successful POST, not a remote clear.
ACKNOWLEDGE_FAULT only requests a clear; a separately wired local
acknowledgement input must also be observed by the MCU. A network packet is
never itself physical acknowledgement.

### COMMAND_ACK

`command_id:u32, received_sequence:u32, applied_at_us:u64, result:u16,
safety_state:u8, reserved:u8, active_faults:u64` — 28 bytes, little-endian,
at these offsets:

| off | size | field |
|-----|------|-------|
| 0 | 4 | `command_id` — echoes the sender's correlation id; `0` when the frame carried no parseable one |
| 4 | 4 | `received_sequence` — the frame sequence being acknowledged; `0` for an UNSOLICITED ack (a watchdog stop answers no frame) |
| 8 | 8 | `applied_at_us` — MCU monotonic time |
| 16 | 2 | `result` (see below) |
| 18 | 1 | `safety_state` |
| 19 | 1 | `reserved` — MUST be zero in v1 |
| 20 | 8 | `active_faults` — `r2::safety::Fault` bitset |

ACK proves protocol handling, not physical movement.

#### `result` values (normative)

| value | name | meaning |
|-------|------|---------|
| 0 | `accepted` | the command was well-formed, in-sequence, fresh and admissible in the current state |
| 1 | `clamped` | honoured, but tightened against the calibrated envelope |
| 2 | `stale` | the command was older than its own `valid_for_us` |
| 3 | `replay` | `sequence <= last_accepted` (equal included) |
| 4 | `unauthenticated` | required `AUTH_TAG` absent or its MAC did not verify |
| 5 | `invalid` | the payload did not parse, or the type is not accepted here |
| 6 | `disarmed` | well-formed, but motion is not honoured in the current state |
| 7 | `faulted` | refused because a fault is latched |

Values 8–65535 are UNASSIGNED. A decoder MUST reject an unrecognised value
rather than coerce it: a `result` the receiver does not understand is not
evidence that a command succeeded, and mapping it to the nearest known code
would turn "I do not know what happened" into "accepted".

`clamped` is the one result that reports a command was **honoured in modified
form**. A sender must treat it as success-with-derate, never as refusal —
`effective = min(commanded, calibrated_hard_limit)` per §MOTION_COMMAND, so a
clamp means the MCU's envelope was tighter, not that the command was wrong.

#### `safety_state` values (normative)

The `r2::safety::SafetyState` discriminants verbatim: `boot`=0, `self_test`=1,
`standby`=2, `armed`=3, `active`=4, `controlled_stop`=5, `fault_latched`=6,
`firmware_update`=7. Values 8–255 are UNASSIGNED and MUST be rejected.

These are deliberately NOT renumbered to start at the states a running MCU can
report: a decoder that shares the enum's discriminants can be checked against
the header, and one that invented its own numbering could not.

#### Conformance

`protocol/src/command_ack.cpp` is the normative implementation, and the host
bridge's `kirra_r2cp::command_ack` is differentially tested against it over the
same bytes (`crates/kirra-r2cp/tests/differential_vs_wire_cpp.rs`). The two must
agree on encoded bytes AND on the rejection verdict for every malformed input;
a disagreement is a bug in the host, not a dialect.

### ROBOT_STATE / ODOMETRY

ROBOT_STATE layout 1, 32 bytes, little-endian. The driving image sends it every
100 ms during a session; `source_time_us` is the board clock.

| off | type | field |
|---:|---|---|
| 0 | u8 | layout, 1. A decoder MUST refuse any other value |
| 1 | u8 | `safety_state` (§COMMAND_ACK) |
| 2 | u16 | flags. Bit 0: this image cannot move the motors or steering |
| 4 | u32 | active faults, the low half of `r2::safety::Fault` |
| 8 | u32 | latched faults |
| 12 | i32 | left wheel count |
| 16 | i32 | right wheel count |
| 20 | i16 | left wheel speed, mm/s; −32768 is unknown |
| 22 | i16 | right wheel speed, mm/s; −32768 is unknown |
| 24 | u16 | battery, mV; 65535 is no reading |
| 26 | i16 | requested steering angle, mrad; −32768 is unknown. It is not measured |
| 28 | u16 | age of the last accepted command, ms; 65535 is none |
| 30 | u16 | reserved, 0 |

Odometry carries x/y/yaw, longitudinal
speed, yaw rate and upper-triangular 3×3 covariance (six binary32 fields), all
timestamped at acquisition/integration rather than transmission.

### IMU

IMU layout 1, 32 bytes, little-endian. The driving image sends it every 20 ms
during a session; `source_time_us` is the board clock. Axes are the sensor's own;
the mounting on the R2 is not measured yet.

| off | type | field |
|---:|---|---|
| 0 | u8 | layout, 1. A decoder MUST refuse any other value |
| 1 | u8 | bit 0: the reading is valid. If clear, there is no reading |
| 2 | u16 | reserved, 0 |
| 4 | 3 × binary32 | acceleration x, y, z in m/s², gravity included |
| 16 | 3 × binary32 | rotation x, y, z in rad/s |
| 28 | binary32 | sensor temperature, °C |

### BATTERY / DIAGNOSTICS

Battery carries voltage and only
reports current/temperature when hardware capabilities prove those channels.
Diagnostics carries reset cause, CPU/stack high-water, loop histogram, deadline
misses, frame errors/gaps, sensor health and persistent-event cursor.

### CONFIGURATION / CALIBRATION

GET names a schema and field group. SET carries expected generation, a complete
replacement record and authentication tag; partial updates are rejected. The MCU
validates ranges, writes the inactive flash slot, reads it back and atomically
selects the newest valid generation. Calibration profiles are records, not
arbitrary code. Motion remains disarmed when `calibrated=false`.

## Sequencing, loss and retransmission

Each direction has an independent wrapping 32-bit sequence. A candidate advances
when modulo subtraction is nonzero and within the negotiated maximum jump.
Duplicates/replays never update freshness. Gaps increment diagnostics.

Motion commands are never retransmitted by the MCU and never queued. The SBC
sends a new command at 100–250 Hz and treats missing ACKs as health degradation.
The MCU enters controlled stop at its local deadline regardless of ACK traffic.

Configuration, fault log and firmware transfer use request IDs, bounded
retries, idempotent blocks and selective ACK bitmaps. No retry can block the
1 kHz control task.

## Time synchronization

Four timestamps implement an NTP-like exchange:

```text
SBC t1 ─ request ─> MCU records t2
SBC t4 <─ response(t1,t2,t3) ─ MCU t3
```

Linux fits offset and drift using minimum-delay samples. MCU time is a 64-bit
monotonic microsecond counter and is never stepped. UTC/PTP time is metadata on
Linux; safety deadlines use MCU monotonic time only. Offset uncertainty is
published and inflates odometry timestamp covariance.

## Version negotiation and startup

1. physical outputs disabled and a new random/authenticated session epoch;
2. MCU completes POST and loads a valid configuration;
3. HELLO nonces and capabilities exchanged;
4. protocol major, deployment profile and authentication established;
5. time-sync uncertainty reaches threshold;
6. Linux requests arm; MCU requires local safety preconditions;
7. first fresh STOP/HOLD_ZERO command establishes sequence;
8. explicit activation permits TRACK.

Any application restart returns to Boot/SelfTest, not Standby, and invalidates
the session. A transport reconnect cannot replay a pre-restart command into
motion. Bootloader mode establishes a separate nonce/epoch and accepts only the
update message subset under the update authorization key.

## Fuzz and fault-injection obligations

The decoder must be fuzzed over arbitrary byte streams and checked for bounded
runtime, no out-of-bounds access and delimiter recovery. Integration tests inject
bit flips, truncation, overlength, zero runs, duplicate/wrapped/jumped sequences,
stale timestamps, bad tags, ACK loss, DMA splits and floods. Only valid fresh
authenticated commands may refresh liveness.
