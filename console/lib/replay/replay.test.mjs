// Conformance: the hand-written TypeScript replay contract (replay.ts) agrees
// with the CANONICAL fixture the Rust verifier emits.
//
//   node --test lib/replay/replay.test.mjs
//
// The fixture is `contracts/console_replay_v1.json`, written by the Rust test
// `replays::tests::console_replay_contract_fixture_is_current`
// (src/bin/kirra_verifier_service/replays.rs). It carries every stage, all
// three actuation outcomes, both completeness kinds, a chain anomaly, a
// consistency finding, capture triggers and a malformed-line report, so a
// renamed field on a RARE shape reds here instead of rendering wrong.
//
// Like lib/world/relations.test.mjs this reads the TypeScript SOURCE rather
// than importing a build artifact, so the check needs no bundler.

import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'

const here = dirname(fileURLToPath(import.meta.url))
const FIXTURE = join(here, '../../../contracts/console_replay_v1.json')
const SOURCE = readFileSync(join(here, 'replay.ts'), 'utf8')

const views = () => {
  const v = JSON.parse(readFileSync(FIXTURE, 'utf8'))
  assert.ok(Array.isArray(v) && v.length >= 2, 'the fixture is a list of replay views')
  return v
}
const cycles = () => views().flatMap((v) => v.cycles)

// The fields replay.ts reads, per object. Every one must be in the fixture
// (catches a Rust RENAME/REMOVAL) and every fixture key must be one of them
// (catches an ADDITION nobody decided how to present).
const FIELDS = {
  view: ['id', 'source', 'trigger', 'events_evicted_before_capture', 'parse_errors', 'summary', 'consistent', 'cycles'],
  summary: ['records', 'complete', 'partial', 'with_findings', 'with_anomalies'],
  cycle: ['record', 'findings', 'triggers'],
  record: ['scan_sequence', 'completeness', 'anomalies', 'perception', 'proposal', 'release', 'actuation'],
  perception: ['scan_sequence', 'camera_sequence', 'tracker_generation', 'evidence_digest', 'raw_speed_cap_mps',
    'stabilized_speed_cap_mps', 'object_count', 'camera_healthy', 't_wall_ms', 'stage_duration_ms'],
  proposal: ['scan_sequence', 'proposal_digest', 'evidence_digest', 'verdict', 'admitted', 'reason_code', 't_wall_ms',
    'stage_duration_ms'],
  release: ['scan_sequence', 'proposal_digest', 'evidence_digest', 'release_sequence', 'release_nonce', 'linear_mps',
    'angular_rad_s', 'expires_at_ms', 't_wall_ms', 'stage_duration_ms', 'gateway_capture_ref', 'consumer_epoch'],
  actuation: ['release_sequence', 'release_nonce', 'outcome', 'issued_linear_mps', 'issued_angular_rad_s', 't_wall_ms'],
}

function checkKeys(kind, o, where) {
  for (const k of Object.keys(o)) {
    assert.ok(FIELDS[kind].includes(k), `${where} has unknown field "${k}" — decide how it renders`)
    assert.ok(SOURCE.includes(`'${k}'`) || SOURCE.includes(`.${k}`), `replay.ts never reads "${k}"`)
  }
}

function seenKeys(kind, objs) {
  const seen = new Set(objs.flatMap((o) => Object.keys(o)))
  for (const f of FIELDS[kind]) assert.ok(seen.has(f), `no fixture ${kind} carries "${f}" — the Rust contract moved`)
}

test('every view, cycle and record field is known and exercised', () => {
  const vs = views()
  vs.forEach((v, i) => { checkKeys('view', v, `views[${i}]`); checkKeys('summary', v.summary, `views[${i}].summary`) })
  seenKeys('view', vs)
  const cs = cycles()
  cs.forEach((c, i) => { checkKeys('cycle', c, `cycles[${i}]`); checkKeys('record', c.record, `cycles[${i}].record`) })
  seenKeys('record', cs.map((c) => c.record))
})

test('every stage field is known and exercised', () => {
  for (const stage of ['perception', 'proposal', 'release', 'actuation']) {
    const objs = cycles().map((c) => c.record[stage]).filter(Boolean)
    assert.ok(objs.length > 0, `the fixture has no ${stage} stage`)
    objs.forEach((o, i) => checkKeys(stage, o, `${stage}[${i}]`))
    seenKeys(stage, objs)
  }
})

test('all three actuation outcomes appear and each has a decoder arm', () => {
  const forms = new Set(cycles().map((c) => c.record.actuation?.outcome).filter(Boolean)
    .map((o) => (typeof o === 'string' ? o : Object.keys(o)[0])))
  assert.deepEqual([...forms].sort(), ['ACTUATED', 'LIVENESS_RAMP', 'REFUSED'])
  for (const f of forms) assert.ok(SOURCE.includes(`'${f}'`), `the decoder has no arm for outcome "${f}"`)
  assert.ok(/refusing rather than guessing/.test(SOURCE), 'an unknown outcome must throw, not render')
})

test('both completeness kinds appear and each has a decoder arm', () => {
  const kinds = new Set(cycles().map((c) => c.record.completeness.kind))
  assert.deepEqual([...kinds].sort(), ['complete', 'partial'])
  for (const k of kinds) assert.ok(SOURCE.includes(`case '${k}'`), `no arm for completeness "${k}"`)
  for (const c of cycles()) {
    for (const m of c.record.completeness.missing ?? []) assert.ok(SOURCE.includes(`'${m}'`), `unknown stage "${m}"`)
  }
})

test('every source, trigger and finding has a presentation', () => {
  for (const v of views()) assert.ok(new RegExp(`\\b${v.source}:`).test(SOURCE.slice(SOURCE.indexOf('SOURCE_LABEL'))), `no label for source ${v.source}`)
  const triggers = new Set([...views().map((v) => v.trigger).filter(Boolean), ...cycles().flatMap((c) => c.triggers)])
  assert.ok(triggers.size >= 3, 'the fixture must exercise several triggers')
  const block = SOURCE.slice(SOURCE.indexOf('TRIGGER_LABEL'))
  for (const t of triggers) assert.ok(new RegExp(`\\b${t}:`).test(block), `no label for trigger ${t}`)
  const findings = cycles().flatMap((c) => c.findings)
  assert.ok(findings.length > 0, 'the fixture must carry a consistency finding')
  const ftext = SOURCE.slice(SOURCE.indexOf('FINDING_TEXT'))
  for (const f of findings) assert.ok(new RegExp(`\\b${f.finding}:`).test(ftext), `no text for finding ${f.finding}`)
})

test('the fixture reports malformed lines and inconsistency rather than hiding them', () => {
  const [events] = views()
  assert.ok(events.parse_errors.length > 0, 'a malformed line must be reported by line number')
  assert.equal(events.consistent, false, 'a parse error or finding must fail the consistency verdict')
})

test('the contract version is declared', () => {
  const m = SOURCE.match(/REPLAY_CONTRACT_VERSION\s*=\s*(\d+)/)
  assert.ok(m && m[1] === '1', 'a version bump must be a deliberate act on both sides')
})
