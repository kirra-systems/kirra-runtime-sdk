#!/usr/bin/env bash
#
# Remove the Kirra systemd services. Leaves /etc/kirra (your secrets) and
# /var/lib/kirra (the verifier DB and the Kirra World store) in place by default — pass --purge to delete them.
#
#   sudo deploy/systemd/uninstall.sh [--purge]
set -euo pipefail
[[ $EUID -eq 0 ]] || { echo "error: run as root (sudo)"; exit 1; }

PURGE=0
[[ "${1:-}" == "--purge" ]] && PURGE=1

systemctl disable --now kirra.target kirra-verifier.service kirra-planner.service kirra-taj.service kirra-mick.service kirra-mick-chat.service 2>/dev/null || true
rm -f /etc/systemd/system/kirra-verifier.service \
      /etc/systemd/system/kirra-planner.service \
      /etc/systemd/system/kirra-taj.service \
      /etc/systemd/system/kirra-mick.service \
      /etc/systemd/system/kirra-mick-chat.service \
      /etc/systemd/system/kirra.target
rm -rf /etc/systemd/system/kirra-verifier.service.d
# Kirra World (deploy/systemd/install_world.sh), if it was installed. The store
# itself is under /var/lib/kirra and goes only with --purge.
systemctl disable --now kirra-world-sighting-writer.path kirra-world-sighting-writer.service \
  kirra-world-explain.service kirra-world-retention.service 2>/dev/null || true
rm -f /etc/systemd/system/kirra-world-explain.service \
      /etc/systemd/system/kirra-world-retention.service \
      /etc/systemd/system/kirra-world-sighting-writer.service \
      /etc/systemd/system/kirra-world-sighting-writer.path \
      /etc/systemd/system/kirra-mick.service.d/20-kirra-world.conf \
      /etc/systemd/system/kirra-mick-chat.service.d/20-kirra-world.conf
rmdir /etc/systemd/system/kirra-mick.service.d /etc/systemd/system/kirra-mick-chat.service.d 2>/dev/null || true
rm -rf /opt/kirra
systemctl daemon-reload
echo "removed units + /opt/kirra binaries"

if [[ "$PURGE" == "1" ]]; then
  rm -rf /etc/kirra /var/lib/kirra
  echo "purged /etc/kirra (secrets) and /var/lib/kirra (DB)"
else
  echo "kept /etc/kirra (secrets) and /var/lib/kirra (DB) — pass --purge to remove them"
fi
