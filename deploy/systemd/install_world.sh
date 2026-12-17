#!/usr/bin/env bash
#
# Install Kirra World — the robot's memory of where things are — as systemd
# services, ALONGSIDE an existing Kirra stack (run deploy/systemd/install.sh
# first: it creates the `kirra` user and the Mick units this points at).
#
#   sudo deploy/systemd/install_world.sh
#
# What it does (idempotent; opt-in — install.sh never runs it):
#   1. checks the `kirra` user exists,
#   2. copies the three Kirra World binaries + the inbox drain script to
#      /opt/kirra/,
#   3. creates the store directory /var/lib/kirra/world (+ inbox/, done/,
#      failed/) and the config directory /etc/kirra/world,
#   4. installs the units, and a drop-in on kirra-mick + kirra-mick-chat that
#      points Mick at the explanation producer (KIRRA_WORLD_EXPLAIN_URL) —
#      ONLY those product units; no safety unit is touched (ADR-0039 Fence B),
#   5. enables + starts the explanation producer and the retention service,
#      enables the sighting inbox watch, and restarts Mick so it picks up
#      the URL.
#
# It does NOT write the sighting config: the place set and thresholds are a
# calibration of THIS robot's map, so they have no default. Until
# /etc/kirra/world/sighting_config.json exists the inbox watch stays inactive.
#
# Build the binaries first:
#   cargo build --release -p kirra-world-explain-service \
#     -p kirra-world-retention-service -p kirra-world-sighting-writer
set -euo pipefail
[[ $EUID -eq 0 ]] || { echo "error: run as root (sudo deploy/systemd/install_world.sh)"; exit 1; }

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
REL="${KIRRA_RELEASE_DIR:-$REPO/target/release}"
UNITS="$REPO/deploy/systemd"
OPT=/opt/kirra
WORLD=/var/lib/kirra/world
CONFDIR=/etc/kirra/world
CONFIG="$CONFDIR/sighting_config.json"
EXPLAIN_URL=http://127.0.0.1:8120

echo "== 1. kirra system user =="
id kirra &>/dev/null || {
  echo "error: no 'kirra' user — install the stack first: sudo deploy/systemd/install.sh"
  exit 1
}
echo "  user 'kirra' exists"

echo "== 2. binaries -> $OPT =="
declare -A SRC=(
  [world_explain_service]="$REL/world_explain_service"
  [world_retention_service]="$REL/world_retention_service"
  [world_sighting_writer]="$REL/world_sighting_writer"
)
for name in "${!SRC[@]}"; do
  [[ -x "${SRC[$name]}" ]] || {
    echo "error: missing ${SRC[$name]} — build it first:"
    echo "  cargo build --release -p kirra-world-explain-service -p kirra-world-retention-service -p kirra-world-sighting-writer"
    exit 1
  }
done
install -d -m 0755 "$OPT"
for name in "${!SRC[@]}"; do
  install -m 0755 "${SRC[$name]}" "$OPT/$name"
  echo "  installed $OPT/$name"
done
install -m 0755 "$UNITS/world_sighting_drain.sh" "$OPT/world_sighting_drain.sh"
echo "  installed $OPT/world_sighting_drain.sh"

echo "== 3. store + config directories =="
install -d -m 0750 -o kirra -g kirra /var/lib/kirra
install -d -m 0750 -o kirra -g kirra "$WORLD" "$WORLD/done" "$WORLD/failed"
# The inbox is group-writable so a producer in the kirra group can drop files;
# setgid so every file dropped there belongs to the kirra group the writer reads as.
install -d -m 2770 -o kirra -g kirra "$WORLD/inbox"
install -d -m 0750 -o kirra -g kirra /etc/kirra "$CONFDIR"
install -m 0644 "$UNITS/world-sighting-config.example.json" "$CONFDIR/sighting_config.example.json"
install -m 0644 "$UNITS/world-camera-params.example.yaml" "$CONFDIR/camera_params.example.yaml"
echo "  $WORLD (inbox/, done/, failed/) and $CONFDIR"

echo "== 4. unit files + Mick drop-ins =="
for unit in kirra-world-explain.service kirra-world-retention.service \
            kirra-world-sighting-writer.service kirra-world-sighting-writer.path; do
  install -m 0644 "$UNITS/$unit" "/etc/systemd/system/$unit"
done
for mick in kirra-mick kirra-mick-chat; do
  dropin="/etc/systemd/system/$mick.service.d"
  install -d -m 0755 "$dropin"
  cat > "$dropin/20-kirra-world.conf" <<DROPIN
# Installed by deploy/systemd/install_world.sh. Points Mick at the Kirra World
# explanation producer so "where is X?" is answered from memory. Removing this
# file makes Mick say its memory isn't set up — never a guess.
[Service]
Environment=KIRRA_WORLD_EXPLAIN_URL=$EXPLAIN_URL
DROPIN
done
echo "  installed units + KIRRA_WORLD_EXPLAIN_URL drop-ins on kirra-mick, kirra-mick-chat"

echo "== 5. enable + start =="
systemctl daemon-reload
systemctl enable kirra-world-explain.service kirra-world-retention.service >/dev/null
# restart, not just start: on a re-install the new binaries and unit settings
# must replace the running processes.
systemctl restart kirra-world-explain.service kirra-world-retention.service
systemctl enable kirra-world-sighting-writer.path >/dev/null
systemctl start kirra-world-sighting-writer.path || true
for mick in kirra-mick kirra-mick-chat; do
  systemctl try-restart "$mick.service" || true
done

echo
echo "done — Kirra World is enabled on boot."
echo "  status:  systemctl status kirra-world-explain kirra-world-retention kirra-world-sighting-writer.path"
echo "  ask:     curl -s -X POST $EXPLAIN_URL/where-is/current -d '{\"name\":\"red mug\"}'"
if [[ -f "$CONFIG" ]]; then
  echo "  sightings: drop *.jsonl into $WORLD/inbox (write *.jsonl.part, then rename)"
else
  echo
  echo "  NEXT: the sighting writer needs this robot's place set. Copy and edit"
  echo "    sudo cp $CONFDIR/sighting_config.example.json $CONFIG"
  echo "  (place keys + map-frame coordinates + thresholds), then"
  echo "    sudo systemctl start kirra-world-sighting-writer.path"
fi
echo "  camera memory (detector + recorder): docs/hardware/KIRRA_WORLD_BRINGUP.md"
