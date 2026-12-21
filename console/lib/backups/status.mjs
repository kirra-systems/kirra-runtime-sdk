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
  if (error !== null && (!time(error?.at_ms) || error.at_ms > observed ||
      typeof error.reason !== 'string' || !error.reason.trim() || error.reason.length > 160)) return null
  const common = { observed_at_ms: observed, last_error: error && { at_ms: error.at_ms, reason: error.reason } }
  if (source === 'exporter') {
    const { last_export_ms: last, queued, capacity } = data
    if ((last !== null && (!time(last) || last > observed)) ||
        (queued !== null && !count(queued)) || !count(capacity) || !capacity) return null
    return { ...common, last_export_ms: last, queued, capacity }
  }
  const r = data.receipt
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
  for (const source of ['exporter', 'collector']) {
    const dir = path.join(root, source)
    if (!dirs.some(e => e.name === source && e.isDirectory())) {
      unavailable.push(source)
      continue
    }
    let entries
    try { entries = await readdir(dir, { withFileTypes: true }) }
    catch { unavailable.push(source); continue }
    for (const e of entries) {
      if (!robotFile.test(e.name)) continue
      const id = e.name.slice(0, -5)
      const row = robots.get(id) ?? { robot_id: id, exporter: null, collector: null }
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
