# R2 simulator restore rehearsal

Run from the repository root on a Linux host with CMake, a C++17 compiler,
Python 3 and the Python `cryptography` package. All motion, sensors, signatures
and slots in this drill belong to an isolated simulator. It opens no robot device.

```bash
work=$(mktemp -d)
cmake -S firmware/rosmaster-r2 -B "$work/build"
cmake --build "$work/build" --target r2_restore_probe
probe="$work/build/r2_restore_probe"
drill=firmware/rosmaster-r2/simulation/restore/rehearsal.py
python3 "$drill" init "$work/sim" --probe "$probe"
python3 "$drill" restore "$work/sim" "$work/sim/backup/bundle.json" \
  --probe "$probe" --report-root "$work/reports"
R2_RESTORE_PROBE="$probe" python3 -m unittest discover -s "$(dirname "$drill")" -v
```

To exercise an actual off-robot SQLite copy, add `--archive /path/to/export-directory`
to **init**. The export must contain the existing R2 `manifest.json` and `verifier.sqlite`.
Allow space for four database copies in a fresh simulator workspace, plus one per subsequent calibration change. The simulator verifies size, digest, SQLite
integrity and audit head against the export manifest. It wraps the database in a
simulator assignment and release signed by separate ephemeral Ed25519 keys.
Without an archive it generates a synthetic database. Firmware and governor versions
are fixture descriptors bound to the actual host probe binary's SHA-256. Neither mode
installs a device image or establishes provenance for production release signing.

The simulator stores the activation counter, assignment, selected slot, last confirmed
slot and receipt outside the replaceable A/B slots. Starting from A/41, stage signed
B/42 (schema-2 calibration) next to A (schema 1). On interruption run:

```bash
python3 "$drill" recover "$work/sim" --probe "$probe" --report-root "$work/reports"
```

Recovery rechecks the prior slot and its database against the fallback digest
in the newest assignment. The counter stays at 42. A revoked or damaged fallback
leaves the simulator grounded. An authorized rollback returns status 1 and preserves
the prior success receipt. Repeating a confirmed manifest re-verifies the active
slot without minting another success timestamp. The control file models protected
persistent state; it does not implement a hardware monotonic counter.

| Check | Evidence required before confirming |
|---|---|
| RTS-01 | Actual booted combination, simulator binary and restored database match signed release and robot assignment. |
| RTS-02 | Calibration matches this simulated unit serial and schema, and supplies the wheelbase to the host control loop. |
| RTS-03 | Simulated lidar and encoder receipt times fall inside the five-second freshness window. |
| RTS-04 | Nonzero track commands reach the firmware control loop in standby. For 100 contiguous 10 ms ticks the simulated bridge stays disabled, duty stays zero and neither wheel advances an encoder tick. |

When an incoming signed release changes the confirmed calibration, the simulator
saves the release, assignment, export manifest and verified database together under
`snapshots/<assignment-digest>/` before advancing the counter or writing the trial slot.
The test changes a confirmed 229 mm calibration to 231 mm, cuts power to the simulated
process after the slot switch, and boots the prior 229 mm slot through RTS with the
counter at 43. It then restores the saved bundle on a second simulator provisioned
with the same keys and baseline. Run just this case from the repository root:

```bash
R2_RESTORE_PROBE="$probe" python3 -m unittest discover -s "$(dirname "$drill")" -k snapshots_before_trial -v
```

The positive control runs the same simulated wheel plant with drive enabled. Missing
samples, gaps or missing sensor receipts are inconclusive. These are simulated
measurements and process-interruption tests. They do not measure physical stopping
time, exercise the Jetson bootloader, or qualify the target for physical motion.

Fleet Backups reads `restore/r2-bench.json` under `KIRRA_BACKUP_REPORT_DIR`.
For a console on this host, pass its existing report root to `--report-root`.
For a separate console, provision the same report in its optional `restore/`
directory through an operator-controlled channel. The report identifies the simulator,
serial, snapshot origin, manifest digest and version. Fleet Backups shows the
rehearsed database SHA-256, its original UTC capture time and, for a standard
export directory, its basename. Older receipts still identify the database by digest. Failed and inconclusive attempts
retain the last successful receipt. The backup collector's verified-copy receipt
is independent.
