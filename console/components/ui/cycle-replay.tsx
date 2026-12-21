'use client'

import { useEffect, useMemo, useState } from 'react'
import { Play, Pause, SkipBack, SkipForward, ChevronLeft, ChevronRight } from 'lucide-react'
import { Panel, Pill, StatusDot } from '@/components/ui/primitives'
import { useRawModal } from '@/components/ui/raw-modal'
import { useReplay } from '@/lib/api/hooks'
import {
  cycleIssuedSpeed, cycleOutcome, cycleTime, findingText,
  SOURCE_LABEL, TRIGGER_LABEL,
  type ReplayCycle, type ReplayEntry, type ReplayView,
} from '@/lib/replay/replay'
import { utcDateTime, utcTime } from '@/lib/format'
import type { Tone } from '@/lib/types'

// Recorded cycle replay — steps through a REAL recorded session one control
// cycle at a time: what perception saw, what the planner proposed and the
// checker decided, what the signed release authorized, and what the motor
// consumer actually did, with every chain anomaly and consistency finding the
// verifier re-derived. Read-only: it renders evidence and changes nothing.

// Rendering bound for the timeline strip / log (a recording can hold
// thousands of cycles). The scrubber still reaches every cycle; only the
// strip and log are windowed around the cursor.
const WINDOW = 120

export function CycleReplay({ recordings }: { recordings: ReplayEntry[] }) {
  const openable = recordings.filter((r) => !r.too_large)
  const [id, setId] = useState<string | null>(openable[0]?.id ?? null)
  useEffect(() => {
    if (id === null || !recordings.some((r) => r.id === id)) setId(openable[0]?.id ?? null)
  }, [recordings]) // eslint-disable-line react-hooks/exhaustive-deps
  const state = useReplay(id)

  return (
    <div className="space-y-6">
      <Panel
        title="Recorded Replay"
        subtitle="cycle-record evidence · joined and re-verified by the verifier · GET /console/replays"
        action={<Pill tone="safe">live · read-only</Pill>}
      >
        <div className="flex flex-wrap items-center gap-3">
          <label className="font-mono text-[10px] uppercase tracking-wider text-faint" htmlFor="replay-recording">Recording</label>
          <select
            id="replay-recording"
            value={id ?? ''}
            onChange={(e) => setId(e.target.value || null)}
            className="min-w-[280px] rounded-lg border border-line bg-panel px-3 py-1.5 font-mono text-[12px] text-ink"
          >
            {recordings.map((r) => (
              <option key={r.id} value={r.id} disabled={r.too_large}>
                {r.id} · {fmtBytes(r.bytes)}{r.modified_ms ? ` · ${utcDateTime(r.modified_ms)}` : ''}{r.too_large ? ' · over size cap' : ''}
              </option>
            ))}
          </select>
          {state.status === 'ready' && <ViewPills view={state.view} />}
        </div>
        {state.status === 'loading' && <p className="mt-3 font-mono text-[11px] text-faint">Loading {state.id}…</p>}
        {state.status === 'error' && (
          <p className="mt-3 font-mono text-[11px] text-crit">Could not open {state.id}: {state.reason}</p>
        )}
        {openable.length === 0 && (
          <p className="mt-3 font-mono text-[11px] text-warn">Every recording is over the replay size cap.</p>
        )}
      </Panel>
      {state.status === 'ready' && <ReplayDeck key={state.id} view={state.view} />}
    </div>
  )
}

function ViewPills({ view }: { view: ReplayView }) {
  const findings = view.summary.with_findings
  return (
    <div className="flex flex-wrap items-center gap-2">
      <Pill tone="ice">{SOURCE_LABEL[view.source]}</Pill>
      {view.trigger && <Pill tone="crit">trigger · {TRIGGER_LABEL[view.trigger]}</Pill>}
      <Pill tone={view.consistent ? 'safe' : 'crit'}>
        {view.consistent ? 'chain consistent' : `${findings} cycle${findings === 1 ? '' : 's'} with findings${view.parse_errors.length ? ` · ${view.parse_errors.length} unparsed line${view.parse_errors.length === 1 ? '' : 's'}` : ''}`}
      </Pill>
      <Pill tone="muted">{view.summary.records} cycles · {view.summary.complete} complete · {view.summary.partial} partial</Pill>
    </div>
  )
}

function firstNotable(cycles: ReplayCycle[]): number {
  const i = cycles.findIndex((c) => c.findings.length > 0 || c.triggers.length > 0)
  return i < 0 ? 0 : i
}

function ReplayDeck({ view }: { view: ReplayView }) {
  const cycles = view.cycles
  const [i, setI] = useState(() => firstNotable(cycles))
  const [playing, setPlaying] = useState(false)
  const raw = useRawModal()
  const last = Math.max(0, cycles.length - 1)
  const c = cycles[Math.min(i, last)]

  useEffect(() => {
    if (!playing) return
    if (i >= last) { setPlaying(false); return }
    const t = setTimeout(() => setI((p) => Math.min(last, p + 1)), 600)
    return () => clearTimeout(t)
  }, [playing, i, last])

  const maxSpeed = useMemo(
    () => Math.max(0.1, ...cycles.map((x) => Math.max(cycleIssuedSpeed(x), Math.abs(x.record.release?.linear_mps ?? 0)))),
    [cycles],
  )
  const lo = Math.max(0, Math.min(i - WINDOW / 2, cycles.length - WINDOW))
  const windowed = cycles.slice(lo, lo + WINDOW)
  const notable = useMemo(
    () => cycles.map((x, idx) => ({ x, idx })).filter(({ x }) => x.findings.length > 0 || x.triggers.length > 0).map(({ idx }) => idx),
    [cycles],
  )
  const jump = (dir: 1 | -1) => {
    const next = dir > 0 ? notable.find((n) => n > i) : [...notable].reverse().find((n) => n < i)
    if (next !== undefined) { setPlaying(false); setI(next) }
  }

  if (!c) {
    return <Panel title="Replay"><p className="font-mono text-[12px] text-faint">This recording holds no cycles.</p></Panel>
  }
  const outcome = cycleOutcome(c)
  const t = cycleTime(c)

  return (
    <>
      <Panel
        title="Replay"
        subtitle={`cycle ${i + 1} of ${cycles.length} · scan ${c.record.scan_sequence || '— (unbound)'}${t ? ` · ${utcDateTime(t)}` : ''}`}
        action={
          <div className="flex items-center gap-1.5">
            <DeckBtn onClick={() => { setPlaying(false); setI(0) }} label="To start"><SkipBack className="h-3.5 w-3.5" /></DeckBtn>
            <DeckBtn onClick={() => jump(-1)} label="Previous notable cycle"><ChevronLeft className="h-3.5 w-3.5" /></DeckBtn>
            <DeckBtn onClick={() => setPlaying((p) => !p)} label={playing ? 'Pause' : 'Play'} primary>{playing ? <Pause className="h-3.5 w-3.5" /> : <Play className="h-3.5 w-3.5" />}</DeckBtn>
            <DeckBtn onClick={() => jump(1)} label="Next notable cycle"><ChevronRight className="h-3.5 w-3.5" /></DeckBtn>
            <DeckBtn onClick={() => { setPlaying(false); setI(last) }} label="To end"><SkipForward className="h-3.5 w-3.5" /></DeckBtn>
          </div>
        }
      >
        <div className="mb-5">
          <div className="relative flex items-end gap-px">
            {windowed.map((x, k) => {
              const idx = lo + k
              const o = cycleOutcome(x)
              const h = 10 + (Math.max(cycleIssuedSpeed(x), Math.abs(x.record.release?.linear_mps ?? 0)) / maxSpeed) * 50
              return (
                <button
                  key={idx}
                  onClick={() => { setPlaying(false); setI(idx) }}
                  className="group relative flex flex-1 flex-col items-center justify-end"
                  style={{ height: 64 }}
                  aria-label={`cycle ${idx + 1} · ${o.label}`}
                >
                  <span className={`w-full rounded-sm ${barBg(o.tone)} ${idx === i ? 'opacity-100' : 'opacity-40 group-hover:opacity-70'}`} style={{ height: h }} />
                  {x.triggers.length > 0 && <span className="absolute -top-1 h-1.5 w-1.5 rounded-full bg-crit" />}
                </button>
              )
            })}
          </div>
          <div className="mt-2 flex items-center justify-between font-mono text-[10px] text-faint">
            <span>bar height = released / issued speed · color = cycle outcome</span>
            <span className="text-crit">● capture trigger</span>
          </div>
          <input
            type="range" min={0} max={last} value={i}
            onChange={(e) => { setPlaying(false); setI(Number(e.target.value)) }}
            className="mt-3 w-full accent-ice"
            aria-label="scrub cycles"
          />
        </div>

        <div className="mb-4 flex flex-wrap items-center gap-2">
          <span className={`rounded px-2 py-1 font-mono text-[13px] font-semibold ${badge(outcome.tone)}`}>{outcome.label}</span>
          {c.triggers.map((tr) => <Pill key={tr} tone="crit">{TRIGGER_LABEL[tr]}</Pill>)}
          {c.record.completeness.kind === 'partial' && (
            <Pill tone="warn">missing · {c.record.completeness.missing.join(', ')}</Pill>
          )}
          <button
            onClick={() => raw.open({ title: `Cycle ${i + 1}`, subtitle: `scan ${c.record.scan_sequence} · ${outcome.label}`, data: c })}
            className="ml-auto rounded-lg border border-line px-2.5 py-1 font-mono text-[10px] uppercase tracking-wider text-faint hover:bg-ink/[0.04] hover:text-ink"
          >
            raw cycle
          </button>
        </div>

        <StageChain c={c} />

        {(c.findings.length > 0 || c.record.anomalies.length > 0) && (
          <div className="mt-4 space-y-2">
            {c.findings.map((f, k) => (
              <div key={`f${k}`} className="rounded-lg border border-crit/30 bg-crit/5 p-3">
                <div className="font-mono text-[10px] uppercase tracking-wider text-crit">consistency finding · {f.finding}</div>
                <p className="mt-1 text-[12px] text-ink">{findingText(f)}</p>
                <p className="mt-1 font-mono text-[10px] text-faint">{JSON.stringify(f.fields)}</p>
              </div>
            ))}
            {c.record.anomalies.map((a, k) => (
              <div key={`a${k}`} className="rounded-lg border border-warn/30 bg-warn/5 p-3">
                <div className="font-mono text-[10px] uppercase tracking-wider text-warn">chain anomaly · {a.field}</div>
                <p className="mt-1 break-all font-mono text-[11px] text-ink">{a.detail}</p>
              </div>
            ))}
          </div>
        )}
      </Panel>

      <Panel title="Cycle Log" subtitle={`${cycles.length} recorded cycles${cycles.length > WINDOW ? ` · showing ${lo + 1}–${lo + windowed.length}` : ''}`} dense>
        <ul>
          {windowed.map((x, k) => {
            const idx = lo + k
            const o = cycleOutcome(x)
            const tt = cycleTime(x)
            const p = x.record.proposal
            const r = x.record.release
            return (
              <li
                key={idx}
                onClick={() => { setPlaying(false); setI(idx) }}
                className={`flex cursor-pointer items-center gap-4 border-b border-line px-4 py-2 last:border-0 hover:bg-ink/[0.02] ${idx === i ? 'bg-ink/[0.04]' : ''}`}
              >
                <span className="w-12 shrink-0 font-mono text-[11px] text-faint">#{idx + 1}</span>
                <span className="w-20 shrink-0 font-mono text-[11px] text-muted">scan {x.record.scan_sequence || '—'}</span>
                <span className="w-24 shrink-0 font-mono text-[11px] text-muted">{tt ? clockMs(tt) : '—'}</span>
                <span className={`w-24 shrink-0 rounded px-1.5 py-0.5 text-center font-mono text-[10px] font-semibold ${badge(o.tone)}`}>{o.label}</span>
                <span className="min-w-0 flex-1 truncate font-mono text-[11px] text-ink">
                  {p ? `${p.verdict}${p.reason_code ? ` · ${p.reason_code}` : ''}` : 'no proposal'}
                  {r ? ` · released ${r.linear_mps.toFixed(2)} m/s` : ''}
                  {x.findings.length ? ` · ${x.findings.length} finding${x.findings.length > 1 ? 's' : ''}` : ''}
                </span>
              </li>
            )
          })}
        </ul>
      </Panel>

      {view.parse_errors.length > 0 && (
        <Panel title="Unparsed Lines" subtitle="reported by line number, never dropped">
          <ul className="space-y-1 font-mono text-[11px]">
            {view.parse_errors.slice(0, 50).map((p) => (
              <li key={p.line} className="text-crit">line {p.line}: <span className="text-muted">{p.error}</span></li>
            ))}
          </ul>
        </Panel>
      )}
      {raw.modal}
    </>
  )
}

function StageChain({ c }: { c: ReplayCycle }) {
  const { perception: pe, proposal: pr, release: re, actuation: ac } = c.record
  return (
    <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-4">
      <StageCard label="1 · Perception" present={!!pe} tone={pe ? (pe.camera_healthy === false ? 'warn' : 'safe') : 'muted'}>
        {pe && (
          <>
            <Row k="speed cap (raw)" v={`${pe.raw_speed_cap_mps.toFixed(2)} m/s`} />
            <Row k="speed cap (stabilized)" v={`${pe.stabilized_speed_cap_mps.toFixed(2)} m/s`} strong />
            <Row k="objects" v={String(pe.object_count)} />
            <Row k="camera" v={pe.camera_healthy === null ? 'not configured' : pe.camera_healthy ? 'healthy' : 'unhealthy'} />
            <Row k="evidence" v={short(pe.evidence_digest)} />
            <Row k="stage time" v={`${pe.stage_duration_ms} ms`} />
          </>
        )}
      </StageCard>
      <StageCard label="2 · Proposal + verdict" present={!!pr} tone={pr ? (pr.admitted ? 'safe' : 'crit') : 'muted'}>
        {pr && (
          <>
            <Row k="checker verdict" v={pr.verdict} strong />
            <Row k="admitted" v={pr.admitted ? 'yes' : 'no'} />
            {pr.reason_code && <Row k="reason" v={pr.reason_code} />}
            <Row k="proposal" v={short(pr.proposal_digest)} />
            <Row k="bound evidence" v={short(pr.evidence_digest)} />
            <Row k="stage time" v={`${pr.stage_duration_ms} ms`} />
          </>
        )}
      </StageCard>
      <StageCard label="3 · Signed release" present={!!re} tone={re ? 'ice' : 'muted'}>
        {re && (
          <>
            <Row k="linear" v={`${re.linear_mps.toFixed(3)} m/s`} strong />
            <Row k="angular" v={`${re.angular_rad_s.toFixed(3)} rad/s`} />
            <Row k="release seq · nonce" v={`${re.release_sequence} · ${re.release_nonce}`} />
            <Row k="expires" v={`${clockMs(re.expires_at_ms)} UTC`} />
            {re.consumer_epoch !== undefined && <Row k="consumer epoch" v={String(re.consumer_epoch)} />}
            {re.gateway_capture_ref && <Row k="gateway decision" v={`#${re.gateway_capture_ref.decision_seq}`} />}
          </>
        )}
      </StageCard>
      <StageCard
        label="4 · Actuation"
        present={!!ac}
        tone={!ac ? 'muted' : ac.outcome.kind === 'actuated' ? 'safe' : ac.outcome.kind === 'refused' ? 'crit' : 'warn'}
      >
        {ac && (
          <>
            <Row k="outcome" v={ac.outcome.kind === 'refused' ? `refused · ${ac.outcome.reason}` : ac.outcome.kind === 'liveness_ramp' ? 'liveness ramp (decel step)' : 'actuated'} strong />
            <Row k="issued linear" v={ac.issued_linear_mps === undefined ? 'nothing issued' : `${ac.issued_linear_mps.toFixed(3)} m/s`} />
            <Row k="issued angular" v={ac.issued_angular_rad_s === undefined ? '—' : `${ac.issued_angular_rad_s.toFixed(3)} rad/s`} />
            <Row k="for release" v={`${ac.release_sequence} · ${ac.release_nonce}`} />
          </>
        )}
      </StageCard>
    </div>
  )
}

function StageCard({ label, present, tone, children }: { label: string; present: boolean; tone: Tone; children: React.ReactNode }) {
  return (
    <div className={`rounded-lg border bg-panel p-4 ${present ? 'border-line' : 'border-dashed border-line opacity-70'}`}>
      <div className="flex items-center gap-2">
        <StatusDot tone={tone} />
        <span className="font-mono text-[10px] uppercase tracking-wider text-faint">{label}</span>
      </div>
      <div className="mt-3 space-y-1.5">
        {present ? children : <p className="font-mono text-[11px] text-faint">not witnessed for this cycle</p>}
      </div>
    </div>
  )
}

function Row({ k, v, strong }: { k: string; v: string; strong?: boolean }) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <span className="font-mono text-[10px] text-faint">{k}</span>
      <span className={`truncate font-mono ${strong ? 'text-[13px] font-semibold text-ink' : 'text-[11px] text-muted'}`}>{v}</span>
    </div>
  )
}

function DeckBtn({ children, onClick, label, primary }: { children: React.ReactNode; onClick: () => void; label: string; primary?: boolean }) {
  return (
    <button
      onClick={onClick}
      aria-label={label}
      title={label}
      className={`flex h-8 w-8 items-center justify-center rounded-lg border transition-colors ${primary ? 'border-ice/40 bg-ice/10 text-ice hover:bg-ice/20' : 'border-line text-faint hover:bg-ink/[0.04] hover:text-ink'}`}
    >
      {children}
    </button>
  )
}

const clockMs = (ms: number) => `${utcTime(ms)}.${String(ms % 1000).padStart(3, '0')}`
const short = (d: string) => (d.length > 16 ? `${d.slice(0, 8)}…${d.slice(-6)}` : d)
function fmtBytes(n: number) { return n < 1024 ? `${n} B` : n < 1 << 20 ? `${(n / 1024).toFixed(1)} KiB` : `${(n / (1 << 20)).toFixed(1)} MiB` }
function badge(t: Tone) { return t === 'safe' ? 'bg-safe/15 text-safe' : t === 'warn' ? 'bg-warn/15 text-warn' : t === 'crit' ? 'bg-crit/15 text-crit' : t === 'ice' ? 'bg-ice/15 text-ice' : 'bg-ink/10 text-muted' }
function barBg(t: Tone) { return t === 'safe' ? 'bg-safe' : t === 'warn' ? 'bg-warn' : t === 'crit' ? 'bg-crit' : t === 'ice' ? 'bg-ice' : 'bg-muted' }
