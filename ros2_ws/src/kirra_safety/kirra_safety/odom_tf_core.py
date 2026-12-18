"""odom_tf_core — which wheel-odometry samples may become the odom→base transform.

Pure, no ROS. The node (`odom_tf.py`) broadcasts the transform; this decides
whether a sample is fit to broadcast.

AMCL and slam_toolbox read the robot's motion from TF (`odom → base`), not
from the `/odom` topic. The motor consumer publishes `/odom` but no TF, so
nothing tells the localizer how the robot moved. Broadcasting it from a
separate node keeps the safety-critical consumer unchanged.

A sample is refused (None) when its frames are not the expected ones, a
number is non-finite, the quaternion is not unit length, or the stamp is
missing. Planar: the broadcast keeps x, y and yaw and sets z, roll, pitch to
zero, matching what the consumer's Ackermann dead-reckoning can know.
"""
from __future__ import annotations

from typing import Optional, Sequence, Tuple

from kirra_safety.map_pose_relay_core import pose_from_parts, quaternion_from_yaw

Transform = Tuple[Tuple[float, float, float], Tuple[float, float, float, float]]


def odom_transform(frame_id: str, child_frame_id: str,
                   expect_frame: str, expect_child: str,
                   position: Sequence[float], orientation: Sequence[float],
                   stamp_ms: int) -> Tuple[Optional[Transform], str]:
    """((translation, rotation), "ok") or (None, reason)."""
    if not expect_frame or not expect_child:
        return None, "unconfigured"
    if frame_id != expect_frame:
        return None, "wrong_frame"
    if child_frame_id != expect_child:
        return None, "wrong_child"
    if not isinstance(stamp_ms, int) or stamp_ms <= 0:
        return None, "no_stamp"
    pose = pose_from_parts(position, orientation)
    if pose is None:
        return None, "invalid"
    return ((pose.x, pose.y, 0.0), quaternion_from_yaw(pose.yaw)), "ok"
