"""Read-only ROS 2 preflight for the Parko control input. Never publishes."""

import argparse
import json
import math
import os
import time


def check_sample(message, expected, now_ms, previous):
    """Check the stock policy node's stamped input contract."""
    obj = json.loads(message)
    if not isinstance(obj, dict):
        raise ValueError("expected a JSON object")
    stamp = obj.get("stamp_ms")
    if type(stamp) is not int or stamp <= previous or not 0 <= now_ms - stamp <= 200:
        raise ValueError("missing, repeated, future or stale stamp_ms")
    values = obj.get("data")
    if not isinstance(values, list) or len(values) != expected or not values:
        raise ValueError("data length differs from the policy input")
    for value in values:
        if type(value) not in (int, float) or not abs(value) <= 3.4028234663852886e38:
            raise ValueError("data must contain only finite f32 values")
    return stamp


def check_publishers(endpoints, reliable):
    if len(endpoints) != 1:
        raise ValueError(f"expected one publisher, found {len(endpoints)}")
    pub = endpoints[0]
    if pub.topic_type != "std_msgs/msg/String" or pub.qos_profile.reliability != reliable:
        raise ValueError("expected a reliable std_msgs/msg/String publisher")
    return pub.node_namespace, pub.node_name, bytes(pub.endpoint_gid)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--elements", type=int, required=True,
                        help="number of floats required by the deployed policy model")
    args = parser.parse_args()
    topic = os.environ.get("PARKO_STAMPED_SENSOR_TOPIC", "")
    if args.elements < 1 or not topic.startswith("/") or topic.startswith("//"):
        parser.error("set an absolute PARKO_STAMPED_SENSOR_TOPIC and positive --elements")

    import rclpy
    from rclpy.qos import ReliabilityPolicy
    from std_msgs.msg import String

    rclpy.init(args=[])
    node = rclpy.create_node("parko_input_preflight", enable_rosout=False)
    samples = []
    arrivals = []

    def observe(msg):
        arrival = time.monotonic()
        stamp = check_sample(msg.data, args.elements, time.time_ns() // 1_000_000,
                             samples[-1] if samples else 0)
        samples.append(stamp)
        arrivals.append(arrival)

    def publisher():
        return check_publishers(node.get_publishers_info_by_topic(topic),
                                ReliabilityPolicy.RELIABLE)

    try:
        node.create_subscription(String, topic, observe, 1)
        deadline = time.monotonic() + 10
        while not node.count_publishers(topic) and time.monotonic() < deadline:
            rclpy.spin_once(node, timeout_sec=0.1)
        source = publisher()
        while len(samples) < 50 and time.monotonic() < deadline:
            rclpy.spin_once(node, timeout_sec=0.1)
            if publisher() != source:
                raise ValueError("publisher changed during sampling")
        if len(samples) < 50:
            raise ValueError("fewer than 50 valid samples in 10 seconds")
        gap = max(b - a for a, b in zip(arrivals, arrivals[1:]))
        if not math.isfinite(gap) or gap > 0.050:
            raise ValueError(f"observed {gap * 1000:.1f} ms gap exceeds 50 ms tick")
        print(f"PASS input only: {topic}, {source[:2]}, {len(samples)} samples, "
              f"max observed gap {gap * 1000:.1f} ms")
    except (ValueError, OverflowError) as exc:
        raise SystemExit(f"FAIL {topic}: {exc}") from exc
    finally:
        node.destroy_node()
        rclpy.shutdown()


if __name__ == "__main__":
    main()
