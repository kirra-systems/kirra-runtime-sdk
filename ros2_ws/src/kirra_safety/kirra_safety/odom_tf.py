"""odom_tf — broadcast the motor consumer's /odom as the odom→base_link TF.

AMCL and slam_toolbox need `odom → base_link` on /tf; the consumer publishes
only the `/odom` topic (KIRRA_R2_ODOM_ENABLED). This node bridges the two
without touching the consumer. It cannot command motion.

    ros2 run kirra_safety odom_tf
    # params: odom_topic (/odom), odom_frame (odom), base_frame (base_link)
"""
from __future__ import annotations

import rclpy
from geometry_msgs.msg import TransformStamped
from nav_msgs.msg import Odometry
from rclpy.node import Node
from rclpy.qos import HistoryPolicy, QoSProfile, ReliabilityPolicy
from tf2_ros import TransformBroadcaster

from kirra_safety.odom_tf_core import odom_transform

SENSOR_QOS = QoSProfile(reliability=ReliabilityPolicy.BEST_EFFORT,
                        history=HistoryPolicy.KEEP_LAST, depth=10)


class OdomTf(Node):
    def __init__(self):
        super().__init__('odom_tf')
        self._frame = self.declare_parameter('odom_frame', 'odom').value
        self._child = self.declare_parameter('base_frame', 'base_link').value
        topic = self.declare_parameter('odom_topic', '/odom').value
        if not self._frame or not self._child:
            raise SystemExit('odom_tf: odom_frame and base_frame must be set')
        self._tf = TransformBroadcaster(self)
        self._counts = {}
        self.create_subscription(Odometry, topic, self._on_odom, SENSOR_QOS)
        self.create_timer(30.0, self._report)
        self.get_logger().info(f'broadcasting {self._frame} -> {self._child} from {topic}')

    def _on_odom(self, msg: Odometry):
        p, q = msg.pose.pose.position, msg.pose.pose.orientation
        stamp_ms = msg.header.stamp.sec * 1000 + msg.header.stamp.nanosec // 1_000_000
        tf, why = odom_transform(msg.header.frame_id, msg.child_frame_id,
                                 self._frame, self._child,
                                 (p.x, p.y), (q.x, q.y, q.z, q.w), stamp_ms)
        self._counts[why] = self._counts.get(why, 0) + 1
        if tf is None:
            return
        (tx, ty, tz), (qx, qy, qz, qw) = tf
        t = TransformStamped()
        t.header.stamp = msg.header.stamp
        t.header.frame_id = self._frame
        t.child_frame_id = self._child
        t.transform.translation.x, t.transform.translation.y = tx, ty
        t.transform.translation.z = tz
        (t.transform.rotation.x, t.transform.rotation.y,
         t.transform.rotation.z, t.transform.rotation.w) = qx, qy, qz, qw
        self._tf.sendTransform(t)

    def _report(self):
        self.get_logger().info(f'odom samples: {self._counts}')
        self._counts = {}


def main(args=None):
    rclpy.init(args=args)
    node = OdomTf()
    try:
        rclpy.spin(node)
    except KeyboardInterrupt:
        pass
    finally:
        node.destroy_node()
        rclpy.try_shutdown()


if __name__ == '__main__':
    main()
