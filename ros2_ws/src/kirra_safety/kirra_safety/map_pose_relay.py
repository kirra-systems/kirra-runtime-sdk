"""map_pose_relay — publish the R2's map pose as Kirra's localized Odometry.

Inputs (all from the robot's own stack, nothing Kirra-specific):
  * wheel odometry, `nav_msgs/Odometry` in `odom_frame` (default `/odom`);
  * AMCL's `map_frame → odom_frame` transform on /tf;
  * AMCL's `/amcl_pose`, read only for its covariance (how sure it is),
    which is also published as the output's pose covariance.

Output: `nav_msgs/Odometry` on `output_topic` (default
`/localization/odometry`) with `header.frame_id = map_id` and
`child_frame_id = base_frame` — the contract `world_sightings` and
`occy_doer` already enforce. Published at the odometry rate, so it stays live
while the robot stands still (when `/amcl_pose` itself goes quiet).

Nothing is published while AMCL is not localized or not confident, or its
transform is stale: consumers see silence, and refuse (see
`map_pose_relay_core`). It cannot command motion.

Run (AMCL already up against a saved map):
    ros2 run kirra_safety map_pose_relay --ros-args \
      -p map_id:=r2-lab-v1 -p base_frame:=base_footprint
"""
from __future__ import annotations

import rclpy
from geometry_msgs.msg import PoseWithCovarianceStamped
from nav_msgs.msg import Odometry
from rclpy.duration import Duration
from rclpy.node import Node
from rclpy.qos import (DurabilityPolicy, HistoryPolicy, QoSProfile,
                       ReliabilityPolicy)
from rclpy.time import Time
from tf2_ros import Buffer, TransformListener

from kirra_safety.map_pose_relay_core import (
    RelayConfig,
    map_pose_covariance,
    pose_from_parts,
    position_std_m,
    quaternion_from_yaw,
    relay,
    twist_ok,
)

SENSOR_QOS = QoSProfile(reliability=ReliabilityPolicy.BEST_EFFORT,
                        history=HistoryPolicy.KEEP_LAST, depth=10)
# AMCL publishes /amcl_pose reliable + transient-local (latched).
AMCL_QOS = QoSProfile(reliability=ReliabilityPolicy.RELIABLE,
                      durability=DurabilityPolicy.TRANSIENT_LOCAL,
                      history=HistoryPolicy.KEEP_LAST, depth=1)


def _stamp_ms(stamp) -> int:
    return stamp.sec * 1000 + stamp.nanosec // 1_000_000


class MapPoseRelay(Node):
    def __init__(self):
        super().__init__('map_pose_relay')
        p = self.declare_parameter
        self._cfg = RelayConfig(
            map_id=p('map_id', '').value,
            odom_frame=p('odom_frame', 'odom').value,
            base_frame=p('base_frame', 'base_link').value,
            max_tf_age_ms=int(p('max_tf_age_ms', 500).value),
            max_tf_lead_ms=int(p('max_tf_lead_ms', 2000).value),
            max_position_std_m=float(p('max_position_std_m', 0.5).value),
        )
        self._map_frame = p('map_frame', 'map').value
        odom_topic = p('odom_topic', '/odom').value
        amcl_topic = p('amcl_pose_topic', '/amcl_pose').value
        out_topic = p('output_topic', '/localization/odometry').value
        problems = self._cfg.problems() + ([] if self._map_frame else ['map_frame is empty'])
        if problems:
            raise SystemExit(f'map_pose_relay: {problems}')

        self._tf = Buffer()
        self._tf_listener = TransformListener(self._tf, self)
        self._amcl_std = None
        self._amcl_cov = None
        self._counts = {}
        self._pub = self.create_publisher(Odometry, out_topic, SENSOR_QOS)
        self.create_subscription(Odometry, odom_topic, self._on_odom, SENSOR_QOS)
        self.create_subscription(PoseWithCovarianceStamped, amcl_topic, self._on_amcl, AMCL_QOS)
        self.create_timer(30.0, self._report)
        self.get_logger().info(
            f'relaying {self._map_frame}->{self._cfg.odom_frame} + {odom_topic} as '
            f'{out_topic} (map {self._cfg.map_id!r}, base {self._cfg.base_frame!r})')

    def _on_amcl(self, msg: PoseWithCovarianceStamped):
        cov = list(msg.pose.covariance)
        published = map_pose_covariance(cov) if msg.header.frame_id == self._map_frame else None
        # Both or neither: an AMCL report whose covariance cannot be published
        # honestly counts as "not localized", never as a zero-variance pose.
        self._amcl_cov = published
        self._amcl_std = position_std_m(cov) if published is not None else None

    def _map_T_odom(self):
        try:
            t = self._tf.lookup_transform(self._map_frame, self._cfg.odom_frame, Time(),
                                          timeout=Duration(seconds=0.0))
        except Exception:  # noqa: BLE001 - any TF failure means "not localized"
            return None, None
        tr, q = t.transform.translation, t.transform.rotation
        return (pose_from_parts((tr.x, tr.y), (q.x, q.y, q.z, q.w)),
                _stamp_ms(t.header.stamp))

    def _on_odom(self, msg: Odometry):
        pp, q = msg.pose.pose.position, msg.pose.pose.orientation
        map_T_odom, tf_ms = self._map_T_odom()
        pose, why = relay(self._cfg, msg.header.frame_id, msg.child_frame_id,
                          pose_from_parts((pp.x, pp.y), (q.x, q.y, q.z, q.w)),
                          _stamp_ms(msg.header.stamp), map_T_odom, tf_ms, self._amcl_std)
        if pose is not None and not twist_ok(
                (msg.twist.twist.linear.x, msg.twist.twist.linear.y, msg.twist.twist.linear.z),
                (msg.twist.twist.angular.x, msg.twist.twist.angular.y, msg.twist.twist.angular.z),
                list(msg.twist.covariance)):
            pose, why = None, 'odom_twist_invalid'
        cov = self._amcl_cov
        if pose is not None and cov is None:
            pose, why = None, 'not_localized'
        self._counts[why] = self._counts.get(why, 0) + 1
        if pose is None:
            return
        out = Odometry()
        out.header.stamp = msg.header.stamp
        out.header.frame_id = self._cfg.map_id
        out.child_frame_id = self._cfg.base_frame
        out.pose.pose.position.x, out.pose.pose.position.y = pose.x, pose.y
        (out.pose.pose.orientation.x, out.pose.pose.orientation.y,
         out.pose.pose.orientation.z, out.pose.pose.orientation.w) = quaternion_from_yaw(pose.yaw)
        out.pose.covariance = list(cov)
        out.twist = msg.twist  # body-frame velocity: same base frame (checked finite above)
        self._pub.publish(out)

    def _report(self):
        self.get_logger().info(f'map poses: {self._counts}')
        self._counts = {}


def main(args=None):
    rclpy.init(args=args)
    node = MapPoseRelay()
    try:
        rclpy.spin(node)
    except KeyboardInterrupt:
        pass
    finally:
        node.destroy_node()
        rclpy.try_shutdown()


if __name__ == '__main__':
    main()
