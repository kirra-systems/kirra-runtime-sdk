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
  assert.equal(robots[1].exporter.observed_at_ms, 1000) // retain observation time, never refresh on read
  assert.equal(robots[1].collector, null)
  assert.equal(robots[2].exporter, null)
  assert.equal(robots[3].collector, null)
})

test('robot and HP observers through the console read boundary', async t => {
  const root = await fixture(t)
  const id = 'r2-bench'
  const bundle = 'export-20261221T152152Z-jb8_qto6'
  const captured = Date.parse('2026-12-21T15:21:52Z')
  const verified = captured + 60000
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
  // Model the observed Jetson lookup miss when newer lifecycle messages follow a match.
  await writeFile(path.join(root, 'journalctl'), `#!/usr/bin/env python3
import json,os,sys
args=sys.argv
rows=json.loads(os.environ['JOURNAL']).get(args[args.index('-u')+1], [])
if rows is None:
    sys.exit(2)
if '--grep' in args and '-n' in args:
    sys.exit(1)
assert '--reverse' in args and '--grep' not in args and '-n' not in args
assert ('--user' in args) == (args[args.index('-u')+1] == 'kirra-hp-collector.service')
for row in reversed(rows):
    print(json.dumps(row))
`, { mode: 0o755 })
  const journal = { 'kirra-verifier-export.service': [
    event(path.join(queue, 'export-20260101T020000Z-abcd0123'), captured - 60000),
    event(path.join(queue, bundle), captured + 15000),
    event('kirra-verifier-export.service: Deactivated successfully.', captured + 15001),
    event('Finished Export a Kirra verifier database for collection.', captured + 15002),
    event('kirra-verifier-export.service: Consumed 16.317s CPU time.', captured + 15003),
  ] }
  const run = (source, ...args) => spawnSync('python3',
    ['-B', robotScript, '--robot-id', id, '--output-dir', path.join(root, source), source, ...args],
    { env: { ...process.env, KIRRA_DB_PATH: path.join(root, 'source.sqlite'),
      PATH: root + ':' + process.env.PATH, JOURNAL: JSON.stringify(journal) }, encoding: 'utf8' })
  const exporter = () => run('exporter', '--profile', profile, '--max-ready', '1')
  const collector = () => run('collector', '--archive', archive)
  const ok = result => assert.equal(result.status, 0, result.stderr)
  const row = async () => (await backupStatus(root)).robots[0]
  ok(exporter())
  ok(collector())
  assert.equal((await row()).exporter.queued, 1)
  assert.equal((await row()).collector.receipt, null) // a file on the HP alone proves nothing
  await rm(path.join(queue, bundle), { recursive: true })
  journal['kirra-hp-collector.service'] = [
    event('Verified HP copy: ' + path.join(archive, bundle), verified),
    event('ValueError: HP checksum mismatch', verified + 300),
    event('kirra-hp-collector.service: Failed with result', verified + 500),
    event('Jetson export queue empty', verified + 800),
  ]
  ok(exporter())
  ok(collector())
  let status = await row()
  assert.equal(status.exporter.queued, 0)
  assert.equal(status.exporter.last_export_ms, captured)
  assert.deepEqual(status.collector.receipt, { verified_at_ms: verified, captured_at_ms: captured })
  assert.deepEqual(status.collector.last_error, { at_ms: verified + 300, reason: 'Checksum check failed' })
  await rm(path.join(archive, bundle), { recursive: true })
  ok(collector())
  assert.equal((await row()).collector.receipt, null)
  await rm(queue, { recursive: true })
  assert.equal(exporter().status, 1)
  status = await row()
  assert.equal(status.exporter.queued, null) // an unreadable queue is never reported empty
  assert.equal(status.exporter.last_export_ms, captured)
  journal['kirra-verifier-export.service'] = null
  assert.equal(exporter().status, 1)
  assert.equal((await row()).exporter, null) // journal failure is not an empty history
})
