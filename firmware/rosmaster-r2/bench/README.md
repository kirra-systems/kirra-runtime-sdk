# Snapper bench images

Snapper is the R2 motor board firmware. It was called LAB3 until 2026-12-24. The
encoder image still reports `LAB3` on the wire, because the update kit, Kirra
Doctor and the console recognize the board by that image.

These images are for commissioning one R2 motor board on a stand. They are not
the driving firmware and are never shipped or written to an A/B slot. They do not
run the `Application` control loop or the `SafetyManager`.

| Target | Reports itself as | What it does |
|---|---|---|
| `snapper_bench_encoder` | `LAB3` | Authenticated handshake and encoder reports. No motor or servo code; motion commands are ignored. |
| `snapper_bench_drive` | `SNPR` | The same handshake, one timed motor or servo pulse at a time, and reports of version, wheel counts, battery, motion sensor and stop key. |
| `snapper_bench_watchdog` | `SNPR` | The same handshake, with motors and steering locked. Hangs on command so the host can time the watchdog reset. See [`watchdog/README.md`](watchdog/README.md). |

All use the standalone linker script, which keeps the last two 2 KB flash pages
free for the board's key record (`0x0803F000`) and boot journal (`0x0803F800`).
Each boot uses one of the journal's 1,024 slots. When they run out, the image
refuses every connection until the board is provisioned again.

## Encoder image

`encoder/` is the source as it stood on the bench machine on 2026-12-24. The
image built from it here does **not** match the image prepared for the board
(`5f97c65b…`), so treat it as the source of record, not as a reproducible build.
`encoder/host/` holds the Jetson-side Rust for reference. It is not part of the cargo
workspace, and this copy accepts only a simulated serial port.

## Drive bench image

It exists to answer the questions that block the real drivers (issue #957):
which bridge input is forward, which connector steers, and what each encoder does.

The board enforces these limits itself, whatever the host sends:

- one actuator at a time, for 20 to 1000 ms, then off without another message;
- motor duty of at most 55 %, and servo pulses of 1200 to 1800 µs;
- commands only under the key of the current session, with an increasing sequence
  number, so a replayed command does nothing;
- a malformed or out-of-limit request, or a new connection, stops everything;
- pressing the stop key (the small user key on the board) ends the pulse, and nothing
  runs again until the board is reset;
- a watchdog of about 250 ms resets the board if the main loop stops.

There is no current sensing. The stop key works through the firmware and does not
cut motor power, so keep a hand on the power switch.

Status: host-tested, and the linked image has been run on an emulated Cortex-M3.
It ran on the board on 2026-12-25: `snapper_bench_drive` 0.1.0, confirmed by the
authenticated handshake, SHA-256
`e8e34c7fd239b7c4d19b76a2b5bb7c3232962cb6ed32b618e3a506fe13b74152`.

Steps 1, 1b and 2b below are done, except that the battery reading (12.02 to 12.06 V)
has not been checked against a multimeter. No motor or servo pulse was commanded. Step 2
and steps 3 onward are **not** done, and the emulator cannot show that the motor and
servo pins are right.

### Before the first pulse

1. Unplug the motors and servo.
2. Flash this image with its own update kit, which leaves the last two pages alone
   and reads the whole chip back. The kit accepts a board that runs either encoder
   image and is kept outside this repository. The encoder image's kit refuses this
   image. Do not follow `docs/MCU_BRINGUP_DRILL.md` here: it is written
   for blank boards.
3. Put the R2 on a stand with all wheels clear. Stop `kirra-consumer.service`.
4. Keep the motors and servo **unplugged** until a step says to connect them, and
   switch the robot off before plugging anything in.

### Steps

Run these on the Jetson from `bench/drive/host`. `DIGEST` is the SHA-256 of the
`.bin` you flashed and `RECORD` is this board's provision file.

```bash
python3 drive_bench.py identify --sha256 DIGEST --provision RECORD
python3 drive_bench.py motor M1 200 --ms 1000 --sha256 DIGEST --provision RECORD
```

| Step | Connected | Command | Write down |
|---|---|---|---|
| 1 | nothing | `identify` | Boot number. Battery voltage next to a multimeter reading. Motion sensor `running`, and which axis reads about 9.8 with the robot level. **Done 2026-12-25, except the multimeter check: the board read 12.02 to 12.06 V.** |
| 1b | nothing | press the stop key, then `identify` | Stop key reads `pressed`. Press RESET: it reads `not pressed` again. **Done 2026-12-25: it latches until RESET.** |
| 2 | nothing | `motor M1 200`, `motor M1 -200`, then M4 | Meter or scope on each motor connector: only that motor shows voltage, and its polarity. |
| 2b | M1, M4 and steering | `identify`, 10 forward turns of the left wheel by hand, `identify`, the same for the right, `identify` | Which count moves, its sign, and the difference. **Done 2026-12-25: left is M1, +8251; right is M4, +8237.** That fits 825 per turn (8,250), not the stock firmware's 836 (8,360). The wheel sensors are expected to share the motor plugs, so this cannot be done unplugged. |
| 3 | as in 2b | `motor M1 -400`, then down in steps of 20 until it turns | Direction (forward expected), and the value where it starts to move. |
| 4 | as in 2b | `motor M4 400`, then up in steps of 20 until it turns | Direction (forward expected), and the value where it starts to move. |
| 4b | as in 3 and 4 | none | The starting effort for `calibration.py`: (value where it starts to move - 444) / 556, at least 0.01, for each wheel. Wheels-up values are too low to drive with; it has to be measured again on the ground. |
| 5 | as in 2b | `servo S1 1500`, then `servo S1 1600` | That S1 moves it, and which way. The stock firmware's center is about 1490. If nothing moves, stop: the plug is not on S1. |
| 6 | as in 2b | 1500, then steps of 25 µs either way | The pulse where the linkage nears its stop, on each side. |

The expected directions, and S1 for steering, come from running the stock
firmware on an emulator (`docs/HARDWARE_REFERENCE.md`). At 55 % duty a wheel
runs at roughly 0.2 to 0.3 m/s, so keep hands and cables clear.

Cut the power at once if a motor runs past its time, the wrong wheel turns, or
the servo buzzes against a stop. In step 2, if M4 shows nothing or another
connector shows voltage, the PB0/PB1 pin assignment is wrong: stop there.

`drive/SLIP.md` is a separate measurement: how well the wheels and the gyro agree while
you push the robot by hand. It needs no pulse and no flashing.

Those results fill the open entries in `docs/HARDWARE_REFERENCE.md`. After that
the motor, servo, encoder, motion sensor, battery and stop key drivers can be wired
into the `Application`.

## Live Fleet

`robot/snapper_monitor.py` holds the serial port, checks the board's identity and
image, and publishes its version, battery, motion sensor and wheel report health to
the Live Fleet page. From the driving firmware it also publishes the safety state,
faults and speed. It never sends a motion command. Setup is in
`console/README.md`. Stop it before using `drive_bench.py`, because only one program
can hold the port.

## Tests

```bash
ctest --test-dir BUILD -R r2_bench_tests          # drivers, limits, handshake
pip install unicorn==2.1.4                        # emulator, CI and workstation only
cd bench/drive/host
R2_BENCH_IMAGE=TARGET_BUILD/snapper_bench_drive.bin python3 -m unittest -v test_drive_bench test_slip_log
cd ../../watchdog/host
R2_WATCHDOG_IMAGE=TARGET_BUILD/snapper_bench_watchdog.bin python3 -m unittest -v test_watchdog_bench
cd ../kit
python3 -m unittest -v test_kit
```
