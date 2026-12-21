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
        reporter_active: true, confidence_score: null, hardware_fault_detected: null, received_at_ms: null },
    ] } })
  })
  try {
    await page.goto(`http://127.0.0.1:${PORT}/live`)
    const lidar = page.getByRole('row').filter({ hasText: 'Front lidar' })
    const encoders = page.getByRole('row').filter({ hasText: 'Wheel encoders' })
    const cell = (row, name) => row.getByRole('cell', { name, exact: true }).waitFor({ timeout: 10000 })
    await cell(lidar, 'Fresh')
    await cell(lidar, 'Fault reported')
    await cell(encoders, 'Awaiting report')
    phase = 'stale'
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
