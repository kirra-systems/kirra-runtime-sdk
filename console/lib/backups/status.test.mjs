import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { mkdtemp, mkdir, writeFile, rm, symlink } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import { backupStatus } from './status.mjs'
import * as route from '../../app/api/fleet-backups/route.js'

// The Python observer lives in the repository's robot tree, alongside the console.
const robotScript = fileURLToPath(new URL('../../../robot/doctor/fleet_backup_report.py', import.meta.url))
async function fixture(t) {
  const root = await mkdtemp(path.join(os.tmpdir(), 'fleet-backups-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  for (const role of ['exporter', 'collector']) await mkdir(path.join(root, role))
  return root
}
const event = (s, ms) => ({ MESSAGE: s, __REALTIME_TIMESTAMP: String(ms * 1000) })

test('GET returns an explicit unconfigured state and only GET is implemented', async t => {
  const old = process.env.KIRRA_BACKUP_REPORT_DIR
  t.after(() => {
    if (old === undefined) delete process.env.KIRRA_BACKUP_REPORT_DIR
    else process.env.KIRRA_BACKUP_REPORT_DIR = old
  })
  delete process.env.KIRRA_BACKUP_REPORT_DIR
  const res = await route.GET()
  assert.equal(res.headers.get('cache-control'), 'no-store')
  assert.equal((await res.json()).configured, false)
  for (const verb of ['POST', 'PUT', 'PATCH', 'DELETE']) assert.equal(route[verb], undefined)
  process.env.KIRRA_BACKUP_REPORT_DIR = path.join(await fixture(t), 'absent')
  assert.equal((await route.GET()).status, 503)
})

test('separate robots, invalid and stale reports, and data-source isolation', async t => {
  const root = await fixture(t)
  const write = (role, id, payload) => writeFile(path.join(root, role, id + '.json'), JSON.stringify(payload))
  const sample = { version: 1, robot_id: 'bravo', source: 'exporter', observed_at_ms: 1000,
    data: { queued: 1, capacity: 1, last_export_ms: 500, last_error: { at_ms: 900, reason: 'Export queue full' } } }
  await write('exporter', 'bravo', sample)
  await write('collector', 'bravo', { ...sample, source: 'collector',
    data: { receipt: { captured_at_ms: 800, verified_at_ms: 750 }, last_error: null } })
  await write('collector', 'alpha', { ...sample, robot_id: 'alpha', source: 'collector',
    data: { receipt: { captured_at_ms: 500, verified_at_ms: 999 }, last_error: null } })
  await write('exporter', 'alpha', sample) // mismatched identity
  await writeFile(path.join(root, 'exporter/broken.json'), '{')
  await symlink(path.join(root, 'collector/alpha.json'), path.join(root, 'collector/link.json'))
  const { robots } = await backupStatus(root, 10000000)
  assert.deepEqual(robots.map(r => r.robot_id), ['alpha', 'bravo', 'broken', 'link'])
  assert.equal(robots[0].exporter, null)
  assert.equal(robots[0].collector.receipt.verified_at_ms, 999)
  assert.deepEqual(robots[1].exporter.error_history, [sample.data.last_error]) // legacy report
  assert.equal(robots[1].exporter.observed_at_ms, 1000) // retain observation time, never refresh on read
  assert.equal(robots[1].collector, null)
  assert.equal(robots[2].exporter, null)
  assert.equal(robots[3].collector, null)
  for (const extra of [
    { last_published_ms: 1001 },
    { error_history: [{ at_ms: 999, reason: 'different latest failure' }] },
    { error_history: [sample.data.last_error, { at_ms: 950, reason: 'out of order' }] },
    { error_history: Array(9).fill(sample.data.last_error) },
  ]) {
    await write('exporter', 'bravo', { ...sample, data: { ...sample.data, ...extra } })
    assert.equal((await backupStatus(root, 10000000)).robots.find(r => r.robot_id === 'bravo').exporter, null)
  }
})

test('robot and HP observers through the console read boundary', async t => {
  const root = await fixture(t)
  const id = 'r2-bench'
  const bundle = 'export-20260101T020000Z-abcd0123'
  const captured = Date.parse('2026-01-01T02:00:00Z')
  const verified = captured + 3600000
  const bulk = path.join(root, 'bulk')
  const queue = path.join(bulk, 'exports')
  const archive = path.join(root, 'archive')
  await mkdir(path.join(queue, bundle), { recursive: true })
  await mkdir(path.join(archive, bundle), { recursive: true })
  await mkdir(path.join(queue, '.partial-old'))
  const profile = path.join(root, 'storage.json')
  const mount = execFileSync('findmnt', ['-n', '-o', 'TARGET', '-T', root], { encoding: 'utf8' }).trim()
  await writeFile(profile, JSON.stringify({ bulk_mount: mount, bulk_path: bulk, reserve_percent: 0 }))
  await writeFile(path.join(archive, bundle, 'verifier.sqlite'), 'fixture')
  await writeFile(path.join(archive, bundle, 'manifest.json'), JSON.stringify({
    schema_version: 1, robot_id: id, file: 'verifier.sqlite', file_size_bytes: 7,
    captured_at_utc: new Date(captured).toISOString(),
  }))
  // The Jetson's native filtered query can return no records even with a matching
  // export in the journal. Its unit-scoped reverse stream still has those records.
  await writeFile(path.join(root, 'journalctl'), `#!/usr/bin/env python3
import json,os,re,sys
args=sys.argv
unit=args[args.index('-u')+1]
rows=json.loads(os.environ['JOURNAL']).get(unit, [])
if '--user' in args:
    assert unit == 'kirra-hp-collector.service'
    pattern=args[args.index('--grep')+1]
    hits=[r for r in reversed(rows) if re.search(pattern,r['MESSAGE'])][:int(args[args.index('-n')+1])]
    for row in hits: print(json.dumps(row))
    sys.exit(0 if hits else 1)
assert unit == 'r2-custom-export.service'
if '--grep' in args: sys.exit(1)
assert '--reverse' in args and '-n' not in args
for row in reversed(rows): print(json.dumps(row))
sys.exit(int(os.environ['EXPORT_JOURNAL_EXIT']))
`, { mode: 0o755 })
  const exportUnit = 'r2-custom-export.service'
  let journalExit = 0
  const journal = { [exportUnit]: [
    event('backup: bulk: reserve-adjusted budget exceeded', captured - 1000),
    event('Failed with result exit-code', captured - 900),
    event(path.join(queue, bundle), captured + 15000),
    event(path.join(archive, bundle), captured + 16000),
    event('Finished export service', captured + 17000),
    event([98, 105, 110], captured + 18000),
    { __REALTIME_TIMESTAMP: String((captured + 19000) * 1000) },
  ] }
  const run = (source, ...args) => spawnSync('python3',
    ['-B', robotScript, '--robot-id', id, '--output-dir', path.join(root, source), source, ...args],
    { env: { ...process.env, KIRRA_DB_PATH: path.join(root, 'source.sqlite'),
      PATH: root + ':' + process.env.PATH, EXPORT_JOURNAL_EXIT: String(journalExit), JOURNAL: JSON.stringify(journal) }, encoding: 'utf8' })
  const exporter = () => run('exporter', '--profile', profile, '--max-ready', '1', '--unit', exportUnit)
  const collector = () => run('collector', '--archive', archive)
  const ok = result => assert.equal(result.status, 0, result.stderr)
  const row = async () => (await backupStatus(root)).robots[0]
  const allRows = journal[exportUnit]
  journal[exportUnit] = allRows.slice(0, 2)
  ok(exporter())
  assert.equal((await row()).exporter.last_published_ms, null)
  const reserve = { at_ms: captured - 1000, reason: 'Storage reserve reached' }
  assert.deepEqual((await row()).exporter.last_error, reserve)
  journal[exportUnit] = allRows
  ok(exporter())
  ok(collector())
  assert.equal((await row()).exporter.queued, 1)
  assert.equal((await row()).collector.receipt, null) // a file on the HP alone proves nothing
  await rm(path.join(queue, bundle), { recursive: true })
  journal['kirra-hp-collector.service'] = [
    event('Verified HP copy: ' + path.join(archive, bundle), verified),
    event('ValueError: HP checksum mismatch', verified + 300),
  ]
  ok(exporter())
  ok(collector())
  let status = await row()
  assert.equal(status.exporter.queued, 0)
  assert.equal(status.exporter.last_export_ms, captured)
  assert.equal(status.exporter.last_published_ms, captured + 15000)
  assert.deepEqual(status.exporter.last_error, reserve)
  assert.deepEqual(status.exporter.error_history, [reserve])
  // Rotation can remove just the detailed failure first, leaving a systemd
  // summary. Then even the publication is gone. Each refresh is a new process.
  journal[exportUnit] = allRows.slice(1)
  ok(exporter())
  assert.deepEqual((await row()).exporter.error_history, [reserve])
  journal[exportUnit] = []
  for (let refresh = 0; refresh < 2; refresh++) {
    ok(exporter())
    const rotated = (await row()).exporter
    assert.deepEqual(rotated.last_error, reserve)
    assert.deepEqual(rotated.error_history, [reserve])
    assert.equal(rotated.last_published_ms, captured + 15000)
    assert.equal(rotated.last_export_ms, captured)
    assert.equal(rotated.queued, 0)
  }
  journal[exportUnit] = allRows
  journal[exportUnit].push(
    { ...event('Failed with result exit-code', verified), INVOCATION_ID: 'one' },
    { ...event('Failed to start export', verified + 10), INVOCATION_ID: 'one' },
    { ...event('backup: export queue full', verified + 100), _SYSTEMD_INVOCATION_ID: 'two' },
    { ...event('Failed with result exit-code', verified + 110), INVOCATION_ID: 'two' },
    { ...event('Failed to start export', verified + 120), INVOCATION_ID: 'two' },
    { ...event('Failed to start export', verified + 180), INVOCATION_ID: 'three' },
  )
  ok(exporter())
  const failedAgain = (await row()).exporter
  assert.deepEqual(failedAgain.error_history, [
    { at_ms: verified + 180, reason: 'Service failed' }, { at_ms: verified + 100, reason: 'Export queue full' },
    { at_ms: verified, reason: 'Service failed' }, reserve,
  ])
  assert.deepEqual(failedAgain.last_error, failedAgain.error_history[0])
  assert.deepEqual(status.collector.receipt, { verified_at_ms: verified, captured_at_ms: captured })
  assert.deepEqual(status.collector.last_error, { at_ms: verified + 300, reason: 'Checksum check failed' })
  await rm(path.join(archive, bundle), { recursive: true })
  ok(collector())
  assert.equal((await row()).collector.receipt, null)
  journalExit = 2 // failure after some valid rows is still an incomplete scan
  assert.equal(exporter().status, 1)
  assert.equal((await row()).exporter, null)
  journalExit = 0
  const originalRows = journal[exportUnit]
  journal[exportUnit] = []
  ok(exporter())
  const empty = (await row()).exporter
  assert.equal(empty.last_published_ms, captured + 15000)
  assert.deepEqual(empty.error_history, failedAgain.error_history)
  journal[exportUnit] = originalRows
  for (let i = 0; i < 10; i++) journal[exportUnit].push(event('backup: export queue full', verified + 1000 + i))
  ok(exporter())
  assert.deepEqual((await row()).exporter.error_history.map(e => e.at_ms),
    Array.from({ length: 8 }, (_, i) => verified + 1009 - i))
  await rm(queue, { recursive: true })
  assert.equal(exporter().status, 1)
  status = await row()
  assert.equal(status.exporter.queued, null) // an unreadable queue is never reported empty
  assert.equal(status.exporter.last_export_ms, captured)
  // Upgrade from a pre-history v1 report with only last_error. The saved
  // queue occupancy is obsolete; a fresh read still sees the missing queue.
  const file = path.join(root, 'exporter', id + '.json')
  const legacy = { version: 1, robot_id: id, source: 'exporter', observed_at_ms: verified,
    data: { last_error: reserve, last_export_ms: captured, queued: 1, capacity: 1 } }
  await writeFile(file, JSON.stringify(legacy))
  journal[exportUnit] = []
  assert.equal(exporter().status, 1)
  assert.deepEqual((await row()).exporter.error_history, [reserve])
  assert.equal((await row()).exporter.queued, null)
  await writeFile(file, JSON.stringify({ ...legacy, robot_id: 'another-robot' }))
  assert.equal(exporter().status, 1)
  assert.deepEqual((await row()).exporter.error_history, [])
  assert.equal((await row()).exporter.last_export_ms, null)
})

test('restore is optional; only complete simulator receipts provide a paired timestamp and version', async t => {
  const root = await fixture(t)
  assert.deepEqual((await backupStatus(root)).unavailable_sources, [])
  await mkdir(path.join(root, 'restore'))
  const file = path.join(root, 'restore/r2-bench.json')
  const receipt = { completed_at_ms: 800, manifest_version: 42, manifest_digest: 'a'.repeat(64),
    target: 'r2-simulator', serial: 'R2-SIM-001', snapshot_origin: 'synthetic', snapshot_sha256: 'b'.repeat(64) }
  const issue = { at_ms: 950, reason: 'FAIL: older manifest' }
  async function readRestore(value) {
    await writeFile(file, JSON.stringify({ version: 1, robot_id: 'r2-bench', source: 'restore',
      observed_at_ms: 1000, data: { receipt: value, last_error: issue } }))
    return (await backupStatus(root, 1001)).robots[0].restore
  }
  assert.deepEqual(await readRestore(receipt), { observed_at_ms: 1000, last_error: issue, receipt })
  const archive = { ...receipt, snapshot_origin: 'archive', snapshot_captured_at_ms: 500,
    export_id: 'export-19700101T000000Z-abcdefgh' }
  assert.deepEqual((await readRestore(archive)).receipt, archive)
  for (const change of [{ snapshot_captured_at_ms: 801 }, { snapshot_captured_at_ms: null },
    { snapshot_captured_at_ms: undefined }, { export_id: '/tmp/bad' }, { snapshot_origin: 'synthetic' },
    { export_id: 'export-19700101T000001Z-abcdefgh' }]) {
    assert.equal(await readRestore({ ...archive, ...change }), null)
  }
  assert.equal((await readRestore(null)).receipt, null)
  for (const change of [{ completed_at_ms: 1002 }, { manifest_version: null },
    { manifest_version: 1.5 }, { target: 'physical' }, { serial: '' }, { snapshot_origin: null }]) {
    assert.equal(await readRestore({ ...receipt, ...change }), null)
  }
})
