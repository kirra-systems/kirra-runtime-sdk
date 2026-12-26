# Safety, diagnostics and production design

> **Design status:** portable state/configuration primitives are implemented.
> Electrical safety mechanisms, watchdogs, boot crypto, flash layout and every
> timing claim require target implementation and evidence.

## Safety state machine

```mermaid
stateDiagram-v2
    [*] --> Boot
    Boot --> SelfTest
    SelfTest --> Standby: POST + config valid
    SelfTest --> FaultLatched: failure
    Standby --> Armed: authenticated arm + local preconditions
    Armed --> Active: fresh HOLD_ZERO + explicit activate
    Active --> ControlledStop: timeout / recoverable fault
    ControlledStop --> Standby: speed zero; active fault remains non-armable
    Active --> FaultLatched: severe fault
    Armed --> FaultLatched: severe fault
    FaultLatched --> Standby: active cause absent + local acknowledgement clears recoverable latch
    FaultLatched --> Boot: POST/config fault + reset
    Standby --> FirmwareUpdate: authenticated request
    FirmwareUpdate --> Boot: verified image / reset
```

Only `Active` permits ordinary motion. `ControlledStop` grants authority only to
an internally generated bounded deceleration, remains there until measured
speed is below the calibrated stop threshold, then enters disabled Standby; it
never holds the last command. E-stop, runaway, overcurrent, overtemperature, encoder/steering
plausibility and missed control deadline disable immediately. Configuration and
updates require standby and disabled outputs.

## Control-loop orchestration

`r2::application::Application` (`firmware/include/r2/application/control_loop.hpp`)
wires the abstract HAL seams (`r2/hal/interfaces.hpp`) to the `SafetyManager`,
the `MotionController` and the authenticated R2CP decoder. It is portable and
device-agnostic — it holds only references to the pure-virtual peripheral
interfaces, so the same object runs against real silicon on the target and
against mock seams in the host tests. One `tick(dt_s)` is the whole per-cycle
pipeline:

1. Service the independent watchdog.
2. Drain the transport and run every inbound frame through
   `decode_authenticated`. A frame that fails the HMAC check is dropped (no
   positive trust); a structurally corrupt frame also degrades link health.
   Only surviving frames reach the state machine (`arm`/`activate`/`disarm`) or
   update the held motion command (`decode_motion_command`).
3. Sample the sensors and build `SafetyInputs`, including
   `configuration_valid = valid_configuration(cfg) && cfg.calibrated` and
   `command_fresh` from the held command's age against the calibrated
   `command_timeout_ms` (bounded further by the command's `valid_for_us`).
4. `evaluate(inputs)`.
5. Actuate, fail-closed: `bridge_must_be_disabled()` hard-cuts the H-bridge and
   servo before any drive decision; motion is issued only while
   `motion_permitted()` AND a fresh TRACK command is held; every other reachable
   state drives the body command to zero so the jerk-limited controller
   decelerates to rest under speed control, holding its steering angle until the
   ramp reaches zero. A hard cut lets the wheels coast. The steering angle maps to
   the servo pulse through the calibrated `servo_minimum/center/maximum_us` and
   `servo_left_is_shorter`.

Consequently an uncalibrated or invalid configuration raises
`configuration_invalid` and immobilizes the platform (arming is refused, the
bridge stays disabled), and a command reaches an actuator only after passing
both authentication and the safety gate.

Assumptions of use / deferred hardware seams for this portable slice: the
transport delivers one COBS-framed datagram per `read()`; `SafetyThresholds`
(battery/thermal/IMU limits, plausibility factors) are calibration-owned and
their `default_thresholds()` values are conservative placeholders, not a
production calibration; and there is not yet a steering-position feedback sensor,
so `steering_plausible` reports nominal until that seam is wired. `supply_stable` and
`watchdog_healthy` are true only when measured (see "Supply and watchdog" below).
ACKNOWLEDGE_FAULT is not honored from the network — a
packet is never physical acknowledgement.

The platform drives the loop through `run_cycle` (`r2/application/runner.hpp`),
which derives `dt` from the monotonic clock and ticks the `Application` once per
cycle; the loop and the idle between cycles are the platform's (a timer ISR or
superloop on the MCU). A genuine overrun is passed through as a large `dt` so the
control-deadline check catches the stall rather than the runner masking it.

Before the concrete STM32 drivers (#967) exist, the bring-up image boots the
`Application` against `SafeHal` (`r2/application/safe_hal.hpp`) — fail-closed HAL
seams (asserted e-stop, invalid battery/IMU samples, a silent transport, disabled
actuators). A driverless boot therefore lands directly in a latched-safe,
bridge-disabled state: the platform is immobilized until real, healthy peripherals
are wired in one seam at a time. This is asserted by the host tests.
`snapper_firmware` is the next stage: real sensors and link, still-locked actuators
(`drivers/README.md`).

## Fault policy

| Detection | Reaction | Latch / recovery |
|---|---|---|
| Physical E-stop | hardware cut + bridge disable | physical release and acknowledgement |
| Command timeout/auth failure | controlled decel, then disable | automatic to standby; explicit re-arm |
| Brownout/undervoltage | inhibit start or controlled stop | hysteretic automatic, log event |
| Overcurrent/overtemperature | immediate bridge disable | latched |
| Motor runaway | immediate bridge disable | latched |
| Encoder implausible | disable affected drive/all drive | latched |
| Steering implausible | immediate drive disable | latched |
| IMU invalid | inflate covariance; stop if required profile | recoverable with healthy streak |
| Deadline miss | immediate bridge disable | latched |
| Corrupt communication | discard; never refresh heartbeat | healthy authenticated streak |
| Invalid configuration | no arm | valid rollback/configuration |

Current, thermal and steering-feedback policies are capability-gated. If the
stock PCB lacks those sensors, production claims must say “not monitored” and a
board revision is required; firmware must not synthesize health.
`imu_sane` and `communication_healthy` at the safety-manager boundary are
already debounce/hysteresis-filtered monitor verdicts; their monitor services
own the documented healthy streaks. A single raw healthy sample is not passed
as recovery.

### Supply and watchdog

| | Measured on the YB-ERF01-V3.0 board | Not monitored |
|---|---|---|
| Supply | The MCU's 3.3 V supply, by its voltage detector at about 2.9 V. A dip between two cycles counts. Battery voltage, averaged over about 0.3 s. | The servo and 5 V supplies, the motor driver's own supply, any current, and battery dips shorter than the average. |
| Watchdog | Its settings read back, its oscillator runs, and it did not cause the last reset. The control deadline covers a late cycle. | Its counter, and whether it would really reset the board. On the bench it reset a hung program 5 of 5 times (`bench/watchdog/README.md`); a failed oscillator, and the motor drivers releasing under load, are not tested. |

Each failure latches `brownout` or `watchdog_precursor` until a reset. After a reset by
the watchdog the board therefore refuses to arm until someone presses RESET. A brownout
deep enough to reset the MCU looks like a normal power-up and is not reported.
The 2.9 V limit has not been tried on the board with the motors running.
The right-hand column is tracked, with a proposed hardware answer for each, in
`docs/safety/R2_RESIDUAL_RISK.md` §5.1.

### Momentary-fault latch policy

`SafetyManager::evaluate()` raises four faults momentarily (they clear as soon
as their input recovers) rather than latching on the first sample; this section
records why, and the consecutive-tick escalation that backstops three of them
(`SafetyManager::raise_persistent`, `kPersistentFaultLatchThreshold`).

| Fault | On the boundary going bad | Sustained (≥ `kPersistentFaultLatchThreshold` consecutive ticks) | Rationale |
|---|---|---|---|
| `command_timeout` | drives controlled-stop | **stays momentary — never latches** | The vehicle is already halted safely; a link that returns must let motion resume without a physical reset. |
| `battery_undervoltage` | active, controlled-stop | **escalates to latched** (acknowledgement-clearable) | A single sag under load is normal; a *sustained* undervoltage is a real power fault an operator must clear. |
| `imu_invalid` | active, controlled-stop | **escalates to latched** (acknowledgement-clearable) | One bad sample is noise; a *sustained* invalid IMU is a real sensor fault. |
| `communication_corrupt` | active, controlled-stop | **escalates to latched** (acknowledgement-clearable) | A burst of line noise is transient; *sustained* corruption is a real link fault (or an attacker). |

The debounce counter resets on any tick the condition is not active, so only a
continuously-held fault escalates. The escalated latched faults are *recoverable*
— cleared by `clear_recoverable_faults(true)` (operator acknowledgement) — unlike
`self_test_failed` / `configuration_invalid`, which require a reset + POST.
`kPersistentFaultLatchThreshold` is expressed in `evaluate()` ticks; tune it to
the control-loop cadence so it represents a meaningful sustained interval.

## Dual watchdog and deadline supervision

1. A high-priority software supervisor expects independent alive counters from
   control, link and sensor services. Only the supervisor services IWDG.
2. STM32 IWDG runs from LSI and resets independently of the main clock/scheduler.
3. Optional WWDG catches an erroneously fast service pattern.
4. The control task measures start jitter and execution time from a free-running
   timer. One overrun immediately disables PWM before reset.
5. After watchdog reset, outputs remain disabled through Boot/SelfTest; Standby
   is reached only after successful POST and reset-cause persistence.

The control task cannot service the hardware watchdog directly; otherwise a live
control loop could mask a dead safety/link service.

## Plausibility monitors

- **Runaway:** nonzero encoder speed while commanded zero/bridge disabled,
  direction disagreement, or acceleration beyond physical envelope.
- **Encoder:** illegal quadrature/error input where available, impossible delta,
  stagnant encoder under sustained effort, left/right residual versus commanded
  curvature.
  `safety::WheelMonitor` latches `encoder_implausible`, for each rear wheel, on:
  - 200 ms at 5 points or more above the wheel's starting effort with less than 8 net
    counts;
  - less than 8 net counts in 1.2 s while the wheel is asked to move and the other
    one makes 64, whatever the effort. In the tightest R2 turn the inner wheel still
    makes half the counts of the outer one, which is 32;
  - 128 counts against both its target and its effort. Braking opposes only the effort.

  A blocked wheel or rolling back on a slope looks the same and latches too. The board
  refuses to arm when a wheel's starting effort is not measured, or its gains could not
  reach the first limit within one second at 0.05 m/s, the lowest speed driven (a slower
  command is a stop). `simulation/wheel_monitor_sim.cpp` checks all of this with dead,
  reversed and flickering encoders. Measure the starting effort on the ground: false
  trips begin when a wheel needs about 3 points more than its calibration says.
- **Steering:** feedback-versus-command residual and rate when feedback exists;
  without feedback only output pulse integrity can be checked.
- **Slip:** compare rear differential/yaw model with gyro yaw; increase odometry
  covariance and derate before latching.
- **IMU:** WHO_AM_I, data-ready progression, finite/range checks, saturation,
  timestamp continuity, six-face gravity norm and gyro-at-rest bias.
- **Battery:** calibrated ADC plausibility, hysteresis and debounce; current and
  temperature only when electrically present.

## Power-on and runtime diagnostics

POST runs with motors disabled and must finish within the 500 ms boot target:

1. reset cause, clock and RAM sentinel;
2. firmware manifest/hash and configuration A/B CRC/schema;
3. GPIO safe-state readback and E-stop;
4. encoder timer progression/stuck inputs without motion;
5. IMU identity/data-ready/self-test;
6. ADC rails and battery plausibility;
7. watchdog test evidence from manufacturing record;
8. communication self-test and unique device identity.

Runtime telemetry includes CPU idle-derived load, every task's stack high-water,
control and link latency histograms, maxima, deadline misses, UART DMA
overrun/framing/CRC errors, sequence gaps, sensor age/health, watchdog near-miss,
reset cause, safety state/fault bits and configuration generation.

## Persistent event log

A fixed-size flash ring stores only state transitions and rare faults, never
high-rate telemetry. Each record has sequence, monotonic boot time, boot counter,
event code, compact context and CRC32C. Writes are rate-limited, occur only from
the lowest-priority flash service, and never run during active motion unless a
pre-erased slot exists. Power loss may lose the newest record but cannot corrupt
previous records. Manufacturing reads and clears the log through authenticated
service mode.

## Preliminary flash map

The stock 256 KiB flash cannot hold two generous application slots plus a
bootloader without aggressive sizing. Proposed compatible map:

| Address | Size | Purpose |
|---|---:|---|
| `0x08000000` | 24 KiB | software write-protected bootloader + public key |
| `0x08006000` | 104 KiB | application A |
| `0x08020000` | 104 KiB | application B |
| `0x0803A000` | 8 KiB | configuration A/B + calibration |
| `0x0803C000` | 16 KiB | event log / boot metadata |

This is a design allocation, not yet a linker script. Page size and actual part
capacity must be read from the unit. A 104 KiB application slot is a hard exit
criterion. If production code does not fit with margin, use external staging
flash or a larger MCU; do not remove rollback or diagnostics to make it fit.

## Authenticated boot and update

The bootloader verifies:

1. manifest magic/schema/product/hardware compatibility;
2. image length and SHA-256 digest;
3. Ed25519 signature under a compiled production public key;
4. best-effort monotonic security version against software-protected boot metadata;
5. trial/confirmed state and reset budget.

Update is receive-to-inactive-slot, hash-as-written, readback, signature verify,
mark trial, reset, POST, then confirm. Unconfirmed images roll back after a
bounded attempt count. Power loss at every write boundary leaves the previous
confirmed slot bootable. Development keys are compile-time distinct and cannot
verify in production builds.

STM32F103 does **not** provide an immutable secure-boot root, tamper-resistant
rollback floor or hardware
key vault. RDP and write protection improve resistance but do not create the
same root as a secure element/TrustZone MCU. RDP level 2 is irreversible and
must not be enabled before manufacturing recovery validation. High-assurance
production requires a control-board revision with hardware root of trust or a
secure element.

`bootloader/include/r2/boot/image_verifier.hpp` defines the crypto seam; a
reviewed library/backend must implement it. No custom signature algorithm is
permitted.

## Fault-injection resistance

- all lengths checked before copy; fixed arrays only;
- unknown enums/flags fail closed;
- NaN/Inf and out-of-domain parameters rejected before arithmetic;
- CRC failure, replay or bad authentication never refreshes command age;
- parser work per delimiter is bounded by 216 decoded bytes;
- flash records are complete replacements with schema, generation and CRC;
- configuration reduction applies absolute limits immediately;
- malformed diagnostics cannot contend with control;
- voltage glitch, reset and partial-flash campaigns are production gates.

## Manufacturing flow

1. record PCB/chassis/MCU/IMU/motor/servo revisions and photographs;
2. continuity-test motor, encoder, E-stop, ADC and steering nets;
3. flash signed manufacturing image through SWD/ROM recovery;
4. run bed-of-nails GPIO, bridge-disabled, encoder and sensor tests;
5. calibrate oscillator, battery ADC, IMU, encoders, wheel geometry and servo;
6. write device identity and signed calibration profile;
7. flash production bootloader/app and verify key separation;
8. run elevated motion, E-stop latency and watchdog/brownout campaigns;
9. export immutable test report, firmware hash and calibration generation;
10. apply read/write protection only after recovery rehearsal.

Every unit must retain traceability from serial number to PCB revision,
bootloader/app hashes, signing key ID, calibration fixture version and test
results.

## ISO 26262-inspired practice

This is not a certification claim. Adopt bidirectional requirements/tests,
safety mechanism independence analysis, freedom-from-interference evidence,
MC/DC for safety decisions, tool/version control, change impact analysis,
production traceability and independent review. Hardware metrics and ASIL claims
require the actual board failure-rate model and external assessment.
