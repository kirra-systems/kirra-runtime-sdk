# Kirra Mission Console

Enterprise robotics & AI-safety operations dashboard for the Kirra Systems runtime governor — fleet operations, safety-governor oversight, runtime health, telemetry, and compliance.

> Design language: Palantir Foundry x mission-control x autonomous-systems ops. Dark-first, graphite surfaces, restrained safety/amber/critical/ice accents. Built to be credible to operators and safety auditors while presenting at executive level.

## Stack

- **Next.js 15** (App Router) · **React 18** · **TypeScript**
- **TailwindCSS** with shadcn-style CSS-variable tokens
- **Recharts** (engineering-grade charts) · **Framer Motion** (subtle motion) · **lucide-react**

## Run

```bash
cd console
npm install
npm run dev   # http://localhost:3000
```

## Architecture

```
console/
  app/
    layout.tsx          # shell: top nav + sidebar grid
    page.tsx            # Fleet Overview
    [...slug]/page.tsx  # styled placeholder for not-yet-built modules
    api/kirra/          # server proxy to the verifier (token-injecting, CORS-free)
    globals.css         # design tokens + base
  components/
    shell/              # top-nav, sidebar
    ui/primitives.tsx   # Panel, Stat, Pill, Meter, StatusDot
    charts/charts.tsx   # TrendArea, Spark, ScoreRing (Recharts)
  lib/
    types.ts            # domain model (Robot, KPI, Posture, EventItem)
    mock.ts             # mock fleet + telemetry data
    api/                # live verifier client + hooks (types, client, hooks)
  tailwind.config.ts    # color tokens, fonts, shadows
```

## Design tokens

| Token | Use |
|-------|-----|
| `bg` / `surface` / `panel` / `elevated` | graphite surface stack |
| `ink` / `muted` / `faint` | text hierarchy |
| `safe` (green) | compliant / nominal |
| `warn` (amber) | warnings / degraded |
| `crit` (red) | critical interventions |
| `ice` (blue) | telemetry / analytics |

## Live data

The console runs on bundled mock data by default (the public demo always works).
To bind it to a real Kirra verifier, point the **server-side proxy** at it:

```bash
# console/.env.local  (server-side — NOT shipped to the browser)
KIRRA_API_URL=https://your-verifier.example.com
KIRRA_ADMIN_TOKEN=…    # optional — for admin / identity-gated reads
KIRRA_CLIENT_ID=…      # optional — x-kirra-client-id for the SSE stream
```

Requests go through a same-origin proxy route (`app/api/kirra/[...path]`) which
injects the token server-side, removes CORS, and only forwards an **allow-listed
set of read-only GET** paths. The hooks fall back to demo data whenever the
proxy reports demo mode (`KIRRA_API_URL` unset) or the verifier is unreachable.

Currently wired (Live Fleet `/live` + top-nav indicator):

| Source | Endpoint | Tier |
|--------|----------|------|
| connection indicator | `GET /health` | public |
| per-node posture + transition feed | `GET /fleet/posture` | public |
| audit-chain integrity | `GET /system/audit/verify` | admin (via proxy) |
| audit event ledger | `GET /console/audit` | public |

Because the proxy holds the token, the richer admin/identity-gated reads
(`/fabric/*`, `/system/audit/export`, `/system/posture/stream` SSE) are now
reachable too — wiring more screens is incremental from here.

Wire types live in `lib/api/types.ts` and mirror the verifier's serde shapes
(`FleetNodePosture`, `NodeTrustState`, `FleetPosture`, audit verify/page).

## Roadmap (build increments)

- **Drop 1 (this):** design system, app shell, component library, **Fleet Overview**.
- **Drop 2:** Safety Governor Command Center, Runtime Health.
- **Drop 3:** Telemetry visualization, Mission Operations timeline.
- **Drop 4:** Compliance Center, AI Decision Oversight, Incident Review.
- **Drop 5:** Analytics, Reports, Settings, mobile adaptations.

© 2026 Kirra Systems, LLC · Proprietary & confidential.

### Why did it stop?

Live Fleet includes a recorded lidar-loss timeline. The initial record is the
R2 bench review from 2026-12-20 (capture `OG6JKdvT`, ROS review
`ReJ97hlR`). Its times and signal counts come from the recorded review.
Open a recorder CSV to inspect another run in the browser. CSV processing is
local and uses `arrival_mono_ns`, `topic`, and `value`. Select a gap when a
capture contains multiple pairs of scans more than 500 ms apart. Elapsed time
starts at the last observed scan. A returned UNHEALTHY frame is a verdict,
not confirmation of healthy lidar. Zero speed cap and zero forward odometry
are displayed separately. Physical stopping time and controller receipt remain
unmeasured for this trace format.

The console smoke suite checks the archived review and CSV import. To compare
the original bench CSV with the reviewed values, run the following after
building the console and installing the Playwright browser:

```sh
KIRRA_PARKED_TRACE_CSV=/path/to/trace-through-recovery.csv npm run smoke
```

### Fleet Backups on Live Fleet

Set the **server-side** `KIRRA_BACKUP_REPORT_DIR` to an absolute directory with
two subdirectories, `exporter/` and `collector/`. Restart the console process
after changing its environment. The console only needs read access to these
small JSON reports. Keep the directory outside `public/`, expose the GET route
`/api/fleet-backups` behind the same access controls as Live Fleet, and restrict
publication per source and robot. No database, backup files, SSH keys or
system journal access are required by the web process.

The observer in `robot/doctor/fleet_backup_report.py` supports the stock
systemd exporter and the Linux HP collector. Run it **on the source host**.
For example, provision private reporting directories with a readable group
for your monitoring agent, then run these commands every five minutes:

```sh
# Jetson, with access to the configured mount, queue directory and system journal.
python3 -B /opt/kirra/robot/fleet_backup_report.py \
  --robot-id r2-bench --output-dir /var/lib/kirra-backup-reports/exporter \
  exporter --profile /etc/kirra/storage.json --max-ready 1

# HP, as the user that runs kirra-hp-collector.service. Run from a checkout
# or install the reporter alongside storage_plan.py.
python3 -B robot/doctor/fleet_backup_report.py \
  --robot-id r2-bench --output-dir "$HOME/kirra-backup-reports/collector" \
  collector --archive "$HOME/kirra-recovery/r2-bench"
```

The exporter observer reads its unit's system journal newest first and matches publication
paths and failure messages in the reporter. This retains available error history on Jetsons
where a filtered journal query misses older matches. It uses the stock `journalctl`.
On a Jetson with the PR #1578 deployment kit, install the updated reporter first, then
remove that kit's **reporter-only** `zz-kirra-1578.conf` drop-in (it pins the old script
and helper PATH). Reload systemd, run `kirra-backup-exporter-report.service`, and check
the publication time and error history in Fleet Backups.

Use the actual export service's queue limit for `--max-ready`. Set `--unit` on
either subcommand for a per-robot unit name. Each invocation replaces only
`<robot-id>.json` atomically. When the console runs on a different machine,
use your existing authenticated monitoring or file-sync job to deliver these
files to the matching directory on the console host using temporary files
and rename. For example, on a console host with an existing read-only SSH
monitoring identity for the HP:

```sh
rsync -t -e ssh justin@hp:kirra-backup-reports/collector/r2-bench.json \
  /var/lib/kirra-backup-reports/collector/
```

The robot reports the latest published export and its queue occupancy. The
collector reports the UTC time of its most recent verified-copy journal event
and the capture time from that archived bundle. A copied manifest by itself,
a successful SSH transfer, and an empty queue do not establish verification.
**Backup age** is time since capture of the off-robot verified snapshot.
**Exporter status** shows Recovered once a published export or verified snapshot capture
is strictly newer than the last exporter failure. Verification time alone cannot establish
this ordering. **Error history** shows recent exporter failures and the latest collector
failure with their original UTC times. Older exporter reports supply one history entry.
Reports older than 15 minutes are labeled stale. Missing, unreadable or malformed observations show unknown values.
The exporter merges its previous per-robot report with each journal scan. It keeps
the latest eight distinct failures with their original times and the latest observed
export and publication times, even after journal rotation. Queue occupancy comes
from the current scan. A failed journal read reports unknown and preserves the
history for the next successful refresh. Keep the source report directory on
persistent storage. An event already absent from both the journal and the saved
report cannot be reconstructed by the observer. A removed archived copy cannot
be shown as a verified recovery point. The panel includes live fleet
nodes without reports and reported robots that are currently offline.

Other enterprise collectors can produce the same telemetry after their
durable destination verification. Each JSON file has `version: 1`,
`robot_id`, `source` (`exporter` or `collector`), `observed_at_ms` and
`data`. Exporter data optionally includes `last_published_ms` (successful publication journal time)
and `error_history` (up to eight failures, latest first). It has `last_export_ms` (nullable), `queued` (null if unobservable), `capacity`
and `last_error`. Collector data has `receipt` (null or an object with
`verified_at_ms` and `captured_at_ms`) and `last_error`. All times are Unix
milliseconds. Use null for an unavailable observation's data. Use null or
`{"at_ms": ..., "reason": "short operator-facing reason"}` for the last error.
Only ship sanitized reasons. Use separate trusted output paths for robot
observations and destination receipts.

### Controller identity and encoder health on Live Fleet

Set `KIRRA_CONTROLLER_REPORT_DIR` on the console server to a private, absolute
directory of per-robot JSON reports. The same-origin GET /api/fleet-controllers
uses the Live Fleet access boundary. Give the publisher write access and the
console read access. Run the observer alongside the serial owner on the Jetson.
For a console on another host, mount the report directory or deliver the small
JSON files atomically into its directory; keep both host clocks synchronized.
Never point this directory at firmware, provision records or bench build trees.

For the R2, these commands use the recorded physical capture, then start a
passive observer for subsequent LAB3 sessions. Run from the branch checkout
as the bridge user. Supply the MCU label from the board's commissioning record.
Omitting it on an unconfigured robot displays “MCU unknown”.

```bash
dir="$HOME/.local/state/kirra/controllers"
bench="$HOME/kirra-pr1583-bridge-izju1bc2"
python3 robot/controller_report.py --output-dir "$dir" --robot-id r2-bench \
  --mcu STM32F103 --doctor-report "$bench/doctor-live.json" \
  --bridge-log "$bench/attempt-3.log"
python3 robot/controller_report.py --output-dir "$dir" --robot-id r2-bench --watch
```

Doctor supplies the firmware identity and observed capabilities. A receipt from
an earlier run, including a saved live Doctor result, always starts with
unobserved health. For an active LAB3 bench bridge, the observer checks the
port holder, session, pinned READY and advancing encoder samples. The interval
mean and longest completed gap cover the displayed session sample count and
use the bridge's host arrival timestamps. Report age uses the last sample's
log-write time. A 250 ms report silence is stale while an observer heartbeat
is fresh. Closing the bridge clears live health; a missing observer heartbeat
expires after one second. The last identity and measured window stay visible.
The panel polls twice a second while configured. These times describe operator
telemetry; the panel cannot authorize motion. Stock Doctor observations can
supply identity and capabilities; this observer monitors live cadence for LAB3.

### Snapper on Live Fleet

A board running the Snapper drive bench or driving firmware is reported by its own monitor, which
replaces `controller_report.py --watch` while it runs. Stop `kirra-consumer.service`
first: the monitor holds the motor port, and never sends a motion command.

Update the console before starting the monitor. A console built before Snapper
support rejects its report, and the robot's controller entry disappears from the page.
Reports from a LAB3 board display as before.

```bash
python3 robot/snapper_monitor.py --output-dir "$dir" --robot-id r2-bench \
  --mcu STM32F103 --sha256 "$image_sha256" --provision "$provision_record"
```

The board proves its identity with its key and names the image it runs. The monitor
refuses any image other than `--sha256`. The panel shows the firmware version, boot,
image digest, report health, battery voltage, motion sensor state and stop key. Boot,
digest and timing are under Details, for LAB3 boards too. The driving firmware adds its
state, each fault in plain words, its speed and whether its motors are locked. Readings
disappear when reports stop. The battery scale is not yet checked against a
multimeter. Kirra Doctor's `controller` module reports the same session. The provision
record is a secret: keep it out of the report directory.

### Live Fleet compute

Set `KIRRA_COMPUTE_REPORT_DIR` on the console to an absolute, readable directory
of local reports, with one trusted publisher per robot ID. On the Jetson,
run the publisher as the normal login user. For example, from the checkout:

```sh
state="$HOME/.local/state/kirra-compute"
mkdir -p -m 700 "$state"
sudo nvbootctrl dump-slots-info > "$state/this-boot.txt"
python3 robot/compute_report.py --robot-id r2-bench --output-dir "$state" \
  --boot-info-file "$state/this-boot.txt" --watch
```

Refresh the optional slot dump after each reboot. Without the file, the reporter
tries the read-only command with its own permissions. Model and L4T come from
device-tree and the NVIDIA release file. Bootloader and JetPack are displayed
only when observed. Health values come from new tegrastats lines, including
instantaneous input power and shared host RAM. A zero GPU reading is valid.
The panel reports sample freshness, independent of controller or fleet posture.

For an isolated R2 acceptance test, start a second console from this checkout
with the same compute report directory and a separate loopback port. With no
continuous compute reporter writing to the test directory, run
`robot/test_compute_bench.py` as shown by its `--help`. The test publishes an
actual sample, checks it through the API, waits for expiry and compares the
retained model, L4T release, bootloader and slot. It leaves the last report on
disk. Start the reporter with `--watch` afterwards for continuing observations.
