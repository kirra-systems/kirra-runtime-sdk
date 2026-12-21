'use client'

import { useEffect, useState } from 'react'
import { DemoMode, kirra } from '@/lib/api/client'
import { r2Sensors, readingState, type SensorHealthSnapshot } from '@/lib/api/sensor-health'
import { Panel } from './primitives'

type Feed =
  | { status: 'Connecting' | 'Disconnected' | 'Demo · no live readings' }
  | { status: 'Connected'; snapshot: SensorHealthSnapshot; requestedAt: number }

export function SensorHealthPanel() {
  const [feed, setFeed] = useState<Feed>({ status: 'Connecting' })
  const [now, setNow] = useState(0)
  useEffect(() => {
    const controller = new AbortController()
    let timer: ReturnType<typeof setTimeout>
    const clock = setInterval(() => setNow(performance.now()), 1000)
    async function refresh() {
      const requestedAt = performance.now()
      try {
        const snapshot = await kirra.sensorHealth(AbortSignal.any([controller.signal, AbortSignal.timeout(8000)]))
        if (!Number.isSafeInteger(snapshot.observed_at_ms) || !Array.isArray(snapshot.sensors) ||
            snapshot.sensors.length !== r2Sensors.length ||
            !r2Sensors.every(id => snapshot.sensors.some(row => row.sensor_id === id))) {
          throw new Error('Incomplete R2 sensor snapshot')
        }
        if (controller.signal.aborted) return
        setNow(performance.now())
        setFeed({ status: 'Connected', snapshot, requestedAt })
      } catch (error) {
        if (controller.signal.aborted) return
        if (error instanceof DemoMode) {
          setFeed({ status: 'Demo · no live readings' })
          clearInterval(clock)
          return
        }
        setFeed({ status: 'Disconnected' })
      }
      timer = setTimeout(refresh, 2000)
    }
    void refresh()
    return () => { controller.abort(); clearTimeout(timer); clearInterval(clock) }
  }, [])

  return (
    <Panel title="R2 sensor health" subtitle="Host-reported · stale after 5 seconds" dense>
      <p className="px-4 py-2 text-sm" role="status">{feed.status}</p>
      <div className="overflow-x-auto">
        <table className="w-full text-left text-sm">
          <thead><tr className="text-muted">
            {['Sensor', 'Receipt', 'Receipt age', 'Last confidence', 'Last fault flag'].map(h =>
              <th key={h} className="px-4 py-2 font-normal">{h}</th>)}
          </tr></thead>
          <tbody>{r2Sensors.map(id => {
            const row = feed.status === 'Connected' ? feed.snapshot.sensors.find(r => r.sensor_id === id) : undefined
            const elapsed = feed.status === 'Connected' ? Math.max(0, now - feed.requestedAt) : 0
            const observedAt = feed.status === 'Connected' ? feed.snapshot.observed_at_ms : 0
            const state = row ? readingState(row, observedAt, elapsed) : feed.status
            const age = row?.received_at_ms != null && (state === 'Fresh' || state === 'Stale')
              ? (observedAt - row.received_at_ms + elapsed) / 1000 : null
            return (
              <tr key={id} className="border-t border-line">
                <th scope="row" className="px-4 py-2 font-normal">
                  {id === 'lidar_front' ? 'Front lidar' : 'Wheel encoders'}
                  {row?.hardware_id && <div className="font-mono text-xs text-muted">{row.hardware_id}</div>}
                  {row?.reporter_id && <div className="text-xs text-muted">{row.reporter_id}</div>}
                </th>
                <td className="px-4 py-2">{state}</td>
                <td className="px-4 py-2">{age === null ? '—' : age.toFixed(1) + ' s'}</td>
                <td className="px-4 py-2">{row?.confidence_score?.toFixed(2) ?? '—'}</td>
                <td className="px-4 py-2">{row?.hardware_fault_detected == null ? '—' :
                  row.hardware_fault_detected ? 'Fault reported' : 'No fault reported'}</td>
              </tr>
            )
          })}</tbody>
        </table>
      </div>
    </Panel>
  )
}
