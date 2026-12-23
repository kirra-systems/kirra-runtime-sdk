import test from 'node:test'
import assert from 'node:assert/strict'
import { summarize } from './status.mjs'
const build = 'sha256:' + 'a'.repeat(64)
const raw = { version: 1, robot_id: 'r2', sampled_at_ms: 50000,
  components: [{name:'TAJ', version:'2', build_id:build, status:'responding'}],
  last_request:'Hold accepted', last_verdict:'Permit' }

test('recent observation retains the request and independent verdict', () => {
  const r = summarize(raw, 'r2', 51000)
  assert.equal(r.components[0].status, 'responding')
  assert.equal(r.components[0].build_id, build)
  assert.equal(r.last_request, 'Hold accepted')
  assert.equal(r.last_verdict, 'Permit')
})
test('stale or future samples retain component and version only', () => {
  for (const now of [65000, 49999]) {
    const r = summarize(raw, 'r2', now)
    assert.deepEqual(r.components[0], {name:'TAJ', version:'2', build_id:build, status:null})
    assert.equal(r.remaining_ms, 0)
    assert.equal(r.last_request, null)
    assert.equal(r.last_verdict, null)
  }
  assert.equal(summarize(raw, 'other-robot', 51000), null)
})
