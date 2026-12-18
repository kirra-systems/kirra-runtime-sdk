"""
world_sightings_core — the PURE core of the camera → Kirra World recorder.

`camera_detect` publishes what the camera sees this frame (ego-frame
`targets`). `world_sightings` turns those into sighting records for the Kirra
World inbox, so "where is the red …?" can be answered later from memory
(`KIRRA-WM-SIGHTING-001`). This module holds every decision; the node only
moves messages and files. Stdlib only, host-tested in
`test/test_world_sightings_core.py`.

What it decides, and what it deliberately leaves to the writer:

* It PAIRS a detection frame with the localized pose closest in time. It does
  not judge the pair: map identity, pose skew, the score floor and the place
  snap are `kirra_world::sighting::decide_sighting`'s, run by
  `world_sighting_writer`. Recording a pair the writer would refuse costs one
  refused line; guessing here would be a second, drifting copy of the rules.
* It REFUSES what it cannot faithfully describe: an unusable or unstamped
  camera frame (the detector did not look), a target with a missing or
  non-finite field, a pose that is not in the configured map frame, or no
  localized pose near the frame. Nothing is ever recorded with a guessed pose.
* It THROTTLES: at most one record per label per `min_interval_ms`. A camera
  at 30 fps would otherwise write 30 identical facts a second.
* It BATCHES records into `*.jsonl` files and publishes each by an atomic
  rename, so the drain never reads a half-written file.

🔴 Honest labels: `camera_detect`'s classical tier grounds COLOUR, not nouns,
   so its labels are colour terms ("red"). They are recorded as they are.
   Calling a red blob a "red cup" would be writing a fact the robot never
   observed.

🔴 No actuation: this module and its node only read perception and write
   files. Memory is never an input to motion.
"""

from __future__ import annotations

import json
import math
import os
from bisect import bisect_left
from collections import deque
from dataclasses import dataclass
from typing import Deque, Dict, List, Optional, Tuple

# The localization value the writer reads for a map-frame pose.
MAP_LOCALIZED = "map_localized"


@dataclass(frozen=True)
class MapPose:
    """A localized pose of the robot base in the map frame."""

    x_m: float
    y_m: float
    heading_rad: float
    at_ms: int


def yaw_from_quaternion(x: float, y: float, z: float, w: float) -> float:
    return math.atan2(2.0 * (w * z + x * y), 1.0 - 2.0 * (y * y + z * z))


def pose_from_odometry(
    frame_id: str,
    child_frame_id: str,
    map_id: str,
    base_frame: str,
    position: Tuple[float, float],
    orientation: Tuple[float, float, float, float],
    stamp_ms: int,
) -> Optional[MapPose]:
    """A localized `nav_msgs/Odometry` sample → `MapPose`, or `None`.

    The same contract `occy_doer` applies to its destination pose: the header
    names the map, the child is the robot base, every number is finite, the
    quaternion is unit, the stamp is positive. Wheel odometry in `odom` is
    refused — it cannot say where in the map the robot is.
    """
    if not map_id or frame_id != map_id or child_frame_id != base_frame:
        return None
    x, y = position
    qx, qy, qz, qw = orientation
    if not all(math.isfinite(v) for v in (x, y, qx, qy, qz, qw)):
        return None
    if abs(qx * qx + qy * qy + qz * qz + qw * qw - 1.0) > 1e-3:
        return None
    if not _is_stamp(stamp_ms) or stamp_ms == 0:
        return None
    return MapPose(float(x), float(y), yaw_from_quaternion(qx, qy, qz, qw), int(stamp_ms))


class PoseHistory:
    """A short, time-ordered history of localized poses."""

    def __init__(self, keep_ms: int):
        if keep_ms <= 0:
            raise ValueError("keep_ms must be positive")
        self._keep_ms = keep_ms
        self._poses: Deque[MapPose] = deque()

    def add(self, pose: MapPose) -> None:
        # A stamp that goes backwards means the source restarted or the clock
        # stepped: the history no longer describes one timeline, so start over.
        if self._poses and pose.at_ms < self._poses[-1].at_ms:
            self._poses.clear()
        # A re-published sample (same stamp) replaces the last one: appending
        # it would grow the history without bound, since age never evicts it.
        if self._poses and pose.at_ms == self._poses[-1].at_ms:
            self._poses[-1] = pose
            return
        self._poses.append(pose)
        while self._poses and pose.at_ms - self._poses[0].at_ms > self._keep_ms:
            self._poses.popleft()

    def clear(self) -> None:
        self._poses.clear()

    def latest_ms(self) -> Optional[int]:
        return self._poses[-1].at_ms if self._poses else None

    def __len__(self) -> int:
        return len(self._poses)

    def nearest(self, at_ms: int, max_skew_ms: int) -> Optional[MapPose]:
        """The pose closest to `at_ms`, if one is within `max_skew_ms`."""
        if not self._poses:
            return None
        stamps = [p.at_ms for p in self._poses]
        i = bisect_left(stamps, at_ms)
        best = None
        for j in (i - 1, i):
            if 0 <= j < len(stamps):
                if best is None or abs(stamps[j] - at_ms) < abs(best.at_ms - at_ms):
                    best = self._poses[j]
        if best is None or abs(best.at_ms - at_ms) > max_skew_ms:
            return None
        return best


def _is_stamp(v) -> bool:
    return isinstance(v, int) and not isinstance(v, bool) and v >= 0


def _finite(v) -> bool:
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        return False
    try:
        return math.isfinite(float(v))
    except OverflowError:  # a JSON integer too large for a float
        return False


def frame_to_records(
    frame: dict,
    poses: PoseHistory,
    map_id: str,
    pose_frame: str,
    max_pose_skew_ms: int,
    calibration: Optional[str],
) -> Tuple[List[dict], Dict[str, int]]:
    """One `camera_detect` frame → sighting records, plus a tally of drops.

    `pose_frame` is the frame id the writer's config names for the map
    (`"frame"` there, usually `"map"`); the pose is in it.

    The tally names every target that did not become a record, by reason, so a
    recorder that records nothing can say why.
    """
    drops: Dict[str, int] = {}

    def drop(reason: str, n: int = 1) -> None:
        drops[reason] = drops.get(reason, 0) + n

    targets = frame.get("targets") if isinstance(frame, dict) else None
    targets = targets if isinstance(targets, list) else []
    if not isinstance(frame, dict) or frame.get("usable") is not True:
        drop("frame_unusable", max(1, len(targets)))
        return [], drops
    stamp = frame.get("stamp_ms")
    if not _is_stamp(stamp) or stamp == 0:
        drop("frame_unstamped", max(1, len(targets)))
        return [], drops
    if not targets:
        return [], drops
    pose = poses.nearest(stamp, max_pose_skew_ms)
    if pose is None:
        drop("no_localized_pose", len(targets))
        return [], drops
    records = []
    for t in targets:
        if not isinstance(t, dict):
            drop("target_malformed")
            continue
        label = t.get("label")
        if not isinstance(label, str) or not label.strip():
            drop("target_malformed")
            continue
        x, y, score = t.get("x"), t.get("y"), t.get("confidence")
        if not (_finite(x) and _finite(y) and _finite(score)):
            drop("target_malformed")
            continue
        records.append({
            "label": label.strip(),
            "x_m": float(x),
            "y_m": float(y),
            "score": float(score),
            "calibration": calibration,
            "seen_at_ms": stamp,
            "pose": {
                "x_m": pose.x_m,
                "y_m": pose.y_m,
                "heading_rad": pose.heading_rad,
                "at_ms": pose.at_ms,
                "map": map_id,
                "frame": pose_frame,
                "localization": MAP_LOCALIZED,
            },
        })
    return records, drops


class PendingFrames:
    """Detection frames waiting for the localized pose that matches them.

    Localization often arrives a little after the camera frame it should be
    paired with. A frame is therefore held until a pose at or after its stamp
    has arrived (then `nearest` has seen both sides of it), and only then
    paired or refused. The queue is bounded: past `max_frames` the oldest
    frame is refused as `pose_timeout`, so a localizer that stops publishing
    cannot grow memory.
    """

    def __init__(self, max_frames: int):
        if max_frames <= 0:
            raise ValueError("max_frames must be positive")
        self._max = max_frames
        self._frames: Deque[dict] = deque()

    def __len__(self) -> int:
        return len(self._frames)

    def add(self, frame, poses: "PoseHistory", map_id: str, pose_frame: str,
            max_pose_skew_ms: int, calibration: Optional[str]):
        """Queue a frame, then resolve whatever is ready. Returns (records, drops)."""
        stamp = frame.get("stamp_ms") if isinstance(frame, dict) else None
        if (isinstance(frame, dict) and frame.get("usable") is True and _is_stamp(stamp)
                and stamp > 0 and frame.get("targets")):
            self._frames.append(frame)
            records: List[dict] = []
            drops: Dict[str, int] = {}
            while len(self._frames) > self._max:
                old = self._frames.popleft()
                _merge(drops, {"pose_timeout": max(1, len(old.get("targets") or []))})
            r, d = self.resolve(poses, map_id, pose_frame, max_pose_skew_ms, calibration)
            records.extend(r)
            _merge(drops, d)
            return records, drops
        # Nothing to wait for: judge it now (unusable, unstamped or empty).
        return frame_to_records(frame, poses, map_id, pose_frame, max_pose_skew_ms,
                                calibration)

    def resolve(self, poses: "PoseHistory", map_id: str, pose_frame: str,
                max_pose_skew_ms: int, calibration: Optional[str]):
        """Pair every queued frame that a pose has caught up with."""
        records: List[dict] = []
        drops: Dict[str, int] = {}
        latest = poses.latest_ms()
        while self._frames and latest is not None and latest >= self._frames[0]["stamp_ms"]:
            r, d = frame_to_records(self._frames.popleft(), poses, map_id, pose_frame,
                                    max_pose_skew_ms, calibration)
            records.extend(r)
            _merge(drops, d)
        return records, drops

    def clear(self) -> Dict[str, int]:
        """Localization was lost: nothing queued can be placed."""
        n = sum(max(1, len(f.get("targets") or [])) for f in self._frames)
        self._frames.clear()
        return {"no_localized_pose": n} if n else {}


def _merge(into: Dict[str, int], more: Dict[str, int]) -> None:
    for k, n in more.items():
        into[k] = into.get(k, 0) + n


class LabelThrottle:
    """At most one record per label per `min_interval_ms` of SEEN time."""

    def __init__(self, min_interval_ms: int):
        if min_interval_ms < 0:
            raise ValueError("min_interval_ms must be non-negative")
        self._min = min_interval_ms
        self._last: Dict[str, int] = {}

    def admit(self, label: str, seen_at_ms: int) -> bool:
        last = self._last.get(label)
        # A stamp behind the last admitted one (clock step, replayed bag) is
        # admitted and becomes the new reference rather than muting the label.
        if last is not None and 0 <= seen_at_ms - last < self._min:
            return False
        self._last[label] = seen_at_ms
        return True


class InboxBatcher:
    """Collects records into one `.jsonl.part` file; publishes by rename.

    A batch is published when it holds `max_lines` records or its first record
    is `max_age_ms` old (by the caller's monotonic clock), and on `close()`.
    Published names are unique (`<prefix>-<start_ms>-<seq>.jsonl`) because the
    writer's replay identity includes the file path: reusing a name would make
    new sightings look like a replay of old ones.
    """

    def __init__(self, inbox: str, prefix: str, max_lines: int, max_age_ms: int):
        if not os.path.isdir(inbox):
            raise ValueError(f"inbox {inbox!r} is not a directory")
        if max_lines <= 0 or max_age_ms <= 0:
            raise ValueError("max_lines and max_age_ms must be positive")
        self._inbox = inbox
        self._prefix = prefix
        self._max_lines = max_lines
        self._max_age_ms = max_age_ms
        self._seq = 0
        self._part: Optional[str] = None
        self._lines = 0
        self._opened_mono_ms = 0
        self._name = ""

    def add(self, record: dict, wall_ms: int, mono_ms: int) -> Optional[str]:
        if self._part is None:
            self._seq += 1
            self._name = f"{self._prefix}-{wall_ms}-{self._seq}.jsonl"
            self._part = os.path.join(self._inbox, self._name + ".part")
            self._lines = 0
            self._opened_mono_ms = mono_ms
            self._create_group_readable(self._part)
        with open(self._part, "a", encoding="utf-8") as f:
            f.write(json.dumps(record, separators=(",", ":"), allow_nan=False) + "\n")
        self._lines += 1
        return self.tick(mono_ms)

    def _create_group_readable(self, path: str) -> None:
        """Create the batch readable by the inbox's group, whatever our umask.

        The writer runs as the inbox owner's group, not as this producer; a
        batch it cannot read would be moved to `failed/`. A chown to a group
        this process is not in fails loudly rather than leaving the batch
        unreadable.
        """
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o640)
        try:
            os.fchmod(fd, 0o640)
            gid = os.stat(self._inbox).st_gid
            if os.fstat(fd).st_gid != gid:
                os.fchown(fd, -1, gid)
        finally:
            os.close(fd)

    def tick(self, mono_ms: int) -> Optional[str]:
        """Publish the open batch if it is full or old enough."""
        if self._part is None:
            return None
        if self._lines >= self._max_lines or mono_ms - self._opened_mono_ms >= self._max_age_ms:
            return self._publish()
        return None

    def close(self) -> Optional[str]:
        return self._publish() if self._part is not None else None

    def _publish(self) -> str:
        assert self._part is not None
        with open(self._part, "a", encoding="utf-8") as f:
            f.flush()
            os.fsync(f.fileno())
        final = os.path.join(self._inbox, self._name)
        os.replace(self._part, final)
        self._part = None
        return final
