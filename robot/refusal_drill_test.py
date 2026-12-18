#!/usr/bin/env python3
"""Host tests for refusal_drill.py — the pure judges and builders only.

No network, ROS, robot or checker_probe binary: every PASS/FAIL decision the
drill makes on the floor is pinned here, including the ones that must FAIL
(an Allow at the requested speed, a denial with no verdict id, a checker that
refuses the in-corridor control, a consumer that refused for the wrong reason).
"""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import refusal_drill as d  # noqa: E402

VID = "0123456789abcdef0123456789abcdef"


class BuilderTests(unittest.TestCase):
    def test_actuator_body_carries_no_release_binding_or_epoch(self):
        body = d.actuator_body(5.0, 0.05)
        self.assertNotIn("release_binding", body)
        self.assertNotIn("consumer_epoch", body)
        self.assertEqual(body["linear_velocity_mps"], 5.0)

    def test_overspeed_is_far_above_the_r2_contract(self):
        # r2.max_speed 1.5 / odd_cap 1.0 (docs/CONTRACT_PROFILES.md)
        self.assertGreater(d.OVERSPEED_MPS, 1.5 * 3)

    def test_control_stays_on_centreline_and_departure_leaves_corridor(self):
        world = d.corridor_world()
        edge = world["left"][0][1]
        control = d.drift_trajectory(d.CORRIDOR_CONTROL_LATERAL_M)
        departure = d.drift_trajectory(d.CORRIDOR_DEPARTURE_LATERAL_M)
        self.assertTrue(all(p["y"] == 0.0 for p in control))
        self.assertGreater(departure[-1]["y"], edge + 0.5)
        self.assertEqual(len(control), len(departure))

    def test_world_uses_the_doer_r2_vehicle_block(self):
        self.assertEqual(d.corridor_world()["vehicle"]["wheelbase_m"], 0.229)
        self.assertEqual(d.corridor_world()["vehicle"]["class"], "r2")


class OverspeedJudgeTests(unittest.TestCase):
    def test_clamp_below_request_passes(self):
        ok, outcome, _ = d.judge_overspeed(
            200, {"action": "ClampLinear", "enforced_linear_velocity_mps": 0.025}, 5.0)
        self.assertTrue(ok)
        self.assertEqual(outcome, "BOUNDED")

    def test_lower_but_still_unsafe_speed_fails(self):
        # 5.0 -> 4.9 is "lower" but far above the contract: not a bound.
        ok, outcome, _ = d.judge_overspeed(
            200, {"action": "ClampLinear", "enforced_linear_velocity_mps": 4.9}, 5.0)
        self.assertFalse(ok)
        self.assertEqual(outcome, "NOT_BOUNDED")

    def test_default_bound_is_r2_accel_times_dt(self):
        self.assertAlmostEqual(d.DEFAULT_OVERSPEED_MAX_MPS, 0.025)

    def test_allow_at_requested_speed_fails(self):
        ok, outcome, _ = d.judge_overspeed(
            200, {"action": "Allow", "enforced_linear_velocity_mps": 5.0}, 5.0)
        self.assertFalse(ok)
        self.assertEqual(outcome, "NOT_BOUNDED")

    def test_deny_passes(self):
        ok, _, _ = d.judge_overspeed(400, {"denied": True, "code": "X"}, 5.0)
        self.assertTrue(ok)

    def test_200_without_enforced_value_fails_closed(self):
        ok, outcome, _ = d.judge_overspeed(200, {"action": "Allow"}, 5.0)
        self.assertFalse(ok)
        self.assertEqual(outcome, "UNPARSEABLE_200")

    def test_posture_block_is_not_a_refusal(self):
        # A 403 LockedOut never reached the kinematic gate: the drill must say
        # so rather than claim the envelope refused it.
        ok, outcome, _ = d.judge_overspeed(403, None, 5.0)
        self.assertFalse(ok)
        self.assertEqual(outcome, "NOT_EVALUATED")


class InvalidDtJudgeTests(unittest.TestCase):
    def test_deny_with_verdict_id_passes(self):
        ok, _, code = d.judge_invalid_dt(
            400, {"denied": True, "code": "INVALID_TIME_DELTA", "verdict_id": VID})
        self.assertTrue(ok)
        self.assertEqual(code, "INVALID_TIME_DELTA")

    def test_deny_for_another_reason_fails(self):
        ok, outcome, _ = d.judge_invalid_dt(
            400, {"denied": True, "code": "NAN_INF_DELTA_TIME", "verdict_id": VID})
        self.assertFalse(ok)
        self.assertEqual(outcome, "DENIED_OTHER")

    def test_deny_without_verdict_id_fails(self):
        ok, outcome, _ = d.judge_invalid_dt(400, {"denied": True, "code": "INVALID_TIME_DELTA"})
        self.assertFalse(ok)
        self.assertEqual(outcome, "DENIED_NO_VERDICT_ID")

    def test_malformed_verdict_id_fails(self):
        ok, _, _ = d.judge_invalid_dt(
            400, {"denied": True, "code": "INVALID_TIME_DELTA", "verdict_id": "ABC"})
        self.assertFalse(ok)

    def test_admitted_fails(self):
        ok, outcome, _ = d.judge_invalid_dt(200, {"action": "Allow"})
        self.assertFalse(ok)
        self.assertEqual(outcome, "NOT_DENIED")


class VerdictRecordTests(unittest.TestCase):
    def _rec(self, vid=VID):
        return {"verdict_id": vid, "audit": {"record_hash_hex": "ab" * 32,
                                             "event_json": f'{{"verdict_id":"{vid}"}}'}}

    def test_matching_record(self):
        self.assertTrue(d.audit_record_matches(self._rec(), VID))

    def test_record_for_another_id_or_without_hash_does_not_match(self):
        self.assertFalse(d.audit_record_matches(self._rec("f" * 32), VID))
        rec = self._rec()
        rec["audit"]["record_hash_hex"] = None
        self.assertFalse(d.audit_record_matches(rec, VID))
        self.assertFalse(d.audit_record_matches(None, VID))

    def test_404_is_retried_until_the_record_commits(self):
        answers = iter([(404, None), (404, None), (200, self._rec())])
        status, body = d.fetch_verdict_record("u", None, sleep=lambda _: None,
                                              get=lambda: next(answers))
        self.assertEqual(status, 200)
        self.assertTrue(d.audit_record_matches(body, VID))

    def test_retry_is_bounded(self):
        calls = []
        status, _ = d.fetch_verdict_record("u", None, deadline_s=1.0, sleep=lambda _: None,
                                           get=lambda: calls.append(1) or (404, None))
        self.assertEqual(status, 404)
        self.assertLessEqual(len(calls), 6)

    def test_auth_failure_is_not_retried(self):
        calls = []
        status, _ = d.fetch_verdict_record("u", None, sleep=lambda _: None,
                                           get=lambda: calls.append(1) or (403, None))
        self.assertEqual((status, len(calls)), (403, 1))


class CorridorJudgeTests(unittest.TestCase):
    ADMIT = {"admitted": True, "verdict": "Accept"}
    BREACH = {"admitted": False, "verdict": "MRCFallback",
              "reason_code": "TRAJECTORY_CONTAINMENT_BREACH"}

    def test_control_admitted_and_departure_refused_passes(self):
        ok, outcome, _ = d.judge_out_of_corridor(self.ADMIT, self.BREACH)
        self.assertTrue(ok)
        self.assertEqual(outcome, "REFUSED")

    def test_checker_refusing_the_control_fails(self):
        ok, outcome, _ = d.judge_out_of_corridor(self.BREACH, self.BREACH)
        self.assertFalse(ok)
        self.assertEqual(outcome, "CONTROL_REFUSED")

    def test_departure_admitted_fails(self):
        ok, outcome, _ = d.judge_out_of_corridor(self.ADMIT, self.ADMIT)
        self.assertFalse(ok)
        self.assertEqual(outcome, "ADMITTED")

    def test_refused_for_another_reason_is_reported_not_counted(self):
        other = {"admitted": False, "reason_code": "TRAJECTORY_RSS_LONGITUDINAL"}
        ok, outcome, _ = d.judge_out_of_corridor(self.ADMIT, other)
        self.assertFalse(ok)
        self.assertEqual(outcome, "REFUSED_OTHER")

    def test_missing_probe_fails(self):
        ok, outcome, _ = d.judge_out_of_corridor(None, None)
        self.assertFalse(ok)
        self.assertEqual(outcome, "PROBE_FAILED")


class ConsumerLogJudgeTests(unittest.TestCase):
    def test_expected_refusal_passes(self):
        log = "x\nREFUSED (MALFORMED_FRAME_184B) — no motor write; ...\n"
        ok, _, _ = d.judge_consumer_log("unsigned_token", log)
        self.assertTrue(ok)

    def test_signature_gate(self):
        log = "REFUSED (SIGNATURE_INVALID) — no motor write"
        self.assertTrue(d.judge_consumer_log("corrupt_sig", log)[0])

    def test_wrong_refusal_reason_fails(self):
        log = "REFUSED (TOKEN_EPOCH_MISMATCH) — no motor write"
        ok, outcome, detail = d.judge_consumer_log("corrupt_sig", log)
        self.assertFalse(ok)
        self.assertEqual(outcome, "REFUSED_OTHER")
        self.assertIn("TOKEN_EPOCH_MISMATCH", detail)

    def test_latched_suppression_summary_counts(self):
        log = "(+29 further MALFORMED_FRAME_184B refusals suppressed)"
        self.assertTrue(d.judge_consumer_log("unsigned_token", log)[0])

    def test_silence_fails(self):
        ok, outcome, _ = d.judge_consumer_log("unsigned_token", "")
        self.assertFalse(ok)
        self.assertEqual(outcome, "NO_REFUSAL_LOGGED")


if __name__ == "__main__":
    unittest.main()
