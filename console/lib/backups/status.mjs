// Only the provisioned report directories are inputs. Browser requests cannot select a file.
import { constants } from 'node:fs'
import { open, readdir } from 'node:fs/promises'
import path from 'node:path'

const robotFile = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}\.json$/
const time = value => Number.isSafeInteger(value) && value > 0
const count = value => Number.isSafeInteger(value) && value >= 0

function parseReport(raw, source, robot, now) {
  const { version, robot_id, source: reportedSource, observed_at_ms: observed, data } = raw
  if (version !== 1 || robot_id !== robot || reportedSource !== source ||
      !time(observed) || observed > now || !data) return null
  const error = data.last_error
  const validIssue = e => time(e?.at_ms) && e.at_ms <= observed &&
    typeof e.reason === 'string' && !!e.reason.trim() && e.reason.length <= 160
  if (error !== null && !validIssue(error)) return null
  const common = { observed_at_ms: observed, last_error: error && { at_ms: error.at_ms, reason: error.reason } }
  if (source === 'exporter') {
    const { last_export_ms: last, queued, capacity } = data
    if ((last !== null && (!time(last) || last > observed)) ||
        (queued !== null && !count(queued)) || !count(capacity) || !capacity) return null
    const published = data.last_published_ms ?? null
    const history = data.error_history === undefined ? (error ? [error] : []) : data.error_history
    if ((published !== null && (!time(published) || published > observed)) ||
        !Array.isArray(history) || history.length > 8 || !history.every(validIssue)) return null
    if ((history[0]?.at_ms !== error?.at_ms || history[0]?.reason !== error?.reason) ||
        history.some((e, i) => i > 0 && e.at_ms > history[i - 1].at_ms)) return null
    return { ...common, last_export_ms: last, queued, capacity, last_published_ms: published,
      error_history: history.map(({ at_ms, reason }) => ({ at_ms, reason })) }
  }
  const r = data.receipt
  if (source === 'restore') {
    if (r === null) return { ...common, receipt: null }
    if (!time(r?.completed_at_ms) || r.completed_at_ms > observed || !time(r.manifest_version) ||
        r.target !== 'r2-simulator' || typeof r.serial !== 'string' ||
        !/^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/.test(r.serial) ||
        !['archive', 'synthetic'].includes(r.snapshot_origin) ||
        typeof r.snapshot_sha256 !== 'string' || !/^[0-9a-f]{64}$/.test(r.snapshot_sha256) ||
        typeof r.manifest_digest !== 'string' || !/^[0-9a-f]{64}$/.test(r.manifest_digest)) return null
    const captured = r.snapshot_captured_at_ms
    if (captured !== undefined && (!time(captured) || captured > r.completed_at_ms || captured > 8.64e15)) return null
    if (r.export_id !== undefined) {
      if (r.snapshot_origin !== 'archive' || captured === undefined || typeof r.export_id !== 'string' ||
          !/^export-[0-9]{8}T[0-9]{6}Z-[a-z0-9_]{8}$/.test(r.export_id)) return null
      const stamp = new Date(captured).toISOString().slice(0, 19).replace(/[-:]/g, '') + 'Z'
      if (!r.export_id.startsWith(`export-${stamp}-`)) return null
    }
    return { ...common, receipt: { completed_at_ms: r.completed_at_ms, manifest_version: r.manifest_version,
      manifest_digest: r.manifest_digest, snapshot_origin: r.snapshot_origin, snapshot_sha256: r.snapshot_sha256,
      ...(captured !== undefined && { snapshot_captured_at_ms: captured }),
      ...(r.export_id !== undefined && { export_id: r.export_id }),
      serial: r.serial, target: r.target } }
  }
  if (r !== null && (!time(r?.captured_at_ms) || !time(r?.verified_at_ms) ||
      r.captured_at_ms > r.verified_at_ms || r.verified_at_ms > observed)) return null
  return { ...common, receipt: r && { captured_at_ms: r.captured_at_ms, verified_at_ms: r.verified_at_ms } }
}

async function readOne(dir, name, source, robot, now) {
  const fd = await open(path.join(dir, name), constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK)
  try {
    const stat = await fd.stat()
    if (!stat.isFile() || stat.size > 8192) return null
    return parseReport(JSON.parse(await fd.readFile('utf8')), source, robot, now)
  } finally { await fd.close() }
}

export async function backupStatus(root, now = Date.now()) {
  if (!root) return { configured: false, now_ms: now, robots: [] }
  if (!path.isAbsolute(root)) throw new Error('Invalid backup reporting directory')
  const dirs = await readdir(root, { withFileTypes: true })
  const unavailable = []
  const robots = new Map()
  for (const source of ['exporter', 'collector', 'restore']) {
    const dir = path.join(root, source)
    if (!dirs.some(e => e.name === source && e.isDirectory())) {
      if (source !== 'restore') unavailable.push(source) // optional on earlier deployments
      continue
    }
    let entries
    try { entries = await readdir(dir, { withFileTypes: true }) }
    catch { unavailable.push(source); continue }
    for (const e of entries) {
      if (!robotFile.test(e.name)) continue
      const id = e.name.slice(0, -5)
      const row = robots.get(id) ?? { robot_id: id, exporter: null, collector: null, restore: null }
      if (e.isFile()) {
        try { row[source] = await readOne(dir, e.name, source, id, now) }
        catch { row[source] = null }
      }
      robots.set(id, row)
    }
  }
  return { configured: true, now_ms: now, unavailable_sources: unavailable,
    robots: [...robots.values()].sort((a, b) => a.robot_id.localeCompare(b.robot_id)) }
}
