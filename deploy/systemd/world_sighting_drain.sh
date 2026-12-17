#!/usr/bin/env bash
#
# Drain the Kirra World sighting inbox once (run by
# kirra-world-sighting-writer.service; installed to /opt/kirra by
# deploy/systemd/install_world.sh).
#
# For each completed `*.jsonl` file in the inbox, oldest first:
#   * the writer exits 0  -> the file moves to done/<stamp>/   (its tally is
#                            logged; refused lines are an outcome, not a failure)
#   * the writer exits !0 -> the file moves to failed/<stamp>/ and the drain
#                            exits 1, so the failure shows in `systemctl status`.
#
# A failed file is moved, never retried in place, so a bad file cannot spin
# the .path trigger. The file keeps its NAME inside a per-drain subdirectory:
# the writer's replay identity includes the input path, so moving
# failed/<stamp>/name.jsonl back to inbox/name.jsonl restores exactly the
# identity its already-committed lines were written under, and they are
# skipped rather than recorded twice.
#
# Archives are bounded by age: each drain deletes done/ subdirectories older
# than KIRRA_WORLD_DONE_KEEP_DAYS and failed/ ones older than
# KIRRA_WORLD_FAILED_KEEP_DAYS (a longer recovery window).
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
done_keep="$(need KIRRA_WORLD_DONE_KEEP_DAYS)"
failed_keep="$(need KIRRA_WORLD_FAILED_KEEP_DAYS)"
for v in "$done_keep" "$failed_keep"; do
  [[ "$v" =~ ^[1-9][0-9]*$ ]] || { echo "world_sighting_drain: keep-days must be a positive integer, got '$v'" >&2; exit 1; }
done

root="$(dirname "$inbox")"
done_dir="$root/done"
failed_dir="$root/failed"
mkdir -p "$done_dir" "$failed_dir"

# Age out old archives first, so a drain with nothing to do still prunes.
find "$done_dir" -mindepth 1 -maxdepth 1 -type d -mtime +"$((done_keep - 1))" -exec rm -rf -- {} +
find "$failed_dir" -mindepth 1 -maxdepth 1 -type d -mtime +"$((failed_keep - 1))" -exec rm -rf -- {} +

shopt -s nullglob
files=("$inbox"/*.jsonl)
if [[ ${#files[@]} -eq 0 ]]; then
  exit 0
fi
# Oldest first, so sightings land in the order they were produced.
mapfile -t files < <(ls -1tr -- "${files[@]}")

# One subdirectory per drain: a re-used file name never overwrites an
# earlier archive, and the name itself is kept (see the replay note above).
stamp="$(date -u +%Y%m%dT%H%M%S%N)"
status=0
for f in "${files[@]}"; do
  [[ -f "$f" ]] || continue
  name="$(basename -- "$f")"
  if "$writer" "$f"; then
    mkdir -p "$done_dir/$stamp"
    mv -- "$f" "$done_dir/$stamp/$name"
  else
    mkdir -p "$failed_dir/$stamp"
    mv -- "$f" "$failed_dir/$stamp/$name"
    echo "world_sighting_drain: $name failed; moved to $failed_dir/$stamp/$name (move it back to $inbox/$name once fixed)" >&2
    status=1
  fi
done
exit "$status"
