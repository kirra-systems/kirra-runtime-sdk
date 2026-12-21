#!/usr/bin/env python3
"""Host tests for evidence_bundle.py: the pure chain checks plus one offline
end-to-end bundle (no verifier — the audit export comes from a file)."""
import json
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import evidence_bundle as b  # noqa: E402

VID = "0123456789abcdef0123456789abcdef"


def chain(n, start=1):
    out, prev = [], "0" * 64
    for i in range(start, start + n):
        h = f"{i:064x}"
        out.append({"id": i, "prev_hash": prev, "entry_hash": h, "event_type": "E",
                    "timestamp_ms": 1000 + i, "payload": "{}"})
        prev = h
    return out


class ChainTests(unittest.TestCase):
    def test_order_and_dedupe_handles_newest_first_overlapping_pages(self):
        c = chain(5)
        pages = list(reversed(c[2:])) + list(reversed(c[:4]))  # overlap on ids 3,4
        ordered = b.order_and_dedupe(pages)
        self.assertEqual([e["id"] for e in ordered], [1, 2, 3, 4, 5])

    def test_intact_window_is_linked(self):
        self.assertTrue(b.check_linkage(chain(4, start=10))["linked"])

    def test_tampered_prev_hash_is_a_break(self):
        c = chain(4)
        c[2]["prev_hash"] = "f" * 64
        r = b.check_linkage(c)
        self.assertFalse(r["linked"])
        self.assertEqual(r["linkage_breaks"], [3])

    def test_missing_row_is_a_gap(self):
        c = chain(5)
        del c[2]
        r = b.check_linkage(c)
        self.assertFalse(r["linked"])
        self.assertEqual(r["id_gaps"], [[2, 4]])

    def test_verdict_ids_found_and_missing(self):
        c = chain(3)
        c[1]["payload"] = json.dumps({"verdict_id": VID, "violation": "INVALID_TIME_DELTA"})
        hits = b.verdict_ids_in_chain([VID, "f" * 32], c)
        self.assertEqual(hits[VID]["id"], 2)
        self.assertIsNone(hits["f" * 32])


class EndToEndTests(unittest.TestCase):
    def _inputs(self, tmp: Path, verdict_in_chain: bool):
        c = chain(3)
        if verdict_in_chain:
            c[2]["payload"] = json.dumps({"verdict_id": VID})
        export = tmp / "export.jsonl"
        export.write_text("".join(json.dumps(e) + "\n" for e in reversed(c)))
        ref = tmp / "ref"
        ref.mkdir()
        (ref / "refusals.jsonl").write_text(json.dumps({"scenario": "invalid_dt", "verdict_id": VID}) + "\n")
        (ref / "summary.json").write_text(json.dumps({"all_passed": True, "scenarios": {
            "invalid_dt": {"verdict_id": VID, "outcome": "DENIED", "refused_by": "gate"}}}))
        timing = tmp / "t.csv"
        timing.write_text("seq,rtt_us\n0,100\n")
        Path(str(timing) + ".meta.json").write_text(json.dumps(
            {"evidence_class": "TARGET-INDICATIVE", "valid": True, "client_rtt_us": {"all": {"n": 1, "p50": 100}},
             "run_parameters": {"load_workers": 0, "cpu_stress": 0}}))
        video = tmp / "v.mp4"
        video.write_bytes(b"\x00" * 1024)
        return export, ref, timing, video

    def _run(self, out, export, ref, timing, video):
        return subprocess.run(
            [sys.executable, str(Path(b.__file__)), "--out", str(out), "--audit-export", str(export),
             "--refusals", str(ref), "--timing", str(timing), "--video", str(video)],
            capture_output=True, text=True)

    def test_bundle_is_complete_and_self_checksummed(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            inputs = self._inputs(tmp, verdict_in_chain=True)
            out = tmp / "bundle"
            r = self._run(out, *inputs)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            for name in ("README.md", "MANIFEST.json", "SHA256SUMS", "GIT_COMMIT",
                         "audit_chain.jsonl", "refusals/summary.json", "timing/t.csv",
                         "timing/t.csv.meta.json"):
                self.assertTrue((out / name).exists(), name)
            self.assertFalse((out / "video").exists(), "video is hashed, not copied, by default")
            sums = (out / "SHA256SUMS").read_text().splitlines()
            for line in sums:
                digest, rel = line.split("  ", 1)
                self.assertEqual(b.sha256_file(out / rel), digest, rel)
            manifest = json.loads((out / "MANIFEST.json").read_text())
            self.assertEqual(manifest["videos"][0]["sha256"], b.sha256_file(inputs[3]))
            self.assertEqual(manifest["verdict_ids_in_chain"][VID]["id"], 3)
            ids = [json.loads(x)["id"] for x in (out / "audit_chain.jsonl").read_text().splitlines()]
            self.assertEqual(ids, [1, 2, 3])

    def test_missing_verdict_in_chain_warns_and_fails(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            r = self._run(tmp / "bundle", *self._inputs(tmp, verdict_in_chain=False))
            self.assertEqual(r.returncode, 1)
            self.assertIn("not found in the exported chain", r.stdout)

    def test_live_verifier_must_explicitly_verify_the_chain(self):
        for status, result, expected in ((200, {"verified": True}, 0),
                                         (200, {"verified": False}, 1),
                                         (200, {}, 1), (503, None, 1)):
            with self.subTest(status=status, result=result), tempfile.TemporaryDirectory() as t:
                responses = [(200, {"entries": chain(2)}), (status, result)]
                with patch.object(b, "_get_json", side_effect=responses):
                    code = b.main(["--out", t, "--verifier-url", "http://localhost"])
                self.assertEqual(code, expected)
                audit = json.loads((Path(t) / "MANIFEST.json").read_text())["audit"]
                self.assertEqual(audit["verify_http_status"], status)
                self.assertEqual(audit["verify"], result)

    def test_refusal_verdict_ids_need_an_audit_source(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            _, ref, _, _ = self._inputs(tmp, verdict_in_chain=True)
            self.assertEqual(b.main(["--out", str(tmp / "bundle"), "--refusals", str(ref)]), 1)

    def test_missing_refusals_jsonl_is_refused(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            inputs = self._inputs(tmp, verdict_in_chain=True)
            (inputs[1] / "refusals.jsonl").unlink()
            r = self._run(tmp / "bundle", *inputs)
            self.assertEqual(r.returncode, 2)
            self.assertFalse((tmp / "bundle").exists())

    def test_incomplete_refusal_records_are_rejected_before_bundling(self):
        for data in ("", "{", "[]", json.dumps({"scenario": "invalid_dt", "verdict_id": "f" * 32})):
            with self.subTest(data=data), tempfile.TemporaryDirectory() as t:
                tmp = Path(t)
                inputs = self._inputs(tmp, verdict_in_chain=True)
                (inputs[1] / "refusals.jsonl").write_text(data)
                r = self._run(tmp / "bundle", *inputs)
                self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
                self.assertFalse((tmp / "bundle").exists())

    def test_duplicate_timing_basenames_are_refused(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            export, ref, timing, video = self._inputs(tmp, verdict_in_chain=True)
            other = tmp / "x"
            other.mkdir()
            (other / timing.name).write_text("seq,rtt_us\n")
            r = subprocess.run(
                [sys.executable, str(Path(b.__file__)), "--out", str(tmp / "bundle"),
                 "--audit-export", str(export), "--refusals", str(ref),
                 "--timing", str(timing), "--timing", str(other / timing.name)],
                capture_output=True, text=True)
            self.assertEqual(r.returncode, 2, r.stderr)
            self.assertIn("share a file name", r.stderr)
            self.assertFalse((tmp / "bundle").exists())

    def test_invalid_timing_run_warns_and_fails(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            inputs = self._inputs(tmp, verdict_in_chain=True)
            meta = Path(str(inputs[2]) + ".meta.json")
            m = json.loads(meta.read_text())
            m["valid"] = False
            meta.write_text(json.dumps(m))
            r = self._run(tmp / "bundle", *inputs)
            self.assertEqual(r.returncode, 1)
            self.assertIn("not valid timing evidence", r.stdout)

    def _ftti(self, tmp: Path, passing: bool) -> Path:
        d = tmp / "ftti"
        d.mkdir()
        summary = {"all_pass": passing, "evidence_class": "HOST-INDICATIVE", "classes": [
            {"class": "torn_shm_frame", "n": 2, "pass": passing, "detect_budget_ms": 100,
             "fault_to_detect_ms": {"max": 99}, "zero_bound_ms": 1500, "fault_to_zero_ms": {"max": 1300}}]}
        (d / "ftti_summary.json").write_text(json.dumps(summary))
        (d / "ftti_trials.csv").write_text("class,trial\ntorn_shm_frame,0\n")
        (d / "FTTI_REPORT.md").write_text("# FTTI\n")
        return d

    def test_ftti_campaign_is_bundled_and_summarised(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            out = tmp / "bundle"
            r = subprocess.run([sys.executable, str(Path(b.__file__)), "--out", str(out),
                                "--ftti", str(self._ftti(tmp, passing=True))],
                               capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            for name in b.FTTI_FILES:
                self.assertTrue((out / "ftti" / name).exists(), name)
            self.assertIn("torn_shm_frame | 2 | 99 | 100", (out / "README.md").read_text())
            self.assertIn("ftti/FTTI_REPORT.md", (out / "SHA256SUMS").read_text())

    def test_failing_ftti_class_fails_the_bundle(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            r = subprocess.run([sys.executable, str(Path(b.__file__)), "--out", str(tmp / "bundle"),
                                "--ftti", str(self._ftti(tmp, passing=False))],
                               capture_output=True, text=True)
            self.assertEqual(r.returncode, 1)
            self.assertIn("torn_shm_frame did not meet its budget", r.stdout)

    def test_ftti_problems_is_fail_closed(self):
        self.assertEqual(b.ftti_problems({"all_pass": True, "classes": [{"class": "x", "pass": True}]}), [])
        self.assertTrue(b.ftti_problems({}))
        self.assertTrue(b.ftti_problems({"all_pass": True, "classes": [{"class": "x"}]}))
        self.assertTrue(b.ftti_problems({"all_pass": False, "classes": [{"class": "x", "pass": True}]}))

    def test_never_overwrites(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            out = tmp / "bundle"
            out.mkdir()
            (out / "keep").write_text("x")
            r = self._run(out, *self._inputs(tmp, verdict_in_chain=True))
            self.assertEqual(r.returncode, 2)
            self.assertEqual((out / "keep").read_text(), "x")


if __name__ == "__main__":
    unittest.main()
