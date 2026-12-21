export const r2Sensors = ['lidar_front', 'wheel_encoders'] as const
export type SensorId = (typeof r2Sensors)[number]

export interface SensorHealthRow {
  sensor_id: SensorId
  hardware_id: string | null
  reporter_id: string | null
  reporter_active: boolean
  confidence_score: number | null
  hardware_fault_detected: boolean | null
  received_at_ms: number | null
}

export interface SensorHealthSnapshot {
  observed_at_ms: number
  sensors: SensorHealthRow[]
}

// Display freshness only. This does not change any governor or motor timeout.
export const STALE_AFTER_MS = 5000

export function readingState(row: SensorHealthRow, observedAt: number, elapsedMs: number) {
  if (!row.reporter_id) return 'Unassigned'
  if (!row.reporter_active) return 'Reporter inactive'
  if (row.received_at_ms === null) return 'Awaiting report'
  if (row.received_at_ms <= 0 || row.received_at_ms > observedAt) return 'Invalid timestamp'
  return observedAt - row.received_at_ms + elapsedMs >= STALE_AFTER_MS ? 'Stale' : 'Fresh'
}
