// Self-managing production smoke test for the Kirra Console.
//
//   npm run build && npm run smoke
//
// Builds are not touched here: this script starts the production server on a
// scratch port, drives every route in headless Chromium, and fails on:
//   - non-200 document responses
//   - any page error (including React hydration failures)
//   - any console error other than the expected demo-mode 503s
//   - a missing <main id="console-main"> (shell failed to compose)
// It also exercises the quick-nav keyboard flow end-to-end.
//
// This is the CI gate distilled from the manual verification runs that caught
// the hydration regressions — codified so they can't return.

import { spawn } from 'node:child_process'
import { chromium } from 'playwright'
import { checkStopTimeline } from './stop-timeline-smoke.mjs'

const PORT = 8899
const ROUTES = [
  '', 'live', 'global', 'fleet', 'fleet/r1', 'safety', 'runtime', 'telemetry',
  'missions', 'oversight', 'doer-bound', 'events', 'incidents', 'compliance',
  'analytics', 'explorer', 'reports', 'settings', 'identity',
]

const server = spawn('npx', ['next', 'start', '-H', '127.0.0.1', '-p', String(PORT)], { stdio: 'ignore' })
const kill = () => { try { server.kill('SIGTERM') } catch {} }
process.on('exit', kill)

// Wait for the server to accept connections.
let up = false
for (let i = 0; i < 60 && !up; i++) {
  try {
    const r = await fetch(`http://127.0.0.1:${PORT}/`, { redirect: 'manual' })
    up = r.status < 500
  } catch {
    await new Promise((r) => setTimeout(r, 500))
  }
}
if (!up) {
  console.error('SMOKE FAIL: server did not come up')
  process.exit(1)
}

// KIRRA_SMOKE_CHROMIUM overrides the browser binary (for sandboxes with a
// preinstalled Chromium); CI installs the matching build via
// `npx playwright install --with-deps chromium` and uses the default.
const browser = await chromium.launch({ executablePath: process.env.KIRRA_SMOKE_CHROMIUM || undefined })
const failures = []

for (const route of ROUTES) {
  const page = await browser.newPage({ viewport: { width: 1600, height: 950 } })
  const errs = []
  page.on('pageerror', (e) => errs.push(`pageerror: ${e.message.slice(0, 140)}`))
  page.on('console', (m) => {
    const t = m.text()
    if (m.type() === 'error' && !t.includes('503')) errs.push(`console: ${t.slice(0, 140)}`)
  })
  try {
    const resp = await page.goto(`http://127.0.0.1:${PORT}/${route}`, { waitUntil: 'networkidle', timeout: 30000 })
    if (!resp || resp.status() !== 200) errs.push(`status: ${resp?.status()}`)
    await page.waitForTimeout(1200)
    if (!(await page.$('#console-main'))) errs.push('missing #console-main')
  } catch (e) {
    errs.push(`nav: ${e.message.slice(0, 140)}`)
  }
  if (errs.length) failures.push({ route: route || '/', errs })
  console.log(`${errs.length ? '✗' : '✓'} /${route}`)
  await page.close()
}

// The real Live Fleet panel, with deterministic responses at the read boundary.
{
  const page = await browser.newPage()
  let phase = 'fresh'
  await page.route('**/api/kirra/console/sensor-health', async route => {
    if (phase === 'down') return route.fulfill({ status: 503, body: 'unavailable' })
    const now = Date.now()
    const received = phase === 'stale' ? now - 6000 : now
    return route.fulfill({ json: { observed_at_ms: now, sensors: [
      { sensor_id: 'lidar_front', hardware_id: 'test-lidar', reporter_id: 'r2-test',
        reporter_active: true, confidence_score: 0.25, hardware_fault_detected: true, received_at_ms: received },
      { sensor_id: 'wheel_encoders', hardware_id: 'test-encoder', reporter_id: 'r2-test',
        reporter_active: true, confidence_score: null, hardware_fault_detected: null, received_at_ms: phase === 'stale' ? null : now },
    ] } })
  })
  try {
    await page.goto(`http://127.0.0.1:${PORT}/live`)
    const lidar = page.getByRole('row').filter({ hasText: 'Front lidar' })
    const encoders = page.getByRole('row').filter({ hasText: 'Wheel encoders' })
    const cell = (row, name) => row.getByRole('cell', { name, exact: true }).waitFor({ timeout: 10000 })
    await cell(lidar, 'Fresh')
    await cell(lidar, 'Fault reported')
    await cell(encoders, 'Fresh')
    phase = 'stale'
    await cell(encoders, 'Awaiting report')
    await cell(lidar, 'Stale')
    phase = 'down'
    await cell(lidar, 'Disconnected')
    await cell(encoders, 'Disconnected')
    if (await lidar.getByText('Fault reported', { exact: true }).count()) throw Error('offline row retained live values')
    phase = 'fresh'
    await cell(lidar, 'Fresh')
    console.log('✓ sensor panel: fresh, missing, stale, disconnected and reconnected')
  } catch (e) {
    failures.push({ route: 'live/sensor-health', errs: [e.message] })
  } finally {
    await page.close()
  }
}

// Verify the backup table through its normal page entry point, including a narrow viewport.
{
  const page = await browser.newPage({ viewport: { width: 390, height: 844 } })
  const now = Date.UTC(2026, 0, 2, 12)
  const hour = 3600000
  await page.route('**/api/kirra/fleet/posture', route => route.fulfill({ json: { fleet: [
    { node_id: 'missing-report', local_status: 'Trusted', propagated_status: 'Nominal', blocked_by: [] },
  ] } }))
  await page.route('**/api/fleet-backups', route => route.fulfill({ json: {
    configured: true, now_ms: now, robots: [
      { robot_id: 'r2-bench', exporter: { last_export_ms: now - hour / 2, observed_at_ms: now, queued: 1, capacity: 1,
        last_error: { at_ms: now - hour, reason: 'Storage reserve reached' } },
        collector: { observed_at_ms: now, receipt: { captured_at_ms: now - 48 * hour, verified_at_ms: now - hour },
          last_error: { at_ms: now - 2 * hour, reason: 'Earlier error' } },
        restore: { observed_at_ms: now,
          receipt: { completed_at_ms: now - hour / 4, manifest_version: 42, target: 'r2-simulator',
            serial: 'R2-SIM-001', snapshot_origin: 'archive', manifest_digest: 'a'.repeat(64),
            snapshot_captured_at_ms: now - 72 * hour, export_id: 'export-20251230T120000Z-abcdefgh',
            snapshot_sha256: 'b'.repeat(64) },
          last_error: { at_ms: now, reason: 'FAIL: older manifest' } } },
      { robot_id: 'rotated-r2', exporter: { observed_at_ms: now, last_export_ms: null, queued: 0, capacity: 1,
        last_published_ms: now - hour / 2,
        last_error: { at_ms: now - hour + 928, reason: 'Storage reserve reached' },
        error_history: [{ at_ms: now - hour + 928, reason: 'Storage reserve reached' }] }, collector: null },
      { robot_id: 'failed-again', exporter: { observed_at_ms: now, last_export_ms: now - hour, queued: 0, capacity: 1,
        last_error: { at_ms: now - hour, reason: 'Export queue full' },
        error_history: [{ at_ms: now - hour, reason: 'Export queue full' },
          { at_ms: now - 2 * hour, reason: 'Storage reserve reached' }] },
        collector: { observed_at_ms: now, receipt: { captured_at_ms: now - 2 * hour, verified_at_ms: now },
          last_error: null } },
      { robot_id: 'storage-only', exporter: { observed_at_ms: now - hour, queued: 0, capacity: 2,
        last_export_ms: null, last_error: null }, collector: null },
    ],
  } }))
  try {
    await page.goto(`http://127.0.0.1:${PORT}/live`)
    const table = page.getByRole('table', { name: 'Fleet backup status' })
    const robot = table.getByRole('row').filter({ hasText: 'r2-bench' })
    const cell = (row, label) => row.getByRole('cell').filter({ has: page.getByText(label, { exact: true }) })
    await cell(robot, 'Last export').filter({ hasText: '2026-01-02 11:30:00 UTC' }).waitFor()
    await cell(robot, 'Last verified off-robot copy').filter({ hasText: '2026-01-02 11:00:00 UTC' }).waitFor()
    await cell(robot, 'Backup age').filter({ hasText: '2d 0h' }).waitFor()
    const restore = cell(robot, 'Last successful restore')
    await restore.filter({ hasText: '2026-01-02 11:45:00 UTC' }).waitFor()
    await restore.getByText('Simulator · R2-SIM-001 · supplied export').waitFor()
    await restore.getByText(/FAIL: older manifest/).waitFor()
    await cell(robot, 'Restored manifest version').filter({ hasText: '42' }).waitFor()
    const rehearsed = cell(robot, 'Rehearsed export')
    await rehearsed.getByText('export-20251230T120000Z-abcdefgh').waitFor()
    await rehearsed.getByText('Captured 2025-12-30 12:00:00 UTC').waitFor()
    await rehearsed.getByText('Database SHA-256').click()
    await rehearsed.getByText('b'.repeat(64)).waitFor()
    await cell(robot, 'Queue status').filter({ hasText: 'Full · 1/1' }).waitFor()
    await cell(robot, 'Exporter status').getByText('Recovered', { exact: true }).waitFor()
    await cell(robot, 'Error history').locator('li').filter({ hasText: 'Exporter · Storage reserve reached' })
      .filter({ hasText: '2026-01-02 11:00:00 UTC' }).waitFor()
    const rotated = table.getByRole('row').filter({ hasText: 'rotated-r2' })
    await cell(rotated, 'Exporter status').getByText('Recovered', { exact: true }).waitFor()
    const retained = cell(rotated, 'Error history').locator('li')
    await retained.filter({ hasText: 'Storage reserve reached' }).filter({ hasText: '2026-01-02 11:00:00 UTC' }).waitFor()
    if (await retained.count() !== 1) throw Error('Duplicate retained exporter failure')
    const failedAgain = table.getByRole('row').filter({ hasText: 'failed-again' })
    await cell(failedAgain, 'Exporter status').getByText('Failed', { exact: true }).waitFor()
    await cell(failedAgain, 'Error history').getByText(/Storage reserve reached/).waitFor()
    await table.getByText('Exporter report stale').waitFor()
    const missing = table.getByRole('row').filter({ hasText: 'missing-report' })
    await cell(missing, 'Backup age').filter({ hasText: 'Unknown' }).waitFor()
    await cell(missing, 'Last successful restore').filter({ hasText: 'No verified restore' }).waitFor()
    if (await table.getByRole('button').count()) throw Error('Unexpected backup action')
    console.log('✓ fleet backups: receipt age, stale queue, last error and missing robot report')
  } catch (error) {
    failures.push({ route: 'live/fleet-backups', errs: [error.message] })
  } finally {
    await page.close()
  }
}

// A closed bridge keeps its commissioned identity and last measured window.
{
  const page = await browser.newPage({ viewport: { width: 390, height: 844 } })
  let health = 'Receiving'
  await page.route('**/api/fleet-controllers', route => route.fulfill({ json: { configured: true, robots: [{
    robot_id: 'controller-test', mcu: 'STM32F103', firmware: 'LAB3', source: 'live bridge',
    verified_ms: Date.UTC(2026, 0, 2), health, remaining_ms: health === 'Unobserved' ? 0 : 900,
    age_ms: health === 'Receiving' ? 11 : 270, capabilities: ['authenticated READY'],
    session: { boot: 3, attempt: 3, digest: 'e4'.repeat(32) }, window: { reports: 101, mean_ms: 40.85, max_ms: 41.03 },
  }, {
    robot_id: 'snapper-test', mcu: 'STM32F103', firmware: 'Snapper', firmware_version: '0.1.0', source: 'live bridge',
    verified_ms: Date.UTC(2026, 0, 2), health, remaining_ms: health === 'Unobserved' ? 0 : 900,
    age_ms: health === 'Receiving' ? 11 : 270, capabilities: ['authenticated identity'],
    readings: health === 'Unobserved' ? null : { battery_v: 11.5, imu: 'running', stop_key: true },
    session: { boot: 5, attempt: 1, digest: 'ab'.repeat(32) }, window: null,
  }, {
    robot_id: 'driving-test', mcu: 'STM32F103', firmware: 'Snapper', firmware_version: '0.1.0', source: 'live bridge',
    verified_ms: Date.UTC(2026, 0, 2), health, remaining_ms: health === 'Unobserved' ? 0 : 900,
    age_ms: health === 'Receiving' ? 11 : 270, capabilities: ['authenticated identity'],
    readings: health === 'Unobserved' ? null : { battery_v: 11.5, imu: 'running', stop_key: false,
      state: 'fault_latched', faults: ['configuration_invalid'], actuation_locked: true, speed_mps: null },
    session: { boot: 6, attempt: 1, digest: 'cd'.repeat(32) }, window: null,
  }] } }))
  try {
    await page.goto(`http://127.0.0.1:${PORT}/live`, { waitUntil: 'domcontentloaded' })
    const row = page.locator('section').filter({ has: page.getByText('controller-test', { exact: true }) }).last()
    const snapper = page.locator('section').filter({ has: page.getByText('snapper-test', { exact: true }) }).last()
    const driving = page.locator('section').filter({ has: page.getByText('driving-test', { exact: true }) }).last()
    for (const state of ['Receiving', 'Stale', 'Unobserved']) {
      health = state
      await row.getByText(state, { exact:true }).waitFor({ timeout:5000 })
      await snapper.getByText(state, { exact:true }).waitFor({ timeout:5000 })
      await snapper.getByText(/Firmware Snapper 0\.1\.0/).waitFor()
      for (const reading of [/Battery · 11\.5 V/, /Motion sensor · OK/, /Stop key · Pressed, reset/])
        if (await snapper.getByText(reading).count() !== (state === 'Receiving' ? 1 : 0))
          throw Error(`Snapper readings wrong while ${state}`)
      await driving.getByText(state, { exact:true }).waitFor({ timeout:5000 })
      for (const reading of [/State · Stopped by a fault/, /Fault · Not calibrated yet/, /steering · Locked/])
        if (await driving.getByText(reading).count() !== (state === 'Receiving' ? 1 : 0))
          throw Error(`Driving firmware state wrong while ${state}`)
      if (await snapper.getByText(/State ·|Speed ·|Locked/).count() || await row.getByText(/State ·|Locked/).count())
        throw Error('A board without a safety state showed one')
    }
    await row.getByText(/STM32F103.*commissioned/).waitFor()
    await row.getByText('Details', { exact: true }).click()
    await row.getByText(/Boot 3 · Attempt 3 · SHA-256/).waitFor()
    await row.getByText(/101 reports.*40.85 ms.*41.03 ms/).waitFor()
    if (await row.getByText(/Report age at observation/).count()) throw Error('Closed bridge showed a live age')
    console.log('✓ controller panel: receiving, stale, closed with retained identity')
  } catch (error) {
    failures.push({ route: 'live/fleet-controllers', errs: [error.message] })
  } finally {
    await page.close()
  }
}

// A phone that loses the feed must retire live metrics on its own clock.
{
  const page = await browser.newPage({ viewport: { width: 390, height: 844 } })
  let disconnected = false
  await page.route('**/api/fleet-compute', route => disconnected ? route.abort() : route.fulfill({
    json: { configured: true, robots: [{ robot_id: 'compute-test', model: 'Orin NX',
      bootloader: '36.4.3', l4t: '36.4.3', jetpack: null, slot: 'A', health: 'Fresh',
      age_ms: 2500, remaining_ms: 2500, metrics: { gpu_pct: 0, power_w: 8.72 } }] }
  }))
  try {
    await page.goto(`http://127.0.0.1:${PORT}/live`, { waitUntil: 'domcontentloaded' })
    const row = page.locator('section').filter({ has: page.getByText('compute-test', { exact: true }) }).last()
    await row.getByText('Fresh', { exact: true }).waitFor()
    await row.getByText(/GPU usage 0%/).waitFor()
    disconnected = true
    await row.getByText('Stale', { exact: true }).waitFor({ timeout: 8000 })
    await row.getByText('Orin NX').waitFor()
    await row.getByText(/Bootloader 36.4.3.*slot A/).waitFor()
    if (await row.getByText(/GPU usage/).count()) throw Error('Stale GPU reading remained visible')
    console.log('✓ compute panel: idle GPU, stale during feed loss, retained model and firmware')
  } catch (error) {
    failures.push({ route: 'live/fleet-compute', errs: [error.message] })
  } finally {
    await page.close()
  }
}

// Quick-nav keyboard flow: type, Enter, land on the target route.
{
  const page = await browser.newPage({ viewport: { width: 1600, height: 950 } })
  await page.goto(`http://127.0.0.1:${PORT}/`, { waitUntil: 'networkidle', timeout: 30000 })
  await page.fill('input[role="combobox"]', 'incid')
  await page.keyboard.press('Enter')
  await page.waitForURL('**/incidents', { timeout: 10000 }).catch(() => failures.push({ route: 'quicknav', errs: ['did not navigate to /incidents'] }))
  console.log(`${failures.some((f) => f.route === 'quicknav') ? '✗' : '✓'} quick-nav`)
  await page.close()
}

try {
  await checkStopTimeline(browser, `http://localhost:${PORT}`)
  console.log('✓ parked lidar-loss timeline and CSV import')
} catch (error) {
  failures.push({ route: 'live/stop-timeline', errs: [error.message] })
}
await browser.close()
kill()

if (failures.length) {
  console.error('\nSMOKE FAIL:')
  for (const f of failures) console.error(` /${f.route}\n   ${f.errs.join('\n   ')}`)
  process.exit(1)
}
console.log(`\nSMOKE PASS: ${ROUTES.length} routes + quick-nav clean`)
process.exit(0)
