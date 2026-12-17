#!/usr/bin/env bash
#
# Drain the Kirra World sighting inbox once (run by
# kirra-world-sighting-writer.service; installed to /opt/kirra by
# deploy/systemd/install_world.sh).
#
# For each completed `*.jsonl` file in the inbox, oldest first:
#   * the writer exits 0  -> the file moves to done/   (its tally is logged;
#                            refused lines are an outcome, not a failure)
#   * the writer exits !0 -> the file moves to failed/ and the drain exits 1,
#                            so the failure shows in `systemctl status`.
#
# A failed file is moved, never retried in place, so a bad file cannot spin
# the .path trigger. Replay is idempotent per record: after fixing the cause,
# move it back into the inbox.
#
# Every path comes from the unit's environment; none is defaulted.
set -euo pipefail

need() {
  local v="${!1:-}"
  [[ -n "$v" ]] || { echo "world_sighting_drain: $1 is required" >&2; exit 1; }
  printf '%s' "$v"
}

inbox="$(need KIRRA_WORLD_INBOX)"
writer="$(need KIRRA_SIGHTING_WRITER_BIN)"
need KIRRA_WORLD_DB >/dev/null
need KIRRA_SIGHTING_CONFIG >/dev/null

root="$(dirname "$inbox")"
done_dir="$root/done"
failed_dir="$root/failed"
mkdir -p "$done_dir" "$failed_dir"

shopt -s nullglob
files=("$inbox"/*.jsonl)
if [[ ${#files[@]} -eq 0 ]]; then
  exit 0
fi
# Oldest first, so sightings land in the order they were produced.
mapfile -t files < <(ls -1tr -- "${files[@]}")

status=0
for f in "${files[@]}"; do
  [[ -f "$f" ]] || continue
  # A timestamp prefix keeps a re-used file name from overwriting an earlier
  # one in done/ or failed/.
  dest_name="$(date -u +%Y%m%dT%H%M%S%N)-$(basename -- "$f")"
  if "$writer" "$f"; then
    mv -- "$f" "$done_dir/$dest_name"
  else
    echo "world_sighting_drain: $(basename -- "$f") failed; moved to $failed_dir/$dest_name" >&2
    mv -- "$f" "$failed_dir/$dest_name"
    status=1
  fi
done
exit "$status"
