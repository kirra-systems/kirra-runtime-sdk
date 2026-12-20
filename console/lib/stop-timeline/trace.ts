import { parse } from 'csv-parse/browser/esm/sync'

const scan = '/scan'
const health = '/kirra/perception_health'
const channels = ['/kirra/perception_speed_cap', '/cmd_vel_raw', '/odom'] as const
type Channel = typeof channels[number]

export interface SignalSummary {
  topic: Channel
  samples: number
  deviations: number
  largestGapMs: number
}
export interface Episode {
  gapMs: number
  refusalMs: number | null
  frameAfterReturnMs: number | null
  frameVerdict: string | null
  signals: SignalSummary[]
}
interface Sample { t: number; topic: string; value: string }
export interface Capture { samples: Sample[]; gaps: { last: number; resumed: number }[] }

export function parseCapture(csv: string): Capture {
  const rows: string[][] = parse(csv, { bom: true, skip_empty_lines: true })
  const header = rows.shift() ?? []
  const indices = ['arrival_mono_ns', 'topic', 'value'].map(name => header.indexOf(name))
  if (indices.some(i => i < 0) || new Set(header).size !== header.length) {
    throw Error('Expected CSV columns arrival_mono_ns, topic and value.')
  }
  const [timeCol, topicCol, valueCol] = indices
  const samples: Sample[] = []
  const gaps: Capture['gaps'] = []
  let origin: bigint | undefined
  let previous: bigint | undefined
  let lastScan: number | undefined
  for (const row of rows) {
    const stamp = row[timeCol]
    if (!/^\d{1,20}$/.test(stamp)) throw Error('Invalid monotonic timestamp.')
    const ns = BigInt(stamp)
    if (previous !== undefined && ns < previous) throw Error('Monotonic timestamps went backwards.')
    previous = ns
    origin ??= ns
    const t = Number(ns - origin) / 1e6
    const topic = row[topicCol]
    const index = samples.length
    if (topic === scan) {
      if (lastScan !== undefined && t - samples[lastScan].t > 500) gaps.push({ last: lastScan, resumed: index })
      lastScan = index
    }
    samples.push({ t, topic, value: row[valueCol] })
  }
  if (!gaps.length) throw Error('No scan gap over 500 ms bounded by two scan arrivals.')
  return { samples, gaps }
}

export function reviewEpisode({ samples, gaps }: Capture, index: number): Episode {
  const { last, resumed } = gaps[index]
  const a = samples[last].t
  const b = samples[resumed].t
  const during = samples.slice(last + 1, resumed).filter(row => a < row.t && row.t < b)
  const refusal = during.find(row => row.topic === health && row.value.split(':', 1)[0] === 'TAJ_SUPERSEDED')
  const end = Math.min(b + 10000, gaps[index + 1] ? samples[gaps[index + 1].last].t : Infinity)
  let frame: Sample | undefined
  for (let i = resumed + 1; i < samples.length && samples[i].t <= end; i++) {
    if (samples[i].topic === health && /^(OK|UNHEALTHY)(:|$)/.test(samples[i].value)) {
      frame = samples[i]
      break
    }
  }
  const signals = channels.map(topic => {
    const rows = during.filter(row => row.topic === topic)
    let deviations = 0
    let previous = a
    let largestGapMs = 0
    for (const row of rows) {
      largestGapMs = Math.max(largestGapMs, row.t - previous)
      previous = row.t
      if (topic === '/cmd_vel_raw') {
        if (row.value !== 'empty') deviations++
      } else {
        const value = Number(row.value)
        if (!row.value.trim() || !Number.isFinite(value)) throw Error('Invalid numeric sample on ' + topic + '.')
        if (value !== 0) deviations++
      }
    }
    return { topic, samples: rows.length, deviations, largestGapMs: Math.max(largestGapMs, b - previous) }
  })
  return { gapMs: b - a, refusalMs: refusal ? refusal.t - a : null,
    frameAfterReturnMs: frame ? frame.t - b : null, frameVerdict: frame?.value.split(':', 1)[0] ?? null, signals }
}
