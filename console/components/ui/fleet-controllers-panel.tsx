'use client'

import { useEffect, useState } from 'react'
import { Panel } from './primitives'

type Controller = {
  robot_id: string; mcu: string | null; firmware: string; firmware_version?: string | null
  readings?: {
    battery_v: number | null; imu: string; stop_key: boolean | null
    state?: string; faults?: string[]; actuation_locked?: boolean; speed_mps?: number | null
  } | null
  capabilities: string[]
  source: string; verified_ms: number; health: 'Receiving' | 'Stale' | 'Unobserved'
  age_ms: number | null; remaining_ms: number
  session: { digest: string; boot: number; attempt: number } | null
  window: { mean_ms: number; max_ms: number; reports: number } | null
}
const STATES: Record<string, string> = {
  boot: 'Starting', self_test: 'Checking itself', standby: 'Standing by', armed: 'Armed, not driving',
  active: 'Driving enabled', controlled_stop: 'Stopping', fault_latched: 'Stopped by a fault',
  firmware_update: 'Updating firmware',
}
const FAULTS: Record<string, string> = {
  emergency_stop: 'Stop key pressed', command_timeout: 'Drive commands stopped arriving',
  brownout: 'Supply voltage dipped', battery_undervoltage: 'Battery too low',
  battery_overcurrent: 'Battery current too high', motor_overtemperature: 'Motor too hot',
  control_deadline_missed: 'Control loop ran late', encoder_implausible: 'Wheel sensor reading impossible',
  motor_runaway: 'Wheels moving without a command', steering_implausible: 'Steering reading impossible',
  imu_invalid: 'Motion sensor not working', communication_corrupt: 'Link to the computer is unreliable',
  configuration_invalid: 'Not calibrated yet', watchdog_precursor: 'Control loop nearly stopped',
  self_test_failed: 'Self-test failed',
}
const demo = process.env.NEXT_PUBLIC_KIRRA_STATIC_DEMO === '1'

export function FleetControllersPanel({ robotIds }: { robotIds: string[] }) {
  const [rows, setRows] = useState<Controller[]>([])
  const [message, setMessage] = useState(demo ? 'Controller observations unavailable in demo mode.' : 'Loading controller observations…')
  const [elapsed, setElapsed] = useState(Infinity)
  useEffect(() => {
    if (demo) return
    const abort = new AbortController()
    let timer: ReturnType<typeof setTimeout>
    let measured = -Infinity
    const clock = setInterval(() => setElapsed(performance.now() - measured), 100)
    async function refresh() {
      const start = performance.now()
      let delay = 500
      try {
        const response = await fetch('/api/fleet-controllers', { cache: 'no-store', signal: abort.signal })
        if (!response.ok) throw new Error()
        const result = await response.json()
        if (abort.signal.aborted) return
        measured = start
        setElapsed(performance.now() - measured)
        setRows(result.robots)
        setMessage(result.configured ? '' : 'Controller reporting is not configured.')
        if (!result.configured) delay = 5000
      } catch {
        if (abort.signal.aborted) return
        measured = -Infinity
        setElapsed(Infinity)
        setMessage('Controller feed unavailable.')
        delay = 2000
      } finally {
        if (!abort.signal.aborted) timer = setTimeout(refresh, delay)
      }
    }
    void refresh()
    return () => { abort.abort(); clearTimeout(timer); clearInterval(clock) }
  }, [])
  const ids = Array.from(new Set([...robotIds, ...rows.map(row => row.robot_id)])).sort()
  return <Panel title="Controllers" subtitle="Board identity and encoder link health by robot.">
    {message && <p role="status" className="text-sm text-muted">{message}</p>}
    {!ids.length && !message && <p className="text-sm text-muted">No controller observations received.</p>}
    {ids.map(id => {
      const row = rows.find(r => r.robot_id === id)
      if (!row) return <p key={id} className="py-2 text-sm text-muted">{id} · Controller unobserved</p>
      // Age/status are a server snapshot. Expire it even if the next fetch hangs.
      const health = elapsed < row.remaining_ms ? row.health : 'Unobserved'
      return <section key={id} className="space-y-1 border-b border-line py-3 text-sm last:border-0">
        <div className="flex items-baseline justify-between gap-4">
          <strong className="font-mono text-ink">{id}</strong>
          <span className={health === 'Receiving' ? 'text-safe' : health === 'Stale' ? 'text-warn' : 'text-muted'}>{health}</span>
        </div>
        <p>MCU {row.mcu ? row.mcu + ' (commissioned)' : 'unknown'} · Firmware {row.firmware}{row.firmware_version && ` ${row.firmware_version}`}</p>
        {health === 'Receiving' && row.readings && <>
          {row.readings.state && <>
            <p className={row.readings.state === 'fault_latched' ? 'text-warn' : undefined}>State · {STATES[row.readings.state]}</p>
            {row.readings.faults?.map(fault => <p key={fault} className="text-warn">Fault · {FAULTS[fault] ?? fault}</p>)}
            <p>Speed · {row.readings.speed_mps == null ? 'Not calibrated yet' : `${row.readings.speed_mps.toFixed(2)} m/s`}</p>
          </>}
          <p>Battery · {row.readings.battery_v === null ? 'No reading' : `${row.readings.battery_v.toFixed(1)} V`}</p>
          <p>Motion sensor · {row.readings.imu === 'running' ? 'OK' : row.readings.imu}</p>
          <p className={row.readings.stop_key ? 'text-warn' : undefined}>Stop key · {
            row.readings.stop_key === null ? 'No reading' : row.readings.stop_key ? 'Pressed, reset the board to continue' : 'Not pressed'}</p>
        </>}
        <p>Motor actuation and steering · {
          health === 'Receiving' && row.readings?.actuation_locked ? 'Locked in this firmware' : 'Untested'}</p>
        <p className="text-xs text-muted">Last verified {new Date(row.verified_ms).toISOString()} · {row.source}</p>
        <details className="text-xs text-muted"><summary>Details</summary>
          {row.session && <p className="break-all font-mono">Boot {row.session.boot} · Attempt {row.session.attempt} · SHA-256 {row.session.digest}</p>}
          <p>Verified capabilities · {row.capabilities.join(', ') || 'None observed'}</p>
          {health !== 'Unobserved' && <p>Report age at observation · {row.age_ms} ms</p>}
          {row.window && <p>Last measured window · {row.window.reports} reports · Mean {row.window.mean_ms.toFixed(2)} ms · Longest gap {row.window.max_ms.toFixed(2)} ms</p>}
        </details>
      </section>
    })}
  </Panel>
}
