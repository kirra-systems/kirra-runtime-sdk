import assert from 'node:assert/strict'
import test from 'node:test'
import { execFileSync } from 'node:child_process'
import { mkdtemp, readFile, writeFile, symlink, rm } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { summarize, controllerStatus } from './status.mjs'
import * as route from '../../app/api/fleet-controllers/route.js'

const pin = 'e4003948d3c6694a54f980763f408d500d6f0830aac7573be4d7d3bc6876fe01'
const sample = { version: 1, robot_id: 'r2-bench', firmware: 'LAB3', session: { digest: pin, boot: 3, attempt: 3 },
  mcu: 'STM32F103', verified_ms: 1000, source: 'live bridge', monitoring: true, last_report_ms: 1000,
  heartbeat_ms: 1200, capabilities: ['authenticated READY'], window: { reports: 2, mean_ms: 41, max_ms: 41 } }

test('250 ms stale boundary, observer expiry, disconnect, clock skew and saved sources', () => {
  const health = (now, extra = {}) => summarize({...sample, ...extra}, 'r2-bench', now)?.health
  assert.equal(health(1249), 'Receiving')
  assert.equal(health(1250), 'Stale')
  assert.equal(health(2200), 'Unobserved')
  assert.equal(health(1249, {monitoring:false}), 'Unobserved')
  assert.equal(health(1199), 'Unobserved')
  assert.equal(health(1249, {source:'Doctor: live'}), 'Unobserved')
  assert.equal(health(1249, {source:'Doctor: saved capture'}), 'Unobserved')
  assert.equal(summarize(sample, 'other-robot', 1250), null)
  assert.equal(summarize({...sample, key:'private'}, 'r2-bench', 1250).key, undefined)
})

test('Snapper shows its version, and readings only while live', () => {
  const snapper = { ...sample, firmware: 'Snapper', firmware_version: '0.1.0',
    readings: { battery_v: 11.5, imu: 'running', stop_key: false } }
  const read = (extra = {}, now = 1249) => summarize({ ...snapper, ...extra }, 'r2-bench', now)
  assert.equal(read().firmware_version, '0.1.0')
  assert.deepEqual(read().readings, { battery_v: 11.5, imu: 'running', stop_key: false })
  assert.equal(read({ readings: { battery_v: 11.5, imu: 'running', stop_key: true } }).readings.stop_key, true)
  assert.equal(read({ readings: { battery_v: 11.5, imu: 'running', stop_key: 'no' } }).readings.stop_key, null)
  assert.equal(read({ monitoring: false }).readings, null)
  assert.equal(read({}, 2200).readings, null)
  assert.equal(read({ readings: { battery_v: 'x', imu: 'running' } }).readings.battery_v, null)
  assert.equal(read({ readings: { battery_v: 11.5, imu: '<b>' } }).readings, null)
  const driving = { state: 'fault_latched', faults: ['configuration_invalid'], actuation_locked: true, speed_mps: null }
  assert.deepEqual(read({ readings: { ...snapper.readings, ...driving, extra: 1 } }).readings, { ...snapper.readings, ...driving })
  assert.equal(read({ readings: { ...snapper.readings, ...driving, speed_mps: -0.2 } }).readings.speed_mps, -0.2)
  for (const wrong of [{ state: 'flying' }, { faults: 'none' }, { faults: [1] }])
    assert.deepEqual(read({ readings: { ...snapper.readings, ...driving, ...wrong } }).readings, snapper.readings)
  assert.equal(read({ firmware_version: '1; drop' }).firmware_version, null)
  assert.equal(read({ session: null }), null)
  assert.equal(summarize(sample, 'r2-bench', 1249).readings, null)
})

test('imported Doctor observation and matching physical trace reach the read-only route', async t => {
  const dir = await mkdtemp(path.join(os.tmpdir(), 'controller-test-'))
  t.after(() => rm(dir, {recursive:true, force:true}))
  const report = path.join(dir, 'doctor-live.json')
  const log = path.join(dir, 'attempt-3.log')
  const out = path.join(dir, 'reports')
  const meta = {scope:'live', firmware:'LAB3', evidence:sample.session, verified_capabilities:['authenticated READY']}
  await writeFile(report, JSON.stringify({ timestamp:'2025-12-01T00:00:00Z', modules:[{name:'controller',status:'PASS',metadata:meta}] }))
  await writeFile(log, 'CAPS LAB3 boot=3 attempt=3\nREADY LAB3 '+pin+'\nSAMPLE 1 1000 0 0 ANCHOR\nSAMPLE 2 42000 0 0 DELTA\n')
  const script = fileURLToPath(new URL('../../../robot/controller_report.py', import.meta.url))
  const run = () => execFileSync('python3', [script, '--robot-id','r2-bench','--mcu','STM32F103',
    '--output-dir',out,'--doctor-report',report,'--bridge-log',log], {stdio:'pipe'})
  run()
  await symlink(report, path.join(out, 'other.json'))
  const old = process.env.KIRRA_CONTROLLER_REPORT_DIR
  process.env.KIRRA_CONTROLLER_REPORT_DIR = out
  t.after(() => { if (old === undefined) delete process.env.KIRRA_CONTROLLER_REPORT_DIR
    else process.env.KIRRA_CONTROLLER_REPORT_DIR = old })
  const response = await route.GET()
  assert.equal(response.status,200)
  assert.equal(response.headers.get('cache-control'),'no-store')
  const {robots} = await response.json()
  assert.equal(robots.length,1)
  assert.equal(robots[0].health,'Unobserved')
  assert.equal(robots[0].session.digest,pin)
  assert.equal(robots[0].mcu,'STM32F103')
  assert.deepEqual(robots[0].window,{reports:2,mean_ms:41,max_ms:41})
  await writeFile(log, (await readFile(log,'utf8')).replace('boot=3', 'boot=4'))
  assert.throws(run)
  assert.deepEqual((await controllerStatus(out)).robots, robots)
})
