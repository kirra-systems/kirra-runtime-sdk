import { readReports } from '../fleet/read-reports.mjs'

const TTL_MS = 5000
const label = value => typeof value === 'string' && value.trim() && value.length <= 160 ? value : null

export function summarize(raw, id, now) {
  if (raw?.version !== 1 || raw.robot_id !== id || !label(raw.model)) return null
  const row = { robot_id: id, model: raw.model, l4t: label(raw.l4t), jetpack: label(raw.jetpack),
    bootloader: label(raw.bootloader), slot: label(raw.slot), health: 'Unobserved',
    age_ms: null, remaining_ms: 0, metrics: null }
  const stamp = raw.sampled_at_ms
  if (!Number.isSafeInteger(stamp) || stamp <= 0 || stamp > now || !raw.metrics) return row
  const metrics = {}
  for (const key of ['gpu_pct', 'cpu_c', 'gpu_c', 'ram_used_mb', 'ram_total_mb', 'power_w']) {
    const n = raw.metrics[key]
    if (Number.isFinite(n) && (key.endsWith('_c') || n >= 0) && (key !== 'gpu_pct' || n <= 100)) metrics[key] = n
  }
  if (!Object.keys(metrics).length) return row
  const age_ms = now - stamp
  const fresh = age_ms < TTL_MS
  return { ...row, health: fresh ? 'Fresh' : 'Stale', age_ms,
    remaining_ms: Math.max(0, TTL_MS - age_ms), metrics: fresh ? metrics : null }
}

export function computeStatus(root, now = Date.now()) {
  return readReports(root, summarize, now)
}
