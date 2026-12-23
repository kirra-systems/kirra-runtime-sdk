// Exercise the built Next.js handler against independent verifier and TLS read listeners.
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import http from 'node:http'
import https from 'node:https'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import test from 'node:test'

async function listen(server) {
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  return server.address().port
}

test('Live Fleet reads advancing sensor receipts from the dedicated auditor ingress', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'kirra-sensor-read-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const cert = join(dir, 'ca.pem'), key = join(dir, 'tls.key'), credential = join(dir, 'auditor')
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
    '-subj', '/CN=127.0.0.1', '-addext', 'subjectAltName=IP:127.0.0.1',
    '-out', cert, '-keyout', key], { stdio: 'ignore' })
  await writeFile(credential, 'fixture-auditor\n', { mode: 0o600 })

  const ordinary = [], sensor = []
  const verifier = http.createServer((req, res) => {
    ordinary.push({ path: req.url, headers: req.headers })
    res.end('{}')
  })
  const verifierPort = await listen(verifier)
  t.after(() => { verifier.closeAllConnections(); verifier.close() })
  let status = 200
  const reader = https.createServer({ cert: await readFile(cert), key: await readFile(key) }, (req, res) => {
    sensor.push({ path: req.url, headers: req.headers })
    if (status === 302) res.setHeader('location', `http://127.0.0.1:${verifierPort}/redirected`)
    res.writeHead(status, { 'content-type': 'application/json' })
    const now = Date.now()
    res.end(status === 200 ? JSON.stringify({ observed_at_ms: now,
      sensors: ['lidar_front', 'wheel_encoders'].map(sensor_id => ({ sensor_id,
        reporter_active: true, received_at_ms: now - 20, hardware_fault_detected: false })) }) : 'fixture-upstream-detail')
  })
  const readerPort = await listen(reader)
  t.after(() => { reader.closeAllConnections(); reader.close() })

  // next start requires a selected port. Ask the OS for an available loopback port.
  const reservation = http.createServer()
  const port = await listen(reservation)
  await new Promise(resolve => reservation.close(resolve))
  const child = spawn(process.execPath, ['node_modules/next/dist/bin/next', 'start', '-H', '127.0.0.1', '-p', String(port)], {
    stdio: 'ignore',
    env: { ...process.env, KIRRA_API_URL: `http://127.0.0.1:${verifierPort}`,
      KIRRA_ADMIN_TOKEN: 'fixture-general', KIRRA_CLIENT_ID: 'fixture-client',
      KIRRA_SENSOR_READ_ORIGIN: `https://127.0.0.1:${readerPort}`, KIRRA_SENSOR_AUDITOR_FILE: credential,
      NODE_EXTRA_CA_CERTS: cert },
  })
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exit = once(child, 'exit')
      child.kill()
      await exit
    }
  })
  const base = `http://127.0.0.1:${port}/api/kirra`
  const sensorRead = () => fetch(base + '/console/sensor-health')
  let health
  for (let i = 0; i < 100 && !health; i++) {
    assert.equal(child.exitCode, null, 'production console exited during startup')
    try { health = await fetch(base + '/health') } catch { await delay(100) }
  }
  assert.equal(health?.status, 200)
  assert.equal(ordinary.at(-1).headers.authorization, 'Bearer fixture-general')
  assert.equal(ordinary.at(-1).headers['x-kirra-client-id'], 'fixture-client')
  const last = new Map()
  for (let i = 0; i < 2; i++) {
    const response = await sensorRead()
    assert.equal(response.status, 200)
    const data = await response.json()
    assert.deepEqual(data.sensors.map(r => r.sensor_id), ['lidar_front', 'wheel_encoders'])
    for (const row of data.sensors) {
      assert.ok(row.received_at_ms > (last.get(row.sensor_id) ?? 0))
      assert.equal(data.observed_at_ms - row.received_at_ms, 20)
      last.set(row.sensor_id, row.received_at_ms)
    }
    await delay(20)
  }
  assert.equal(sensor.at(-1).path, '/console/sensor-health')
  assert.equal(sensor.at(-1).headers.authorization, 'Bearer fixture-auditor')
  assert.equal(sensor.at(-1).headers['x-kirra-client-id'], undefined)
  status = 401
  const denied = await sensorRead()
  assert.equal(denied.status, 401)
  assert.ok(!(await denied.text()).includes('fixture-upstream-detail'))
  status = 302
  assert.equal((await sensorRead()).status, 502)
  const before = sensor.length
  await rm(credential)
  assert.equal((await sensorRead()).status, 502)
  assert.equal(sensor.length, before)
  assert.ok(ordinary.every(req => req.path === '/health'))
})
