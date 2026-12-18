"""map_pose_relay_core — AMCL's map→odom correction + wheel odometry → a map pose.

Pure functions, no ROS. The node (`map_pose_relay.py`) feeds them.

Why a relay. Kirra's consumers (`world_sightings`, `occy_doer` named
navigation) take a localized `nav_msgs/Odometry` whose header names the MAP
(`frame_id == map_id`) and whose child is the robot base. AMCL does not publish
that: it publishes `/amcl_pose` (a `PoseWithCovarianceStamped`, only when its
filter updates, so it goes silent while the robot stands still) and the
`map → odom` transform. The standard way to get a live map pose is to compose
that transform with the wheel odometry, which arrives at the odometry rate:

    map_T_base = map_T_odom ∘ odom_T_base

Fail-closed rules (every one returns None, so nothing is published):
* the odometry is not in the expected odom frame or not about the base frame;
* any number is non-finite, or a quaternion is not unit length;
* the map→odom correction is more than `max_tf_age_ms` older than the
  odometry sample (AMCL stopped), or more than `max_tf_lead_ms` newer (AMCL
  stamps its transform ahead by its `transform_tolerance`, ~1 s by default,
  so some lead is normal; a large one means the clocks disagree);
* the odometry twist (forwarded as the output's velocity) or its covariance
  is non-finite;
* AMCL has not reported a pose yet, or its position spread (1-sigma, the
  larger of x and y) exceeds `max_position_std_m` — "localized" has to mean
  confident, or the map frame is a guess.

Planar only: the R2 drives on a floor, so x, y and yaw are composed and z,
roll and pitch are dropped (the output quaternion is pure yaw). The output's
pose covariance is AMCL's x / y / yaw block (see `map_pose_covariance`), with
z / roll / pitch marked unknown, never the all-zero "exactly known" default.
"""
from __future__ import annotations

import math
from dataclasses import dataclass
from typing import Optional, Sequence, Tuple


@dataclass(frozen=True)
class Pose2D:
    x: float
    y: float
    yaw: float


@dataclass(frozen=True)
class RelayConfig:
    map_id: str
    odom_frame: str = "odom"
    base_frame: str = "base_link"
    max_tf_age_ms: int = 500
    max_tf_lead_ms: int = 2000
    max_position_std_m: float = 0.5

    def problems(self) -> list:
        out = []
        if not self.map_id:
            out.append("map_id is required (it names the map in every pose)")
        if not self.odom_frame or not self.base_frame:
            out.append("odom_frame and base_frame must be non-empty")
        for name in ("max_tf_age_ms", "max_tf_lead_ms"):
            v = getattr(self, name)
            if not (isinstance(v, int) and not isinstance(v, bool) and v > 0):
                out.append(f"{name} must be a positive integer")
        if not (math.isfinite(self.max_position_std_m) and self.max_position_std_m > 0):
            out.append("max_position_std_m must be positive")
        return out


def yaw_from_quaternion(qx: float, qy: float, qz: float, qw: float) -> float:
    return math.atan2(2.0 * (qw * qz + qx * qy), 1.0 - 2.0 * (qy * qy + qz * qz))


def quaternion_from_yaw(yaw: float) -> Tuple[float, float, float, float]:
    return (0.0, 0.0, math.sin(yaw / 2.0), math.cos(yaw / 2.0))


def _wrap(a: float) -> float:
    return math.atan2(math.sin(a), math.cos(a))


def pose_from_parts(position: Sequence[float],
                    orientation: Sequence[float]) -> Optional[Pose2D]:
    """(x, y[, z]) + (qx, qy, qz, qw) → Pose2D, or None if non-finite / not unit."""
    if len(position) < 2 or len(orientation) != 4:
        return None
    x, y = position[0], position[1]
    qx, qy, qz, qw = orientation
    if not all(isinstance(v, (int, float)) and math.isfinite(v)
               for v in (x, y, qx, qy, qz, qw)):
        return None
    if abs(qx * qx + qy * qy + qz * qz + qw * qw - 1.0) > 1e-3:
        return None
    return Pose2D(float(x), float(y), yaw_from_quaternion(qx, qy, qz, qw))


def compose(a: Pose2D, b: Pose2D) -> Pose2D:
    """a ∘ b: b expressed in a's parent frame (planar rigid transform)."""
    c, s = math.cos(a.yaw), math.sin(a.yaw)
    return Pose2D(a.x + c * b.x - s * b.y, a.y + s * b.x + c * b.y, _wrap(a.yaw + b.yaw))


def position_std_m(covariance: Sequence[float]) -> Optional[float]:
    """The larger 1-sigma of x and y from a row-major 6×6 pose covariance."""
    if len(covariance) != 36:
        return None
    vx, vy = covariance[0], covariance[7]
    if not all(isinstance(v, (int, float)) and math.isfinite(v) and v >= 0 for v in (vx, vy)):
        return None
    return math.sqrt(max(vx, vy))


# Covariance for an axis this planar relay does not estimate (z, roll,
# pitch): large, so a consumer that reads it treats the axis as unknown
# rather than as known exactly (an all-zero covariance claims certainty).
UNKNOWN_AXIS_VARIANCE = 1.0e6
_PLANAR = (0, 1, 5)  # x, y, yaw in the 6x6 (x, y, z, roll, pitch, yaw) order


def all_finite(values: Sequence[float]) -> bool:
    """True if every value is a finite real number (no NaN, no inf)."""
    return all(isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v)
               for v in values)


def twist_ok(linear: Sequence[float], angular: Sequence[float],
             covariance: Sequence[float]) -> bool:
    """The odometry twist is forwarded as-is, so it must be finite throughout
    (velocities and their 6x6 covariance) or the sample is refused."""
    return (len(linear) == 3 and len(angular) == 3 and len(covariance) == 36
            and all_finite(list(linear) + list(angular) + list(covariance)))


def map_pose_covariance(amcl_covariance: Sequence[float]) -> Optional[Tuple[float, ...]]:
    """The published pose covariance: AMCL's own x / y / yaw block, with the
    axes a floor robot does not estimate marked unknown.

    Why AMCL's block and not AMCL ⊕ odometry. AMCL's estimate already folds in
    the same wheel odometry (its motion model), so adding the odometry's
    covariance as if independent would double-count it. What AMCL does not
    cover is the odometry increment since its last filter update, and that is
    bounded by AMCL's own update thresholds (`update_min_d` / `update_min_a`,
    0.1 m and 0.2 rad in `r2_localization.launch.py`), so it is small next to
    the 0.5 m confidence gate. Refuses (None) a covariance that is the wrong
    size, non-finite, or has a negative x / y / yaw variance.
    """
    if len(amcl_covariance) != 36 or not all_finite(amcl_covariance):
        return None
    if any(amcl_covariance[i * 6 + i] < 0 for i in _PLANAR):
        return None
    out = [0.0] * 36
    for i in range(6):
        if i not in _PLANAR:
            out[i * 6 + i] = UNKNOWN_AXIS_VARIANCE
    for i in _PLANAR:
        for j in _PLANAR:
            out[i * 6 + j] = float(amcl_covariance[i * 6 + j])
    return tuple(out)


def relay(cfg: RelayConfig,
          odom_frame_id: str, odom_child_frame_id: str,
          odom_pose: Optional[Pose2D], odom_stamp_ms: int,
          map_T_odom: Optional[Pose2D], tf_stamp_ms: Optional[int],
          amcl_std_m: Optional[float]) -> Tuple[Optional[Pose2D], str]:
    """(map pose, "ok") or (None, reason). The reason is for logs and counters."""
    if odom_frame_id != cfg.odom_frame:
        return None, "odom_wrong_frame"
    if odom_child_frame_id != cfg.base_frame:
        return None, "odom_wrong_child"
    if odom_pose is None:
        return None, "odom_invalid"
    if not isinstance(odom_stamp_ms, int) or odom_stamp_ms <= 0:
        return None, "odom_no_stamp"
    if map_T_odom is None or tf_stamp_ms is None:
        return None, "no_map_transform"
    if odom_stamp_ms - tf_stamp_ms > cfg.max_tf_age_ms:
        return None, "map_transform_stale"
    if tf_stamp_ms - odom_stamp_ms > cfg.max_tf_lead_ms:
        return None, "map_transform_from_the_future"
    if amcl_std_m is None:
        return None, "not_localized"
    if amcl_std_m > cfg.max_position_std_m:
        return None, "localization_uncertain"
    return compose(map_T_odom, odom_pose), "ok"
