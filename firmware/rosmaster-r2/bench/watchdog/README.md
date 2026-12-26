# Watchdog bench image (R2-RS-014)

`snapper_bench_watchdog` answers one question: when the firmware hangs, does the
board's watchdog really reset it, and how fast? Register reads cannot show that.

It uses the driving firmware's clock, hardware setup and watchdog driver, with the same
locked motor and steering outputs. It has no motor or servo command. On one command,
accepted only under the current session's key, it answers, services the watchdog a last
time, turns interrupts off and spins. Only a reset ends that.

Status: **passed on the board on 2026-12-25**, 5 of 5 tries, with M1, M4 and steering
unplugged:

| Measured | Result |
|---|---|
| Boot number | 8 to 13, up by one each try |
| Reset by | 290 to 291 ms after the answer |
| Answering again after | 365 to 366 ms |
| Roll back to the drive bench image | verified at boot 14 |

This proves that the board recovers from a hung program. It does **not** prove either of
these, so R2-RS-014 stays open:

- what happens if the watchdog's own oscillator fails;
- that the motor drivers release under load when the board resets.

Image: 0.1.0,
16764 bytes, SHA-256
`daa91fd2c9ba994fe4f4ecf390365107cf597e8d70d1500c39d7b5420bd4941e`.

To build exactly that image, from the repository root with Ubuntu 24.04's
`gcc-arm-none-eabi` (13.2.1):

```bash
cmake -S firmware/rosmaster-r2 -B TARGET_BUILD -DCMAKE_BUILD_TYPE=MinSizeRel \
  -DCMAKE_TOOLCHAIN_FILE=$PWD/firmware/rosmaster-r2/cmake/arm-none-eabi-cortex-m3.cmake
cmake --build TARGET_BUILD --parallel --target snapper_bench_watchdog
sha256sum TARGET_BUILD/snapper_bench_watchdog.bin
```

The build type matters: without it the image is larger and has another SHA-256.

## What the host measures

`host/watchdog_bench.py` starts its clock at the board's answer and keeps trying to
connect. Each try prints:

- **reset by**: the latest moment the reset can have happened. It is the time of a report
  after the restart, minus the uptime in that report. It includes the start-up work before
  the board's clock runs (about 25 ms on the emulator) and serial delay, so it reads high.
- **answering again after**: until a new authenticated handshake.

A try passes only if all of these hold:

- the boot number went up by exactly one;
- the board says the watchdog caused the reset, not the power or the RESET button;
- the reset came 150 to 450 ms after the answer. The nominal time is about 250 ms, and the
  oscillator's 30 to 60 kHz range allows 167 to 334 ms.

No answer within 5 s is a failure. The test covers a hung program. It does not cover a
failed oscillator, and does not show that the motor drivers release under load.

## Flash

`kit/` is the flash kit's source. Build it with your own `board.json`; neither that file
nor the built kit belongs in this repository:

```bash
cd kit
python3 build_kit.py TARGET_BUILD/snapper_bench_watchdog.bin board.json KIT.zip
```

It builds only from the exact image above. A changed image needs new pins in
`kit/layout.py`. The kit accepts only a board that runs
`snapper_bench_drive` `e8e34c7f…`, writes pages 0 to 10, and compares the whole chip
before the first reset. The key record and boot journal are not touched.

1. Stage the kit on the Jetson, as `kit/README.txt` says.
2. Unplug M1, M4 and steering. Stop `kirra-consumer.service` and `snapper_monitor.py`.
3. Run the kit's `update`. Follow the BOOT and RESET prompt and type `FLASH`.
4. Press RESET only after `PASS BEFORE RESET`.

## Test

Keep the three cables unplugged. `DIGEST` is the image's SHA-256 and `RECORD` is this
board's provision file.

```bash
python3 watchdog_bench.py --sha256 DIGEST --provision RECORD
```

It makes five tries, which use five of the 1,024 boot slots. Keep the whole output as the
evidence for R2-RS-014. If it fails, switch the robot off and do not unlock the motors.

## Roll back

Do this whatever the result.

1. Run the kit's `restore` and type `RESTORE`. It puts back the exact bytes that were
   there and compares the whole chip.
2. Press RESET after `PASS BEFORE RESET`.
3. Run `drive_bench.py identify` with the drive bench image's SHA-256. It should connect,
   with a boot number one higher than the last.

The ROM bootloader (hold BOOT, tap RESET) works whatever is in flash, so an interrupted
write or a hung image can always be replaced.
