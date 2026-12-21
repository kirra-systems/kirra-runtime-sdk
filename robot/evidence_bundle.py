#!/usr/bin/env python3
"""evidence_bundle.py — package one R2 floor run into docs/evidence/<run>/.

Priority-1 step 5 of the R2 floor plan: "a video, the audit chain export, the
timing CSV, and the exact commit, kept in docs/evidence/." Mirrors the layout
of the existing bundles (e.g. docs/evidence/wm2-r2-target-20260804/):
README.md, GIT_COMMIT, ENVIRONMENT.txt, RUN_PARAMETERS.txt, SHA256SUMS.

WHAT GOES IN
------------
  --video PATH          Recorded video(s). By default only the PATH, size and
                        SHA-256 are recorded (videos do not belong in git); the
                        hash pins the exact file wherever it is archived.
                        --copy-video copies it in as well.
  --refusals DIR        A refusal_drill.py output dir (refusals.jsonl,
                        summary.json), copied verbatim.
  --timing CSV          A verdict_latency.py CSV (its .meta.json rides along).
                        Repeatable (e.g. idle and under-load runs).
  --verifier-url URL    Pull the audit chain LIVE: GET /system/audit/export
                        (paged, deduplicated by id, written oldest-first) and
                        GET /system/audit/verify. Token: KIRRA_AUDIT_TOKEN or
                        KIRRA_ADMIN_TOKEN. --audit-since-ms trims to a window.
  --audit-export FILE   ...or an already-exported JSONL file (offline).
  --ftti DIR            A host FTTI fault-campaign output dir (tests/ftti_campaign.rs
                        run with KIRRA_FTTI_OUT=DIR): ftti_summary.json,
                        ftti_trials.csv and FTTI_REPORT.md (table + histograms),
                        copied verbatim; the per-class result is summarised in
                        README.md and a failing class fails the bundle.

WHAT IT CHECKS (and says so in MANIFEST.json, never silently)
-------------------------------------------------------------
  * chain linkage inside the exported window: every entry's prev_hash equals
    the previous id's entry_hash, and ids are contiguous. This is a structural
    check only; the cryptographic re-verification is the verifier's own
    /system/audit/verify result, recorded alongside.
  * every verdict_id the refusal drill reported is present in the exported
    chain (the "verdict id + audit entry" claim, checked against the ledger).

It never overwrites: --out must not exist or must be empty. SHA256SUMS is
written last and covers every other file in the bundle.

  python3 robot/evidence_bundle.py --out docs/evidence/r2-floor-20261220 \\
      --video ~/videos/r2-floor-20261220.mp4 \\
      --refusals /tmp/refusals-20261220 --timing /tmp/timing/idle.csv \\
      --timing /tmp/timing/load.csv --verifier-url http://localhost:8090 \\
      --audit-since-ms 1797580000000

Pure helpers (`order_and_dedupe`, `check_linkage`, `verdict_ids_in_chain`,
`sha256_file`) are tested in evidence_bundle_test.py.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
PAGE = 1000  # the export route's max page size


# ---------------------------------------------------------------------------
# Pure helpers
# ---------------------------------------------------------------------------
def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def order_and_dedupe(entries: list) -> list:
    """Export pages are newest-first and the chain can grow mid-export (rows
    shift to later offsets → duplicates, never misses). Dedupe by id, oldest
    first."""
    by_id = {}
    for e in entries:
        if isinstance(e, dict) and isinstance(e.get("id"), int):
            by_id[e["id"]] = e
    return [by_id[i] for i in sorted(by_id)]


def check_linkage(ordered: list) -> dict:
    """Structural chain check over an id-ordered window."""
    breaks, gaps = [], []
    for prev, cur in zip(ordered, ordered[1:]):
        if cur["id"] != prev["id"] + 1:
            gaps.append([prev["id"], cur["id"]])
        elif cur.get("prev_hash") != prev.get("entry_hash"):
            breaks.append(cur["id"])
    return {
        "entries": len(ordered),
        "first_id": ordered[0]["id"] if ordered else None,
        "last_id": ordered[-1]["id"] if ordered else None,
        "id_gaps": gaps,
        "linkage_breaks": breaks,
        "linked": not breaks and not gaps,
    }


def verdict_ids_in_chain(verdict_ids: list, ordered: list) -> dict:
    found = {}
    for e in ordered:
        payload = e.get("payload")
        try:
            parsed = json.loads(payload) if isinstance(payload, str) else payload
        except ValueError:
            continue
        if isinstance(parsed, dict) and parsed.get("verdict_id") in verdict_ids:
            found[parsed["verdict_id"]] = {"id": e["id"], "entry_hash": e.get("entry_hash"),
                                           "event_type": e.get("event_type")}
    return {vid: found.get(vid) for vid in verdict_ids}


def duplicate_basenames(paths: list) -> list:
    seen, dupes = set(), []
    for p in paths:
        if p.name in seen and p.name not in dupes:
            dupes.append(p.name)
        seen.add(p.name)
    return dupes


def refusal_verdict_ids(records_data: bytes, summary: dict) -> list:
    scenarios = summary.get("scenarios") if isinstance(summary, dict) else None
    if not isinstance(scenarios, dict) or not scenarios:
        raise ValueError("summary has no refusal scenarios")
    expected = {}
    for name, result in scenarios.items():
        if not isinstance(result, dict):
            raise ValueError(f"invalid summary for {name}")
        expected[name] = result.get("verdict_id")

    ids, last = [], {}
    for line in records_data.splitlines():
        if not line.strip():
            continue
        record = json.loads(line)
        if not isinstance(record, dict) or not isinstance(record.get("scenario"), str):
            raise ValueError("refusal record has no scenario")
        vid = record.get("verdict_id")
        if vid is not None and not isinstance(vid, str):
            raise ValueError("invalid refusal verdict ID")
        last[record["scenario"]] = vid
        if vid:
            ids.append(vid)
    # The drill summary retains the last result when a scenario is repeated.
    # Check the ledger for every recorded ID, including earlier repetitions.
    if last != expected:
        raise ValueError("refusal records and summary disagree on scenarios or verdict IDs")
    return ids


# ---------------------------------------------------------------------------
# I/O
# ---------------------------------------------------------------------------
def _get_json(url: str, token: str | None):
    req = urllib.request.Request(url)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        return e.code, None
    except (OSError, ValueError):
        return 0, None


def export_chain(base: str, token: str | None, since_ms: int | None):
    """Page the export newest-first; stop at the end or once a page is
    entirely older than `since_ms`. Returns (entries, pages_meta, error)."""
    entries, meta, offset = [], [], 0
    while True:
        status, page = _get_json(f"{base}/system/audit/export?limit={PAGE}&offset={offset}", token)
        if status != 200 or not isinstance(page, dict):
            return entries, meta, f"export page at offset {offset}: HTTP {status}"
        rows = page.get("entries") or []
        meta.append({"offset": offset, "rows": len(rows), "total": page.get("total"),
                     "chain_intact": page.get("chain_intact"),
                     "public_key_b64": page.get("public_key_b64")})
        entries.extend(r for r in rows if since_ms is None or r.get("timestamp_ms", 0) >= since_ms)
        if len(rows) < PAGE:
            return entries, meta, None
        if since_ms is not None and all(r.get("timestamp_ms", 0) < since_ms for r in rows):
            return entries, meta, None
        offset += PAGE


FTTI_FILES = ("ftti_summary.json", "ftti_trials.csv", "FTTI_REPORT.md")


def ftti_problems(summary: dict) -> list:
    """Why an FTTI campaign summary is not passing evidence ([] = passing).
    Fail-closed: a summary with no classes, or a class without an explicit
    `pass: true`, is a problem — never a silent pass."""
    classes = summary.get("classes")
    if not isinstance(classes, list) or not classes:
        return ["FTTI summary lists no fault classes"]
    problems = [f"FTTI class {c.get('class')} did not meet its budget"
                for c in classes if c.get("pass") is not True]
    if summary.get("all_pass") is not True and not problems:
        problems.append("FTTI summary is not all_pass")
    return problems


def git(*args) -> str:
    try:
        return subprocess.run(["git", "-C", str(REPO), *args], capture_output=True,
                              text=True, timeout=20).stdout.strip()
    except (OSError, subprocess.TimeoutExpired):
        return ""


def write_readme(out: Path, manifest: dict) -> None:
    r = manifest
    lines = [
        f"# R2 floor run — {r['run_id']}",
        "",
        "| | |",
        "|---|---|",
        f"| **Captured** | {r['captured_utc']} on `{r['environment']['hostname']}` |",
        f"| **Commit** | `{r['git']['commit']}`{' (DIRTY tree)' if r['git']['dirty'] else ''} |",
        "| **Evidence status** | `PENDING-REVIEW` — fill in the observations below, then review |",
        "",
        "> Kirra is designed in alignment with ISO 26262 ASIL-D requirements and IEC 61508",
        "> SIL 3 requirements. Independent third-party assessment has not yet been",
        "> performed.",
        "",
        "## Contents",
        "",
    ]
    for item in r["contents"]:
        lines.append(f"- `{item}`")
    if r["videos"]:
        lines += ["", "## Video", ""]
        for v in r["videos"]:
            where = "copied into this bundle" if v.get("copied") else "NOT in git — archive it and keep the hash"
            lines.append(f"- `{v['source_path']}` — {v['bytes']} bytes, sha256 `{v['sha256']}` ({where})")
    if r.get("refusals"):
        lines += ["", "## Refusals (robot/refusal_drill.py)", "",
                  "| Scenario | Refused by | Outcome | Verdict id | In exported chain |",
                  "|---|---|---|---|---|"]
        for name, s in sorted(r["refusals"].get("scenarios", {}).items()):
            vid = s.get("verdict_id") or ""
            in_chain = r.get("verdict_ids_in_chain", {}).get(vid) if vid else None
            chain_cell = (f"id {in_chain['id']}" if in_chain else ("NOT FOUND" if vid else "n/a"))
            vid_cell = f"`{vid}`" if vid else "—"
            lines.append(f"| {name} | {s.get('refused_by')} | {s.get('outcome')} ({s.get('detail')}) "
                         f"| {vid_cell} | {chain_cell} |")
    if r.get("timing"):
        lines += ["", "## Verdict-path timing (robot/verdict_latency.py)", "",
                  "INDICATIVE, never WCET (docs/safety/WCET_MEASUREMENT_METHODOLOGY.md §4).", "",
                  "| File | Class | Load workers / CPU stress | n | p50 µs | p99 µs | p99.9 µs | max µs |",
                  "|---|---|---|---|---|---|---|---|"]
        for t in r["timing"]:
            s = t.get("summary") or {}
            lines.append(f"| `{t['file']}` | {t.get('evidence_class')} | {t.get('load')} | {s.get('n')} "
                         f"| {s.get('p50')} | {s.get('p99')} | {s.get('p99_9')} | {s.get('max')} |")
    if r.get("ftti"):
        lines += ["", "## Fault-to-safe-stop timing (tests/ftti_campaign.rs)", "",
                  f"{r['ftti'].get('evidence_class')}. Full table, definitions and histograms: "
                  "`ftti/FTTI_REPORT.md`.", "",
                  "| Fault class | n | Fault → detect max ms | Budget | Fault → zero max ms | Bound | Result |",
                  "|---|---|---|---|---|---|---|"]
        for c in r["ftti"].get("classes", []):
            d, z = c.get("fault_to_detect_ms") or {}, c.get("fault_to_zero_ms") or {}
            lines.append(f"| {c.get('class')} | {c.get('n')} | {d.get('max')} | {c.get('detect_budget_ms')} "
                         f"| {z.get('max')} | {c.get('zero_bound_ms')} "
                         f"| {'PASS' if c.get('pass') is True else 'FAIL'} |")
    if r.get("audit"):
        a = r["audit"]
        lines += ["", "## Audit chain", "",
                  f"- exported entries: {a['linkage'].get('entries')} (ids {a['linkage'].get('first_id')}"
                  f"..{a['linkage'].get('last_id')}), structural linkage: "
                  f"**{'OK' if a['linkage'].get('linked') else 'BROKEN'}**",
                  f"- verifier `/system/audit/verify`: `{json.dumps(a.get('verify'))}`"]
        if a.get("error"):
            lines.append(f"- export error: {a['error']}")
    lines += ["", "## Observations (fill in at the robot)", "",
              "- What the robot did during each refusal (it should not have moved):",
              "- Anything unexpected:", ""]
    (out / "README.md").write_text("\n".join(lines))


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--video", action="append", default=[], type=Path)
    ap.add_argument("--copy-video", action="store_true")
    ap.add_argument("--refusals", type=Path)
    ap.add_argument("--timing", action="append", default=[], type=Path)
    ap.add_argument("--verifier-url")
    ap.add_argument("--audit-export", type=Path)
    ap.add_argument("--audit-since-ms", type=int)
    ap.add_argument("--ftti", type=Path, help="tests/ftti_campaign.rs output dir (KIRRA_FTTI_OUT)")
    ap.add_argument("--note", default="", help="free text recorded in RUN_PARAMETERS.txt")
    args = ap.parse_args(argv)

    out = args.out
    if out.exists() and any(out.iterdir()):
        print(f"FATAL: {out} exists and is not empty — evidence is never overwritten", file=sys.stderr)
        return 2
    missing = [str(p) for p in [*args.video, *args.timing] if not p.exists()]
    if args.refusals:
        # Both: the verdict ids checked against the ledger come from
        # refusals.jsonl, so a bundle without it would skip that check silently.
        for name in ("refusals.jsonl", "summary.json"):
            if not (args.refusals / name).exists():
                missing.append(str(args.refusals / name))
    if args.audit_export and not args.audit_export.exists():
        missing.append(str(args.audit_export))
    if args.ftti:
        missing += [str(args.ftti / n) for n in FTTI_FILES if not (args.ftti / n).exists()]
    if missing:
        print(f"FATAL: missing inputs: {missing}", file=sys.stderr)
        return 2
    verdict_ids = []
    if args.refusals:
        try:
            summary_data = (args.refusals / "summary.json").read_bytes()
            records_data = (args.refusals / "refusals.jsonl").read_bytes()
            summary = json.loads(summary_data)
            verdict_ids = refusal_verdict_ids(records_data, summary)
        except (OSError, ValueError) as err:
            print(f"FATAL: invalid refusal evidence: {err}", file=sys.stderr)
            return 2
    ftti_summary = None
    if args.ftti:
        try:
            ftti_summary = json.loads((args.ftti / "ftti_summary.json").read_text())
        except (OSError, ValueError) as err:
            print(f"FATAL: invalid FTTI summary: {err}", file=sys.stderr)
            return 2
    collisions = duplicate_basenames(args.timing) + \
        (duplicate_basenames(args.video) if args.copy_video else [])
    if collisions:
        print(f"FATAL: inputs share a file name and would overwrite each other in the "
              f"bundle: {collisions} — rename them first", file=sys.stderr)
        return 2
    out.mkdir(parents=True, exist_ok=True)

    manifest = {
        "run_id": out.name,
        "captured_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "git": {"commit": git("rev-parse", "HEAD"), "describe": git("describe", "--always", "--dirty"),
                "branch": git("rev-parse", "--abbrev-ref", "HEAD"),
                "dirty": bool(git("status", "--porcelain"))},
        "environment": {"hostname": platform.node(), "uname": " ".join(platform.uname())},
        "videos": [], "timing": [], "contents": [],
    }

    for v in args.video:
        rec = {"source_path": str(v.resolve()), "bytes": v.stat().st_size, "sha256": sha256_file(v),
               "copied": bool(args.copy_video)}
        if args.copy_video:
            (out / "video").mkdir(exist_ok=True)
            shutil.copy2(v, out / "video" / v.name)
        manifest["videos"].append(rec)

    if args.refusals:
        (out / "refusals").mkdir(exist_ok=True)
        (out / "refusals/summary.json").write_bytes(summary_data)
        (out / "refusals/refusals.jsonl").write_bytes(records_data)
        manifest["refusals"] = summary

    if args.timing:
        (out / "timing").mkdir(exist_ok=True)
        for t in args.timing:
            shutil.copy2(t, out / "timing" / t.name)
            meta_path = Path(str(t) + ".meta.json")
            rec = {"file": f"timing/{t.name}"}
            if meta_path.exists():
                shutil.copy2(meta_path, out / "timing" / meta_path.name)
                meta = json.loads(meta_path.read_text())
                rp = meta.get("run_parameters", {})
                rec.update(evidence_class=meta.get("evidence_class"), valid=meta.get("valid"),
                           summary=meta.get("client_rtt_us", {}).get("all"),
                           load=f"{rp.get('load_workers')} / {rp.get('cpu_stress')}")
            manifest["timing"].append(rec)

    if args.ftti:
        (out / "ftti").mkdir(exist_ok=True)
        for name in FTTI_FILES:
            shutil.copy2(args.ftti / name, out / "ftti" / name)
        manifest["ftti"] = ftti_summary

    token = os.environ.get("KIRRA_AUDIT_TOKEN") or os.environ.get("KIRRA_ADMIN_TOKEN")
    entries, audit = None, None
    if args.verifier_url:
        base = args.verifier_url.rstrip("/")
        raw, pages, err = export_chain(base, token, args.audit_since_ms)
        verify_status, verify = _get_json(f"{base}/system/audit/verify", token)
        entries = order_and_dedupe(raw)
        audit = {"source": f"{base}/system/audit/export", "pages": pages, "verify": verify,
                 "verify_http_status": verify_status,
                 "since_ms": args.audit_since_ms, "error": err}
    elif args.audit_export:
        lines = args.audit_export.read_text().splitlines()
        entries = order_and_dedupe([json.loads(x) for x in lines if x.strip()])
        audit = {"source": str(args.audit_export), "verify": None, "error": None}
    if entries is not None:
        with open(out / "audit_chain.jsonl", "w") as fh:
            for e in entries:
                fh.write(json.dumps(e, sort_keys=True) + "\n")
        audit["linkage"] = check_linkage(entries)
        manifest["audit"] = audit
        manifest["verdict_ids_in_chain"] = verdict_ids_in_chain(verdict_ids, entries)

    (out / "GIT_COMMIT").write_text(manifest["git"]["commit"] + ("\n" if manifest["git"]["commit"] else ""))
    (out / "ENVIRONMENT.txt").write_text("\n".join(f"{k}: {v}" for k, v in manifest["environment"].items()) + "\n")
    (out / "RUN_PARAMETERS.txt").write_text(
        "argv: " + " ".join(sys.argv[1:] if argv is None else argv) + "\n" + (f"note: {args.note}\n" if args.note else ""))
    manifest["contents"] = sorted(str(p.relative_to(out)) for p in out.rglob("*") if p.is_file()) + \
        ["MANIFEST.json", "README.md", "SHA256SUMS"]
    (out / "MANIFEST.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    write_readme(out, manifest)

    files = sorted(p for p in out.rglob("*") if p.is_file() and p.name != "SHA256SUMS")
    (out / "SHA256SUMS").write_text("".join(f"{sha256_file(p)}  {p.relative_to(out)}\n" for p in files))

    problems = []
    if args.verifier_url and (verify_status != 200 or not isinstance(verify, dict)
                              or verify.get("verified") is not True):
        problems.append(f"live audit verification did not pass (HTTP {verify_status})")
    if verdict_ids and audit is None:
        problems.append("refusal verdict IDs require an audit export or live verifier")
    if audit and audit.get("error"):
        problems.append(audit["error"])
    if audit and not audit["linkage"]["linked"]:
        problems.append("audit chain linkage broken or gapped in the exported window")
    for vid, hit in manifest.get("verdict_ids_in_chain", {}).items():
        if hit is None:
            problems.append(f"verdict_id {vid} not found in the exported chain")
    for t in manifest["timing"]:
        if t.get("valid") is not True:
            problems.append(f"{t['file']} is not valid timing evidence (missing meta or "
                            f"non-verdict responses in the run)")
    if ftti_summary is not None:
        problems += ftti_problems(ftti_summary)
    if args.refusals and not manifest["refusals"].get("all_passed"):
        problems.append("refusal drill did not pass every scenario")
    print(f"bundle written: {out} ({len(files) + 1} files)")
    for p in problems:
        print(f"WARNING: {p}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
