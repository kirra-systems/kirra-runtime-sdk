'use client'

import { useRef, useState, type ChangeEvent } from 'react'
import { parkedLidar } from '@/lib/stop-timeline/parked'
import { parseCapture, reviewEpisode, type Capture, type Episode } from '@/lib/stop-timeline/trace'
import { Panel } from './primitives'

const signalLabels = {
  '/kirra/perception_speed_cap': ['Speed cap', 'zero'],
  '/cmd_vel_raw': ['Motion proposals', 'empty'],
  '/odom': ['Reported forward speed', 'zero'],
}

interface View { name: string; capture?: Capture; index: number; episode: Episode }
const archived: View = { name: 'R2 bench · parked lidar loss · 20 Dec 2026', index: 0, episode: parkedLidar }

export function StopTimeline() {
  const [view, setView] = useState<View | null>(archived)
  const [error, setError] = useState('')
  const version = useRef(0)
  const ep = view?.episode
  async function load(event: ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0]
    event.target.value = ''
    if (!file) return
    const seq = ++version.current
    setView(null)
    setError('')
    try {
      if (file.size > 16 * 1024 * 1024) throw Error('Choose a CSV smaller than 16 MiB.')
      const capture = parseCapture(await file.text())
      if (seq === version.current) setView({ name: file.name, capture, index: 0, episode: reviewEpisode(capture, 0) })
    } catch (e) {
      if (seq === version.current) setError(e instanceof Error ? e.message : 'Unable to read trace.')
    }
  }

  return (
    <Panel title="Why did it stop?" subtitle="Recorded lidar-loss evidence">
      <p className="text-sm text-ink">{view?.name ?? (error ? 'Trace unavailable' : 'Reading trace…')}</p>
      {view === archived && <p className="mt-1 text-xs text-muted">Saved trace review · capture.OG6JKdvT · robot already parked</p>}
      <div className="my-3 flex flex-wrap items-center gap-3 text-xs">
        <label>Open a Jetson trace CSV
          <input className="ml-2 max-w-full" type="file" accept=".csv,text/csv" onChange={load} />
        </label>
        {view !== archived && <button className="text-ice underline" onClick={() => {
          version.current++; setError(''); setView(archived)
        }}>Show parked trial</button>}
        {view?.capture && view.capture.gaps.length > 1 && <label>Scan gap{' '}
          <select value={view.index} className="bg-panel" onChange={e => {
            const index = Number(e.target.value)
            try {
              setView({ ...view, index, episode: reviewEpisode(view.capture!, index) })
              setError('')
            } catch (err) {
              setView(null); setError(err instanceof Error ? err.message : 'Invalid trace.')
            }
          }}>{view.capture.gaps.map((gap, i) => <option key={gap.last} value={i}>
            {i + 1} · {((view.capture!.samples[gap.resumed].t - view.capture!.samples[gap.last].t) / 1000).toFixed(3)} s
          </option>)}</select>
        </label>}
      </div>
      {error && <p role="alert" className="text-warn">{error}</p>}
      {ep && <>
        <ol className="space-y-2 border-l border-line pl-4 text-sm">
          <li><strong>0 ms</strong> · Last observed lidar scan</li>
          {ep.refusalMs !== null && <li><strong>+{ep.refusalMs.toFixed(1)} ms</strong> · First governor refusal · <code>TAJ_SUPERSEDED</code></li>}
          <li><strong>+{(ep.gapMs / 1000).toFixed(3)} s</strong> · Lidar scans resumed</li>
          {ep.frameAfterReturnMs !== null && <li><strong>+{((ep.gapMs + ep.frameAfterReturnMs) / 1000).toFixed(3)} s</strong> · Governor issued a frame verdict · {ep.frameVerdict} ({ep.frameAfterReturnMs.toFixed(1)} ms after scan return)</li>}
        </ol>
        {ep.refusalMs === null && <p className="mt-2 text-sm text-warn">Inconclusive · no TAJ_SUPERSEDED refusal observed during this gap.</p>}
        {ep.frameAfterReturnMs === null && <p className="mt-2 text-sm text-warn">First post-return frame verdict unobserved.</p>}
        <h4 className="mt-4 text-sm font-semibold">During the scan gap</h4>
        <ul className="mt-1 space-y-1 text-xs text-muted">{ep.signals.map(s => {
          const [label, baseline] = signalLabels[s.topic]
          return <li key={s.topic}>{label} · {s.samples === 0 ? 'Unmeasured' :
            `${s.samples - s.deviations}/${s.samples} samples ${baseline} · largest gap ${s.largestGapMs.toFixed(1)} ms`}</li>
        })}</ul>
        <dl className="mt-4 grid gap-1 text-sm">
          <div><dt className="inline">Motor-controller receipt</dt> · <dd className="inline">Unmeasured</dd></div>
          <div><dt className="inline font-semibold">Physical stopping time</dt> · <dd className="inline font-semibold">Unmeasured</dd></div>
        </dl>
      </>}
    </Panel>
  )
}
