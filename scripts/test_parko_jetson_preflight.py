"""Host checks for the read-only Parko sampler (no ROS dependency)."""

import json
import unittest
from types import SimpleNamespace

from parko_jetson_preflight import check_publishers, check_sample


class PreflightTests(unittest.TestCase):
    def test_boundary_and_replay(self):
        msg = '{"stamp_ms":100,"data":[0.2,-1]}'
        self.assertEqual(check_sample(msg, 2, 300, 99), 100)
        for now, previous in [(301, 0), (99, 0), (100, 100), (100, 101)]:
            with self.assertRaises(ValueError):
                check_sample(msg, 2, now, previous)

    def test_wrong_payload(self):
        for data in [[], [1], [True, 1], [None, 1], [1e100, 1], [float("nan"), 1]]:
            with self.assertRaises(ValueError):
                check_sample(json.dumps(dict(stamp_ms=1, data=data)), 2, 2, 0)
        for msg in ["null", "{}", "bad", '{"stamp_ms":true,"data":[1,2]}']:
            with self.assertRaises(ValueError):
                check_sample(msg, 2, 2, 0)

    def test_source_contract(self):
        pub = SimpleNamespace(topic_type="std_msgs/msg/String", node_namespace="/",
                              node_name="test", endpoint_gid=[1], qos_profile=SimpleNamespace(reliability=1))
        self.assertEqual(check_publishers([pub], 1), ("/", "test", bytes([1])))
        for pubs in [[], [pub, pub]]:
            with self.assertRaises(ValueError):
                check_publishers(pubs, 1)
        with self.assertRaises(ValueError):
            check_publishers([pub], 2)
        pub.topic_type = "std_msgs/msg/Float32MultiArray"
        with self.assertRaises(ValueError):
            check_publishers([pub], 1)


if __name__ == "__main__":
    unittest.main()
