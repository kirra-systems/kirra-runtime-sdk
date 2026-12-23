import assert from 'node:assert/strict'
import test from 'node:test'
import { summarize } from './status.mjs'

const raw = { version: 1, robot_id: 'r2', model: 'Orin NX', l4t: '36.4.3',
  bootloader: '36.4.3', slot: 'A', sampled_at_ms: 10000, metrics: { gpu_pct: 0, raw_output: 'private' } }

test('fresh telemetry includes real zero, expires at five seconds, retains firmware', () => {
  const fresh = summarize(raw, 'r2', 14999)
  assert.deepEqual(fresh.metrics, { gpu_pct: 0 })
  assert.equal(fresh.health, 'Fresh')
  assert.equal(fresh.remaining_ms, 1)
  const stale = summarize(raw, 'r2', 15000)
  assert.equal(stale.health, 'Stale')
  assert.equal(stale.model, raw.model)
  assert.equal(stale.bootloader, raw.bootloader)
  assert.equal(stale.slot, 'A')
  assert.equal(stale.metrics, null)
})

test('future, missing and invalid readings cannot supply live health', () => {
  for (const report of [{ ...raw, sampled_at_ms: 21000 }, { ...raw, sampled_at_ms: null },
    { ...raw, metrics: { gpu_pct: 101, power_w: null } }]) {
    assert.equal(summarize(report, 'r2', 20000).health, 'Unobserved')
  }
  assert.equal(summarize(raw, 'other', 10000), null)
})
