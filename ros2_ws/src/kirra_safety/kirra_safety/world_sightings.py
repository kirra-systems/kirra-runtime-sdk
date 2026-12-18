#!/usr/bin/env python3
"""
world_sightings — records what the camera sees into Kirra World (the thin hop).

Subscribes `camera_detect`'s detection frames and a localized
`nav_msgs/Odometry` pose, and drops sighting records into the Kirra World
inbox, where `kirra-world-sighting-writer` judges and records them. Every
decision lives in the pure core (`world_sightings_core.py`); this node only
moves messages and files.

    ros2 run kirra_safety world_sightings --ros-args \
      -p map_id:=home -p pose_topic:=/localization/odometry \
      -p inbox_dir:=/var/lib/kirra/world/inbox

`map_id`, `pose_topic` and `inbox_dir` have no defaults: a recorder that
guessed which map it is in would be writing where things are in the wrong
place. `map_id` must equal the `map` in the writer's sighting config, and
`pose_frame` (default `map`) its `frame`. The pose follows the same contract
as `occy_doer`'s destination pose: the Odometry header names `map_id`, the
child frame is `base_frame`, so one localizer feeds both.

🔴 Read-only on the robot: no publisher, no actuation path. Memory is never an
   input to motion.
"""

import json
import os
import time

import rclpy
from nav_msgs.msg import Odometry
from rclpy.node import Node
from rclpy.qos import HistoryPolicy, QoSProfile, ReliabilityPolicy
from std_msgs.msg import String

from kirra_safety.world_sightings_core import (
    InboxBatcher,
    LabelThrottle,
    PendingFrames,
    PoseHistory,
    pose_from_odometry,
)

SENSOR_QOS = QoSProfile(
    reliability=ReliabilityPolicy.BEST_EFFORT,
    history=HistoryPolicy.KEEP_LAST,
    depth=10,
)


def _stamp_ms(stamp) -> int:
    return stamp.sec * 1000 + stamp.nanosec // 1_000_000


class WorldSightings(Node):
    def __init__(self):
        super().__init__('world_sightings')
        self._map_id = self.declare_parameter('map_id', '').value
        pose_topic = self.declare_parameter('pose_topic', '').value
        inbox = self.declare_parameter('inbox_dir', '').value
        self._base_frame = self.declare_parameter('base_frame', 'base_link').value
        # The frame id the writer's sighting config names (its `"frame"`).
        self._pose_frame = self.declare_parameter('pose_frame', 'map').value
        detections_topic = self.declare_parameter(
            'detections_topic', '/camera_detect/detections').value
        self._skew_ms = int(self.declare_parameter('max_pose_skew_ms', 100).value)
        interval_ms = int(self.declare_parameter('min_interval_ms', 1000).value)
        max_lines = int(self.declare_parameter('batch_max_lines', 200).value)
        max_age_s = float(self.declare_parameter('batch_max_age_s', 10.0).value)
        calibration = self.declare_parameter('calibration', '').value
        self._calibration = calibration or None

        missing = [n for n, v in (('map_id', self._map_id), ('pose_topic', pose_topic),
                                  ('inbox_dir', inbox)) if not v]
        if missing:
            raise SystemExit(f'world_sightings: required parameter(s) not set: {missing}')

        self._poses = PoseHistory(keep_ms=max(2000, 4 * self._skew_ms))
        self._pending = PendingFrames(
            max_frames=int(self.declare_parameter('max_pending_frames', 30).value))
        self._throttle = LabelThrottle(interval_ms)
        self._batch = InboxBatcher(inbox, f'camera-{os.getpid()}', max_lines,
                                   int(max_age_s * 1000))
        self._drops = {}
        self._recorded = 0

        self.create_subscription(Odometry, pose_topic, self._on_pose, SENSOR_QOS)
        self.create_subscription(String, detections_topic, self._on_frame, SENSOR_QOS)
        self.create_timer(1.0, self._on_tick)
        self.create_timer(60.0, self._report)
        self.get_logger().info(
            f'recording sightings in map {self._map_id!r} from {detections_topic} '
            f'into {inbox}')

    def _on_pose(self, msg: Odometry):
        p, q = msg.pose.pose.position, msg.pose.pose.orientation
        pose = pose_from_odometry(
            msg.header.frame_id, msg.child_frame_id, self._map_id, self._base_frame,
            (p.x, p.y), (q.x, q.y, q.z, q.w), _stamp_ms(msg.header.stamp))
        if pose is None:
            # A sample outside the map frame means localization is not what
            # the recorder was told; nothing seen now can be placed.
            self._poses.clear()
            self._tally(self._pending.clear())
            return
        self._poses.add(pose)
        self._record(*self._pending.resolve(
            self._poses, self._map_id, self._pose_frame, self._skew_ms, self._calibration))

    def _on_frame(self, msg: String):
        try:
            frame = json.loads(msg.data)
        except ValueError:
            frame = None
        self._record(*self._pending.add(
            frame, self._poses, self._map_id, self._pose_frame, self._skew_ms,
            self._calibration))

    def _tally(self, drops):
        for k, n in drops.items():
            self._drops[k] = self._drops.get(k, 0) + n

    def _record(self, records, drops):
        self._tally(drops)
        now_wall, now_mono = int(time.time() * 1000), int(time.monotonic() * 1000)
        for r in records:
            if not self._throttle.admit(r['label'], r['seen_at_ms']):
                continue
            self._batch.add(r, now_wall, now_mono)
            self._recorded += 1

    def _on_tick(self):
        self._batch.tick(int(time.monotonic() * 1000))

    def _report(self):
        self.get_logger().info(f'sightings recorded={self._recorded} dropped={self._drops}')

    def close(self):
        self._batch.close()


def main(args=None):
    rclpy.init(args=args)
    node = WorldSightings()
    try:
        rclpy.spin(node)
    except KeyboardInterrupt:
        pass
    finally:
        node.close()
        node.destroy_node()
        rclpy.try_shutdown()


if __name__ == '__main__':
    main()
