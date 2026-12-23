import unittest
from unittest.mock import patch
import operator_report as op


class OperatorReportTest(unittest.TestCase):
    def test_motion_is_time_of_acceptance(self):
        r = op.motion({"intent": {"intent": "hold"}, "at_ms": 1000, "seq": 5}, "")
        self.assertEqual(r, "Hold accepted · 1970-01-01 00:00:01 UTC · #5")
        self.assertEqual(op.motion({}, ""), "No accepted request recorded")
        self.assertIn("Unavailable", op.motion({}, "HTTP 401"))
        self.assertIn("unknown", op.motion({"destination": {}}, ""))

    def test_verdict_is_independent(self):
        self.assertEqual(op.verdict({"last": None}, ""), "No verdict recorded")
        self.assertEqual(op.verdict({}, "HTTP 403"), "Unavailable · HTTP 403")
        self.assertEqual(op.verdict({"last": {"action": "DenyBreach", "deny_code": "TAJ_SUPERSEDED",
                                               "explanation": "Old frame"}}, ""),
                         "DenyBreach · TAJ_SUPERSEDED · Old frame")

    def test_older_mick_exposes_only_the_intent_feed(self):
        with patch.object(op, "get", side_effect=[({}, "HTTP 404"), ({"intent": None}, "")]) as get:
            self.assertEqual(op.latest_request(), "Intent feed · No accepted intent recorded")
            self.assertEqual([c.args[1] for c in get.call_args_list], ["/motion/last", "/intent/last"])
        with patch.object(op, "get", return_value=({}, "HTTP 401")) as get:
            self.assertEqual(op.latest_request(), "Unavailable · HTTP 401")
            get.assert_called_once()

    def test_only_explicit_narrator_error_means_unconfigured(self):
        with patch.object(op.http.client, "HTTPConnection") as conn:
            response = conn.return_value.getresponse.return_value
            response.status = 503
            response.read.return_value = b'{"error":"NARRATOR_NOT_CONFIGURED"}'
            self.assertEqual(op.verdict(*op.get(8102, "/narration/last")),
                             "Verdict reporting is not configured in Mick")
            response.read.return_value = b"upstream unavailable"
            self.assertEqual(op.verdict(*op.get(8102, "/narration/last")), "Unavailable · HTTP 503")

    def test_identity_from_the_running_endpoint(self):
        digest = "sha256:" + "a" * 64
        spec = ("Kirra verifier", None, 8090, "/ready", "ready")
        for data, error, version, build in [
                ({"service":"kirra-verifier","status":"ready","pkg_version":"2.0","build_id":digest}, "", "2.0", digest),
                ({"service":"kirra-verifier","status":"db_unavailable","pkg_version":"2.0","build_id":digest}, "HTTP 503", "2.0", digest),
                ({"status":"ready"}, "", None, None),
                ({"service":"mick","status":"ok","pkg_version":"1","build_id":digest}, "", None, None)]:
            with self.subTest(data=data), patch.object(op, "get", return_value=(data,error)):
                row = op.service(spec)
                self.assertEqual((row["version"], row["build_id"]), (version, build))

    def test_graph_observed_absent_and_unavailable(self):
        with patch.object(op.shutil, "which", return_value="ros2"), patch.object(op, "command") as run:
            run.return_value = "/parko/parko_detector\n"
            rows = {r["name"]: r["status"] for r in op.ros_rows()}
            self.assertEqual(rows["Parko detector"], "Seen on ROS graph")
            self.assertEqual(rows["Parko governor"], "Unobserved on ROS graph")
            run.return_value = None
            self.assertEqual(op.ros_rows()[0]["status"], "ROS graph unavailable")

    def test_taj_version_and_fault_even_if_unit_inactive(self):
        with patch.object(op, "command", return_value="LoadState=loaded\nActiveState=inactive\nSubState=dead"), \
             patch.object(op, "get", side_effect=[({"status":"ok","scan_liveness_terminal":True}, ""),
                                                 ({"service":"taj","pkg_version":"1.2.3"}, "")]):
            row = op.service(op.SERVICES[2])
        self.assertEqual(row["version"], "1.2.3")
        for value in ("inactive/dead", "Responding", "Terminal fault latched"):
            self.assertIn(value, row["status"])


if __name__ == "__main__":
    unittest.main()
