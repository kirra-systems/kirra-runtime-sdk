import { readReports } from '../fleet/read-reports.mjs'

const timestamp = t => Number.isSafeInteger(t) && t > 0
const shortText = s => typeof s === 'string' && s.length > 0 && s.length <= 100
const IMU = ['starting', 'waking', 'running', 'absent', 'misconfigured', 'frozen', 'unknown']
const STATES = ['boot', 'self_test', 'standby', 'armed', 'active', 'controlled_stop', 'fault_latched', 'firmware_update']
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
  if (['LAB3', 'Snapper'].includes(raw.firmware)) {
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
  // Snapper sends its own version and sensor readings. Readings are live values only.
  const version = raw.firmware === 'Snapper' && /^\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(raw.firmware_version)
    ? raw.firmware_version : null
  const { battery_v, imu, stop_key, state, faults, actuation_locked, speed_mps } = raw.readings ?? {}
  // Only the driving firmware has a safety state; the bench firmware does not send one.
  const driving = STATES.includes(state) && Array.isArray(faults) && faults.length <= 32 && faults.every(shortText)
    ? { state, faults, actuation_locked: actuation_locked !== false,
      speed_mps: Number.isFinite(speed_mps) && Math.abs(speed_mps) < 100 ? speed_mps : null } : {}
  const readings = monitored && raw.firmware === 'Snapper' && IMU.includes(imu)
    ? { battery_v: metric(battery_v) && battery_v < 100 ? battery_v : null, imu,
      stop_key: typeof stop_key === 'boolean' ? stop_key : null, ...driving } : null
  const age_ms = monitored ? now - raw.last_report_ms : null
  return { robot_id: id, firmware: raw.firmware, firmware_version: version, readings, mcu: raw.mcu, session, window,
    capabilities: raw.capabilities, source: raw.source, verified_ms: raw.verified_ms, age_ms,
    health: age_ms === null ? 'Unobserved' : age_ms >= 250 ? 'Stale' : 'Receiving',
    remaining_ms: monitored ? 1000 - (now - raw.heartbeat_ms) : 0 }
}

export function controllerStatus(root, now = Date.now()) {
  return readReports(root, summarize, now)
}
