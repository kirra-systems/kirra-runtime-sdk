# R2 clean-room firmware calibration profile — bench data → PR #946 fields

> **Status: DRAFT mapping for review. Not wired, not committed to any firmware
> build.** This maps the bench-measured R2 facts onto the `PlatformConfiguration`
> / `VehicleGeometry` / `board_manifest` structures of the clean-room MCU firmware
> in PR #946 (`firmware/rosmaster-r2/`). Every value carries its evidence rank and
> a status. Nothing here flips `actuation_enabled` or `calibrated` — the three
> floor-blocking captures at the bottom must land first.

## Provenance and the load-bearing caveat

Sources (all in-repo, bench-verified on the actual R2, Jetson Orin `yahboom`):
`docs/hardware/HARDWARE_FINDINGS_R2X3.md`, `docs/hardware/R2_PATH_B_ACKERMANN_DRIVE.md`,
`robot/r2_drive_calibration_results.txt`, `robot/motor_channel_probe_results.txt`.

**These measurements were taken against the stock Yahboom MCU firmware via
`Rosmaster_Lib` (Path B, SBC-side).** PR #946 is a *replacement* MCU firmware that
drives the motors and servo directly. Therefore:

- **Physical / chassis facts transfer** (tyre diameter, encoder ticks/rev, which
  motor channel is which wheel, forward polarity, wheelbase) — properties of the
  robot, not of any firmware.
- **Yahboom-protocol facts do NOT transfer directly** and must be **confirmed
  against raw PWM** for PR #946: the steering command range `[-45,+45]` and centre default are
  `Rosmaster_Lib` command units about the AKM servo, **not** microseconds. PR #946
  drives the servo as raw TIM7 software PWM, so `servo_*_us` needs a fresh raw-PWM
  check. The stock firmware on an emulated MCU gives the unit-to-pulse conversion used
  in Table A.
- All values are **single-unit, mostly single-sample.** Keep them behind the
  `board_manifest` continuity gate and the `PlatformConfiguration.calibrated` flag.

## Derived constants (from the measured primitives)

All derived values below are approximate / rounded; recompute from the measured
primitives (`wheel_diameter_m`, `ticks_per_rev`) before use.

```
wheel_diameter_m  D = 0.066675                       (2 5/8 in, calipers)  ->  wheel_radius_m = D/2 = 0.0333375
wheel_circumf_m   C = pi * D ~= 0.209466
ticks_per_rev (RL)  = 834.5                          (single 2-turn sample)
ticks_per_rev (RR)  = 825.6                          (single 5-turn sample)
m_per_tick (RL)     = C / 834.5 ~= 2.5101e-4 m/tick  (1.1 % below C / 825 ~= 2.5390e-4)
one-turn hand test  = left 837; right 836, repeat 814  (2026-12-22, lined up by eye)
ten-turn hand test  = left (M1) 8251; right (M4) 8237  (2026-12-25)  ->  825.1 and 823.7 per turn
counts to use       = 825 on both wheels, gearbox ratio UNCONFIRMED (see below and Table A)
V_PER_PWM (left)    = 0.0145 (m/s)/PWM, offset -0.069, deadband ~PWM 4.7    (OPEN-LOOP, LEFT only)
L/R tick imbalance  = ~28% at equal PWM (RL reads fewer), real drift, varies per session
```

**Why 825 and not the stock 836.** The three longest hand counts gave 825.1, 823.7 and
825.6 per turn. The one- and two-turn samples scatter from 814 to 837, because the same
error in lining the wheel up weighs more over fewer turns. 11 encoder pulses x 4 x an 18.75:1 gearbox = 825, while
836 is the same sum with the ratio rounded to 19:1. The ratio is inferred, not read from
the motor: confirm it on the motor label.

## Table A — `PlatformConfiguration` (`firmware/.../application/configuration.hpp`)

| Field | Value to set | Evidence | Status |
|---|---|---|---|
| `wheel_radius_m` | **0.0333375** | measured (calipers) | ✅ fillable now — closes the review's "unused `wheel_radius_m`" / odometry-scale gap. |
| `left_encoder_counts_per_revolution` | **825** | measured 825.1 (10 turns, 8251 counts, 2026-12-25); shorter samples 834.5 (2 turns, 2026-07) and 837 (1 turn, 2026-12-22); the stock firmware uses 836 | ⚠ fillable; the 18.75:1 gearbox ratio behind 825 is unconfirmed. |
| `right_encoder_counts_per_revolution` | **825** | measured 823.7 (10 turns, 8237 counts, 2026-12-25) and 825.6 (5 turns, 2026-07); shorter samples 836 and 814 (1 turn each, 2026-12-22); the stock firmware uses 836 | ⚠ fillable; the 18.75:1 gearbox ratio behind 825 is unconfirmed. |
| `wheelbase_m` | **0.2354** | stock firmware; the 0.229 in `robot/install/PLATFORM_R2_PENDING.md` was read by eye off a tape measure | ⚠ provisional: confirm to the millimetre, front axle centre to rear axle centre. The rest of Kirra still uses 0.229; change every copy together once confirmed. |
| `rear_track_m` | — | not measured | ❌ only needed if the Ackermann rear differential is chosen over equal-drive v0. |
| `maximum_steering_angle_rad` (δ_max) | **0.68** (about 39°) | measured, protractor sweep (2026-07-17) | ⚠ fillable; it is the angle at the stock command limit of ±45, so start lower on the bench. |
| `servo_minimum_us` / `servo_center_us` / `servo_maximum_us` | about 996 / 1490 / 1984 at 0.68 rad | **derived**: 66 command units per radian (measured) times about 11 µs per unit (stock firmware on an emulated MCU) | ⚠ confirm the pulse widths on the raw-PWM bench step. |
| `servo_left_is_shorter` | **true** | measured: a negative command steers left; the stock firmware sends a shorter pulse for it | ⚠ confirm on the raw-PWM bench step. |
| `battery_divider_ratio` | — | **refused** | ❌ `HARDWARE_FINDINGS_R2X3.md` explicitly declined to commit the 4.03 divider as an R2 default. Measure per unit. |
| `maximum_speed_mps` / `_acceleration_mps2` / `_deceleration_mps2` / `_jerk_mps3` / `_steering_rate_rad_s` | policy envelope | design, not bench | These are the KIRRA envelope (the `r2` contract profile), not a bench measurement. Set from the class contract, not from this data. |
| `command_timeout_ms` | keep default `100` | design | unchanged. |
| `calibrated` | **stays `false`** | — | Must remain false until the wheelbase is confirmed, the servo pulses are confirmed and the wheel gains are tuned. Per the config review, an uncalibrated record must immobilize, not feed these zeros into control. |

## Table B — direction / rear-wheel engagement → HAL/BSP + `board_manifest`

Motor-channel → wheel map (bench probe `robot/motor_channel_probe_results.txt`,
PR #911) vs the firmware's `kSharedBoardPinManifest` / `kUnresolvedR2Harness`:

| Fact (bench-measured) | Firmware home | Status |
|---|---|---|
| **M1 = rear-left**, forward = **+** (`set_motor s1`) | `kUnresolvedR2Harness.rear_left_candidate_channel = "M1"` (already set); pins `motor_m1_a/b = PC6/PC7 = TIM8_CH1/CH2` | ✅ matches manifest. |
| **M4 = rear-right**, forward = **+** (`set_motor s4`) | `rear_right_candidate_channel = "M4"` (already set); pins `motor_m4_a/b = PB0/PB1 = TIM1_CH2N/CH3N` (Evidence: `corroborated`) | ✅ matches; note M4 pins are only `corroborated`, not `official`. |
| **Both rear channels take POSITIVE for robot-forward — no mirror-sign flip** | HAL/BSP motor-direction sign map (H-bridge A/B duty from a signed command). **No field for this exists in `board_manifest`** — see Gap G3. | ⚠ HAL calibration fact with no manifest home. |
| M2/M3 **unpopulated** on this unit | manifest lists them as shared-board candidates | ✅ consistent (they're expansion-board capability, not R2 harness). |
| Encoders: `encoder_m1 = TIM2 (PA15/PB3)`, `encoder_m4 = TIM3 (PA6/PA7)` | manifest (Evidence: `official_shared_board`) | ✅ counting sign measured 2026-12-25: turned forward by hand, both count positive. `drivers/include/r2/drivers/encoders.hpp` already counts that way. |
| Steering servo on the **AKM path**, candidate `servo_s1 = PC3 = TIM7 software PWM` | `kUnresolvedR2Harness.steering_connector = "UNKNOWN"` | ❌ physical connector unresolved; bench drove it through `Rosmaster_Lib`, never resolved to a `servo_sN` pin. |
| `continuity_verified` / `actuation_enabled` | `kUnresolvedR2Harness{... false, false}` | ✅ **stays false** — single-unit, connector and raw-PWM checks unresolved. |

## Steering-sign cross-check (a verification item, not a value)

- Bench (Path-B doc §4): in `Rosmaster_Lib` units, **negative command = left**, and
  the doc marks `steer_cmd ≈ −K·δ` as **"sign STILL to verify on the bench."**
- PR #946 `ackermann.cpp` convention: `ω>0` (CCW) → `δ>0` → steer **left**.
- **Action:** these two sign conventions must be reconciled on the raw-PWM servo
  path — confirm a positive `δ` from the firmware physically turns the wheels left
  — before `maximum_steering_angle_rad` or any turn is enabled. It is a cross-check
  the bench work sets up, not a settled constant.

## Schema gaps this exposes in PR #946 (raised in the #946 review)

- **G1 — integer `counts_per_revolution`.** Harmless at the whole count of 825. The
  10-turn hand counts gave 825.1 and 823.7, and rounding either to a whole count costs
  under 0.04 %.
- **G2 — no PWM↔speed / motor-output scale field.** The bench's real drive
  calibration (`V_PER_PWM ≈ 0.0145 (m/s)/PWM`, offset, deadband, **per wheel**) has
  **no home in `PlatformConfiguration`.** The firmware needs a measured m/s→duty
  map (and the ~28% L/R imbalance means it's per-wheel, not shared) to honour a
  physical `m/s` command; today that scale would have to be hard-coded in the BSP.
  Add per-wheel `mps_per_duty` (slope + offset/deadband) fields, or an explicit
  closed-loop-only contract. **Most actionable gap.**
- **G3 — no motor-direction / encoder-sign field** in `board_manifest`. The "both
  forward = +" and per-encoder counting sign are load-bearing HAL facts with
  nowhere provenance-ranked to live. The encoder sign is now measured (Table B) and
  fixed in the encoder driver.
- **G4 — the L/R speed difference at equal PWM is real drift**, not encoder scale: the
  two encoders agree within 1.07 %. It varies between sessions, so a fixed trim will
  not hold and the wheel loops must be closed.

## Remaining floor-blocking captures (unchanged from the Path-B plan)

1. ~~Phase B on the RIGHT wheel~~: done 2026-07-17, 825.6 ticks/rev. It resolves G4:
   the left/right gap is real drift, not encoder scale.
2. **Phase C on the raw-PWM path**: confirm the derived servo pulses and the
   **left/right sign**. The protractor sweep itself is done.
3. **Phase D**: tape-measured `wheelbase_m` (and `rear_track_m` iff the rear
   differential is chosen).

Only after these — and with `calibrated`/`actuation_enabled` still gated — do these
values become the measured fields of the `r2` firmware profile.
