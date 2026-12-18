#!/usr/bin/env python3
"""Host tests for verdict_latency.py's pure helpers (no verifier, no network)."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verdict_latency as v  # noqa: E402

METRICS = """# HELP kirra_actuator_envelope_duration_seconds x
# TYPE kirra_actuator_envelope_duration_seconds histogram
kirra_actuator_envelope_duration_seconds_bucket{node_id="n",le="0.0005"} 2
kirra_actuator_envelope_duration_seconds_bucket{node_id="n",le="0.001"} 5
kirra_actuator_envelope_duration_seconds_bucket{node_id="n",le="+Inf"} 7
kirra_actuator_envelope_duration_seconds_sum{node_id="n"} 0.004
kirra_actuator_envelope_duration_seconds_count{node_id="n"} 7
kirra_other_bucket{le="1"} 99
"""


class PercentileTests(unittest.TestCase):
    def test_nearest_rank_reports_an_observed_value(self):
        vals = list(range(1, 101))
        self.assertEqual(v.percentile(vals, 50), 50)
        self.assertEqual(v.percentile(vals, 99), 99)
        self.assertEqual(v.percentile(vals, 99.9), 100)
        self.assertEqual(v.percentile(vals, 100), 100)

    def test_small_and_empty(self):
        self.assertIsNone(v.percentile([], 50))
        self.assertEqual(v.percentile([7], 99.9), 7)
        self.assertEqual(v.percentile([1, 2], 0), 1)

    def test_summarize(self):
        s = v.summarize([5, 1, 3])
        self.assertEqual((s["n"], s["min"], s["max"], s["p50"]), (3, 1, 5, 3))
        self.assertEqual(v.summarize([]), {"n": 0})


class HistogramTests(unittest.TestCase):
    def test_parse_only_the_envelope_histogram(self):
        h = v.parse_histogram(METRICS)
        self.assertEqual(h["buckets"], {"0.0005": 2.0, "0.001": 5.0, "+Inf": 7.0})
        self.assertEqual((h["count"], h["sum"]), (7.0, 0.004))

    def test_delta(self):
        before = v.parse_histogram(METRICS)
        after = v.parse_histogram(METRICS.replace("} 7\n", "} 17\n").replace("} 5\n", "} 9\n"))
        d = v.histogram_delta(before, after)
        self.assertEqual(d["buckets"]["+Inf"], 10.0)
        self.assertEqual(d["buckets"]["0.001"], 4.0)
        self.assertEqual(d["count"], 10.0)

    def test_failed_scrape_is_none_not_a_guess(self):
        self.assertIsNone(v.histogram_delta(None, v.parse_histogram(METRICS)))
        self.assertIsNone(v.histogram_delta(v.parse_histogram(""), v.parse_histogram(METRICS)))


class EvidenceClassTests(unittest.TestCase):
    def test_jetson_is_target_indicative_never_wcet(self):
        self.assertEqual(v.evidence_class("NVIDIA Jetson Orin NX Engineering Reference"),
                         "TARGET-INDICATIVE")
        self.assertEqual(v.evidence_class("x86 box"), "HOST-INDICATIVE")
        self.assertEqual(v.evidence_class(None), "HOST-INDICATIVE")
        self.assertNotIn("WCET", v.evidence_class("Jetson"))


class RequestTests(unittest.TestCase):
    def test_bodies_carry_no_binding_or_epoch(self):
        for name in v.SCENARIOS:
            body = v.body_for(name).decode()
            self.assertNotIn("release_binding", body)
            self.assertNotIn("consumer_epoch", body)

    def test_mix_schedule_covers_all_three_arms(self):
        self.assertEqual(set(v.schedule(8, True)), {"allow", "clamp", "deny"})
        self.assertEqual(set(v.schedule(8, False)), {"allow"})
        self.assertEqual(len(v.schedule(5, True)), 5)

    def test_only_expected_verdicts_are_valid_samples(self):
        self.assertTrue(v.is_valid_sample("allow", "Allow"))
        self.assertTrue(v.is_valid_sample("clamp", "ClampLinear"))
        self.assertTrue(v.is_valid_sample("deny", "DenyBreach:INVALID_TIME_DELTA"))
        for scenario in v.SCENARIOS:
            self.assertFalse(v.is_valid_sample(scenario, "HTTP_503"))
            self.assertFalse(v.is_valid_sample(scenario, "HTTP_401"))
            self.assertFalse(v.is_valid_sample(scenario, "CONNECTION_FAILED"))
        self.assertFalse(v.is_valid_sample("allow", "ClampLinear"))

    def test_https_url_never_downgrades_to_plaintext(self):
        cls, host, port = v.connection_target("https://verifier.local")
        self.assertIs(cls, v.http.client.HTTPSConnection)
        self.assertEqual((host, port), ("verifier.local", 443))
        cls, _, port = v.connection_target("http://localhost:8090")
        self.assertIs(cls, v.http.client.HTTPConnection)
        self.assertEqual(port, 8090)
        with self.assertRaises(ValueError):
            v.connection_target("ftp://x")

    def test_action_of(self):
        self.assertEqual(v.action_of(200, b'{"action":"Allow"}'), "Allow")
        self.assertEqual(v.action_of(400, b'{"denied":true,"code":"X"}'), "DenyBreach:X")
        self.assertEqual(v.action_of(403, b'{}'), "HTTP_403")
        self.assertEqual(v.action_of(200, b'nope'), "UNPARSEABLE")


if __name__ == "__main__":
    unittest.main()
