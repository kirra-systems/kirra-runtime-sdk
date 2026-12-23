import { readReports } from '../fleet/read-reports.mjs'

const ttl = 15000
const text = v => typeof v === 'string' && v.length > 0 && v.length <= 400 && !/[\u0000-\u001f\u007f]/.test(v)

export function summarize(raw, id, now) {
  if (raw?.version !== 1 || raw.robot_id !== id || !Array.isArray(raw.components) ||
      raw.components.length === 0 || raw.components.length > 24) return null
  const age = now - raw.sampled_at_ms
  const valid = Number.isSafeInteger(raw.sampled_at_ms) && raw.sampled_at_ms > 0 && age >= 0
  const fresh = valid && age < ttl
  const components = raw.components.filter(r => text(r?.name)).map(r => ({
    name: r.name, version: text(r.version) ? r.version : null,
    build_id: typeof r.build_id === 'string' && /^sha256:[0-9a-f]{64}$/.test(r.build_id) ? r.build_id : null,
    status: fresh && text(r.status) ? r.status : null,
  }))
  return { robot_id: id, components, age_ms: valid ? age : null,
    remaining_ms: fresh ? ttl - age : 0,
    last_request: fresh && text(raw.last_request) ? raw.last_request : null,
    last_verdict: fresh && text(raw.last_verdict) ? raw.last_verdict : null }
}

export function softwareStatus(root, now = Date.now()) {
  return readReports(root, summarize, now)
}
