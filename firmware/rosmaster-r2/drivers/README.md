# Driver and BSP closure plan

No actuator driver is wired into the `Application` until the target board revision
and R2 harness are physically verified. Input drivers may be, because the safety
manager can only use them to stop. Portable code depends only on the HAL
interfaces.

`include/r2/drivers/` holds first versions of the motor bridge, servo, encoder,
IMU (ICM20948), battery, stop key, clock and watchdog drivers. The wheels-up bench
image uses the first six to collect the evidence below (`../bench/README.md`). None of them has run on a board yet, and the M4 pins,
motor polarity and steering connector still need the bench check. The stock
firmware agrees with all three (`../docs/HARDWARE_REFERENCE.md`).

## Snapper driving firmware, first stage

`../boards/snapper` builds `snapper_firmware`: the `Application` at 100 Hz on the
real encoders, IMU, battery, stop key, clock and watchdog. It cannot move the robot:

- motors and steering are locked. The motor inputs are held low and no servo pin is
  configured, whatever the control loop asks for;
- `kSnapperHarness` in `board_manifest.hpp` has actuation off, and turning it on
  does not compile until real actuators replace the locked ones;
- the configuration is the uncalibrated factory default, so arming is refused;
- the serial link is silent. It takes no commands and sends no reports.

Not covered yet: wheel speed reads zero until the encoder counts per turn are
calibrated, there is no supply brownout monitor, and the stop key does not cut
motor power. The image has run only on an emulated Cortex-M3.

```bash
ctest --test-dir BUILD -R snapper_hal_tests
cd boards/snapper
R2_SNAPPER_IMAGE=TARGET_BUILD/snapper_firmware.bin python3 -m unittest -v test_image
```

## Required drivers

| Driver | Implementation strategy | Completion evidence |
|---|---|---|
| Clock/timebase | 64-bit extension of free-running hardware timer | drift/overflow/reset tests |
| Motor bridge | TIM1/TIM8 preload; verify master/slave trigger or bound sequential skew; hardware-off default | reference-manual route + oscilloscope truth table |
| Encoders | TIM2/3/4/5 quadrature + 10 kHz extension snapshot | 2× max edge-rate campaign |
| Steering | timer-assisted/DMA GPIO scheduling on documented S1–S4, or require PCB reroute to true timer PWM | pulse jitter/endpoints |
| IMU | separate ICM20948 SPI and MPU9250 I²C implementations | board option + six-face test |
| Battery ADC | timer-triggered ADC + DMA + calibrated reference | supply sweep |
| E-stop | onboard user key first (software only); hardware cut/break plus diagnostic GPIO still required for a production claim | electrical <10 ms measurement |
| UART | USART1 circular RX DMA + idle-line spans, DMA TX | BER/latency/flood test |
| Watchdogs | IWDG plus software alive supervision | stuck-task/reset injection |
| Flash | page-aligned A/B records, readback, power-loss safe | reset-at-every-boundary test |
| LED/buzzer/RGB | asynchronous low-priority status patterns | no control jitter change |

The board-support package must export pin selections from one board-revision
manifest. It must fail compilation for unresolved motor, steering, IMU, battery
or E-stop options; “auto-detection” cannot choose safety wiring.
