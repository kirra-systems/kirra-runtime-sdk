'use client'

import { useEffect, useState } from 'react'
import { Panel } from './primitives'

type Metrics = Partial<Record<'gpu_pct' | 'gpu_c' | 'cpu_c' | 'ram_used_mb' | 'ram_total_mb' | 'power_w', number>>
type Compute = {
  robot_id: string; model: string; l4t: string | null; jetpack: string | null
  bootloader: string | null; slot: string | null; health: 'Fresh' | 'Stale' | 'Unobserved'
  age_ms: number | null; remaining_ms: number; metrics: Metrics | null
}
const demo = process.env.NEXT_PUBLIC_KIRRA_STATIC_DEMO === '1'
const value = (n: number | undefined, unit: string) => n === undefined ? '—' : n + unit

export function FleetComputePanel({ robotIds }: { robotIds: string[] }) {
  const [rows, setRows] = useState<Compute[]>([])
  const [message, setMessage] = useState(demo ? 'Compute reporting unavailable in demo mode.' : 'Loading compute reports…')
  const [received, setReceived] = useState(0)
  const [clock, setClock] = useState(0)
  useEffect(() => {
    if (demo) return
    const abort = new AbortController()
    let timer: ReturnType<typeof setTimeout>
    const tick = setInterval(() => setClock(performance.now()), 250)
    async function poll() {
      const start = performance.now()
      try {
        const res = await fetch('/api/fleet-compute', { cache: 'no-store', signal: abort.signal })
        if (!res.ok) throw new Error()
        const data = await res.json()
        if (abort.signal.aborted) return
        setRows(data.robots)
        setReceived(start)
        setClock(performance.now())
        setMessage(data.configured ? '' : 'Compute reporting is not configured.')
      } catch {
        if (!abort.signal.aborted) setMessage('Compute feed unavailable.')
      } finally {
        if (!abort.signal.aborted) timer = setTimeout(poll, 1000)
      }
    }
    void poll()
    return () => { abort.abort(); clearTimeout(timer); clearInterval(tick) }
  }, [])
  const ids = Array.from(new Set([...robotIds, ...rows.map(r => r.robot_id)])).sort()
  return <Panel title="Compute" subtitle="Onboard computer and host-reported readings · stale after 5 seconds">
    {message && <p className="text-sm text-muted" role="status">{message}</p>}
    {!message && !ids.length && <p className="text-sm text-muted">No compute reports received.</p>}
    {ids.map(id => {
      const row = rows.find(r => r.robot_id === id)
      if (!row) return <p key={id} className="py-2 text-sm text-muted">{id} · Compute unobserved</p>
      const elapsed = Math.max(0, clock - received)
      const health = row.health === 'Fresh' && elapsed >= row.remaining_ms ? 'Stale' : row.health
      const m = health === 'Fresh' && row.metrics
      return <section key={id} className="space-y-1 border-b border-line py-3 text-sm last:border-0">
        <div className="flex justify-between gap-4"><strong className="font-mono">{id}</strong>
          <span className={health === 'Fresh' ? 'text-safe' : health === 'Stale' ? 'text-warn' : 'text-muted'}>{health}</span></div>
        <p>{row.model}</p>
        <p>Jetson Linux (L4T) {row.l4t ?? 'unknown'} · JetPack {row.jetpack ?? 'unknown'}</p>
        <p>Bootloader {row.bootloader ?? 'unknown'} · Current slot {row.slot ?? 'unknown'}</p>
        {m && <div><p>GPU usage {value(m.gpu_pct, '%')} · GPU {value(m.gpu_c, ' °C')} · CPU {value(m.cpu_c, ' °C')}</p>
          <p>RAM {value(m.ram_used_mb, '')} / {value(m.ram_total_mb, ' MB')} · Input power {value(m.power_w, ' W')}</p></div>}
        {row.age_ms !== null && <p className="text-xs text-muted">Last sample {((row.age_ms + elapsed) / 1000).toFixed(1)} s ago</p>}
      </section>
    })}
  </Panel>
}
