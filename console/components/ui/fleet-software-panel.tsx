'use client'

import { useEffect, useState } from 'react'
import { Panel } from './primitives'

type Report = {
  robot_id: string
  components: { name: string; status: string | null; version: string | null; build_id: string | null }[]
  remaining_ms: number
  age_ms: number | null
  last_request: string | null
  last_verdict: string | null
}

const demo = process.env.NEXT_PUBLIC_KIRRA_STATIC_DEMO === '1'

export function FleetSoftwarePanel() {
  const [rows, setRows] = useState<Report[]>([])
  const [message, setMessage] = useState('Loading software reports…')
  const [start, setStart] = useState(0)
  const [now, setNow] = useState(0)
  useEffect(() => {
    if (demo) return
    let closed = false
    let poll: ReturnType<typeof setTimeout>
    const abort = new AbortController()
    const clock = setInterval(() => setNow(performance.now()), 500)
    async function read() {
      const began = performance.now()
      try {
        const res = await fetch('/api/fleet-software', { cache: 'no-store', signal: abort.signal })
        if (!res.ok) throw Error()
        const data = await res.json()
        if (closed) return
        setRows(data.robots)
        setMessage(!data.configured ? 'Software reporting is not configured.' : data.robots.length ? '' : 'Awaiting the first software report.')
        setStart(began)
        setNow(performance.now())
      } catch {
        if (!closed) setMessage('Software feed unavailable.')
      } finally {
        if (!closed) poll = setTimeout(read, 3000)
      }
    }
    void read()
    return () => { closed = true; abort.abort(); clearInterval(clock); clearTimeout(poll) }
  }, [])
  return <Panel title="Software and commands" subtitle="Services and ROS nodes observed on the robot">
    {(demo || message) && <p className="text-sm text-muted">{demo ? 'Software reporting unavailable in demo mode.' : message}</p>}
    {rows.map(row => {
      const elapsed = Math.max(0, now - start)
      const fresh = !message && elapsed < row.remaining_ms
      const age = row.age_ms === null ? 'unknown age' : Math.floor((row.age_ms + elapsed) / 1000) + ' s ago'
      return <section key={row.robot_id} className="space-y-2 py-2 text-sm">
        <p><strong>{row.robot_id}</strong> · {fresh ? 'Sampled' : 'Last observation'} · {age}</p>
        <ul className="divide-y divide-line">{row.components.map((c, i) => <li key={i} className="py-2">
          <strong>{c.name}</strong> · {fresh ? 'Version' : 'Last reported version'} {c.version ?? 'unknown'}
          {(c.build_id || ['Kirra verifier', 'Occy planner', 'Mick commands'].includes(c.name)) &&
            <p className="break-all text-xs text-muted">{fresh ? 'Build ID' : 'Last reported build ID'} · <code>{c.build_id ?? 'unknown'}</code></p>}
          <p className="text-muted">{fresh ? c.status ?? 'Unknown' : 'Current state unknown'}</p>
        </li>)}</ul>
        <p>Mick command feed · {fresh ? row.last_request ?? 'Unknown' : 'Unavailable'}</p>
        <p>Latest Kirra verdict (independent) · {fresh ? row.last_verdict ?? 'Unknown' : 'Unavailable'}</p>
        <p className="text-muted">Stop delivery and physical stop · Unconfirmed by these feeds</p>
      </section>
    })}
  </Panel>
}
