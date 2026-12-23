import { constants } from 'node:fs'
import { open, readdir } from 'node:fs/promises'
import path from 'node:path'

const timestamp = t => Number.isSafeInteger(t) && t > 0
const shortText = s => typeof s === 'string' && s.length > 0 && s.length <= 100
const metric = n => Number.isFinite(n) && n >= 0

// The response is an explicit projection of the report. Extra disk fields are private.
export function summarize(raw, id, now) {
  if (raw?.version !== 1 || raw.robot_id !== id || !timestamp(raw.verified_ms) ||
      raw.verified_ms > now || !shortText(raw.firmware) ||
      !['Doctor: saved capture', 'Doctor: live', 'live bridge'].includes(raw.source) ||
      !(raw.mcu === null || shortText(raw.mcu)) ||
      !Array.isArray(raw.capabilities) || raw.capabilities.length > 12 ||
      !raw.capabilities.every(shortText)) return null
  let session = null
  if (raw.firmware === 'LAB3') {
    const s = raw.session
    if (!s || typeof s.digest !== 'string' || !/^[0-9a-f]{64}$/.test(s.digest) ||
        !timestamp(s.boot) || !timestamp(s.attempt)) return null
    session = { digest: s.digest, boot: s.boot, attempt: s.attempt }
  }
  let window = null
  if (raw.window) {
    const { reports, mean_ms, max_ms } = raw.window
    if (!session || !Number.isSafeInteger(reports) || reports < 2 ||
        !metric(mean_ms) || !metric(max_ms) || max_ms < mean_ms) return null
    window = { reports, mean_ms, max_ms }
  }
  const monitored = raw.monitoring === true && raw.source === 'live bridge' && session && window &&
    timestamp(raw.heartbeat_ms) && raw.heartbeat_ms <= now && now - raw.heartbeat_ms < 1000 &&
    timestamp(raw.last_report_ms) && raw.last_report_ms <= raw.heartbeat_ms
  const age_ms = monitored ? now - raw.last_report_ms : null
  return { robot_id: id, firmware: raw.firmware, mcu: raw.mcu, session, window,
    capabilities: raw.capabilities, source: raw.source, verified_ms: raw.verified_ms, age_ms,
    health: age_ms === null ? 'Unobserved' : age_ms >= 250 ? 'Stale' : 'Receiving',
    remaining_ms: monitored ? 1000 - (now - raw.heartbeat_ms) : 0 }
}

export async function controllerStatus(root, now = Date.now()) {
  if (!root) return { configured: false, robots: [] }
  if (!path.isAbsolute(root)) throw new Error('Expected absolute controller report directory')
  const robots = []
  for (const entry of await readdir(root, { withFileTypes: true })) {
    if (!entry.isFile() || !/^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}\.json$/.test(entry.name)) continue
    const id = entry.name.slice(0, -5)
    let file
    try {
      file = await open(path.join(root, entry.name), constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK)
      const stat = await file.stat()
      if (!stat.isFile() || stat.size > 8192) continue
      const buf = Buffer.alloc(8193)
      const { bytesRead } = await file.read(buf)
      if (bytesRead !== stat.size) continue
      const row = summarize(JSON.parse(buf.toString('utf8', 0, bytesRead)), id, now)
      if (row) robots.push(row)
    } catch { /* An incomplete or unreadable report supplies no evidence. */ }
    finally { await file?.close() }
  }
  return { configured: true, robots: robots.sort((a,b) => a.robot_id.localeCompare(b.robot_id)) }
}
