'use client'

import { useEffect, useState, type ReactNode } from 'react'
import { Panel } from './primitives'

type Issue = { at_ms: number; reason: string }
type Observation = { observed_at_ms: number; last_error: Issue | null }
type Row = {
  robot_id: string
  exporter: (Observation & { queued: number | null; capacity: number; last_export_ms: number | null;
    last_published_ms?: number | null; error_history?: Issue[] }) | null
  restore?: (Observation & { receipt: { completed_at_ms: number; manifest_version: number;
    snapshot_sha256: string; snapshot_captured_at_ms?: number; export_id?: string;
    target: 'r2-simulator'; serial: string; snapshot_origin: 'archive' | 'synthetic' } | null }) | null
  collector: (Observation & { receipt: { captured_at_ms: number; verified_at_ms: number } | null }) | null
}
type Snapshot = { configured: boolean; now_ms: number; robots: Row[]; unavailable_sources?: string[] }
const columns = ['Robot', 'Last export', 'Last verified off-robot copy', 'Backup age', 'Last successful restore', 'Restored manifest version', 'Rehearsed export', 'Queue status', 'Exporter status', 'Error history']
const demo = process.env.NEXT_PUBLIC_KIRRA_STATIC_DEMO === '1'
const freshnessMs = 15 * 60_000

function stamp(ms: number) {
  return new Date(ms).toISOString().slice(0, 19).replace('T', ' ') + ' UTC'
}

function age(ms: number) {
  const min = Math.floor(ms / 60_000)
  if (min < 1) return '<1 min'
  if (min < 60) return `${min} min`
  if (min < 1440) return `${Math.floor(min / 60)}h ${min % 60}m`
  return `${Math.floor(min / 1440)}d ${Math.floor(min % 1440 / 60)}h`
}

function BackupCell({ label, children }: { label: string; children: ReactNode }) {
  return <td className="block px-4 py-1 lg:table-cell lg:py-3">
    <span className="mr-2 text-xs text-muted lg:hidden" aria-hidden="true">{label}</span>
    {children}
  </td>
}

function BackupRow({ row, now, offline }: { row: Row; now: number; offline: boolean }) {
  const { exporter, collector } = row
  const restored = row.restore?.receipt
  const receipt = collector?.receipt
  const staleExport = exporter && (offline || now - exporter.observed_at_ms > freshnessMs)
  const staleCollector = collector && (offline || now - collector.observed_at_ms > freshnessMs)
  const queue = exporter?.queued == null ? 'Unknown' : exporter.queued === 0 ? 'Empty'
    : exporter.queued >= exporter.capacity ? 'Full' : 'Waiting for collection'
  // A verified snapshot proves an export existed even if the queue has since cleared.
  const exported = Math.max(exporter?.last_export_ms ?? 0, receipt?.captured_at_ms ?? 0)
  const latestSuccess = Math.max(exported, exporter?.last_published_ms ?? 0)
  const failure = exporter?.last_error
  const exporterStatus = !exporter ? 'Unknown' : !failure ? 'No failure reported'
    : latestSuccess > failure.at_ms ? 'Recovered' : 'Failed'
  const errors = (exporter?.error_history ?? (failure ? [failure] : [])).map(issue => ({ source: 'Exporter', issue }))
  if (collector?.last_error) errors.push({ source: 'Collector', issue: collector.last_error })
  errors.sort((a, b) => b.issue.at_ms - a.issue.at_ms)
  return (
    <tr className="block border-t border-line pb-3 align-top lg:table-row lg:pb-0">
      <th scope="row" className="block px-4 py-2 text-left font-medium lg:table-cell lg:py-3">{row.robot_id}</th>
      <BackupCell label="Last export">{exported ? stamp(exported) : 'Unknown'}</BackupCell>
      <BackupCell label="Last verified off-robot copy">
        {receipt ? stamp(receipt.verified_at_ms) : collector ? 'No receipt' : 'Unknown'}
        {staleCollector && <div className="text-xs text-warn">Collector report stale</div>}
      </BackupCell>
      <BackupCell label="Backup age">
        {receipt ? age(Math.max(0, now - receipt.captured_at_ms)) : 'Unknown'}
      </BackupCell>
      <BackupCell label="Last successful restore">
        {restored ? <>{stamp(restored.completed_at_ms)}
          <div className="text-xs text-muted">Simulator · {restored.serial} · {restored.snapshot_origin === 'archive' ? 'supplied export' : 'synthetic snapshot'}</div></> : 'No verified restore'}
        {row.restore?.last_error && <div className="text-xs text-warn">
          {row.restore.last_error.reason} · {stamp(row.restore.last_error.at_ms)}
        </div>}
      </BackupCell>
      <BackupCell label="Restored manifest version">{restored?.manifest_version ?? '—'}</BackupCell>
      <BackupCell label="Rehearsed export">
        {restored ? <>
          <span className="break-all">{restored.export_id ?? (restored.snapshot_origin === 'archive' ? 'Supplied export' : 'Synthetic snapshot')}</span>
          {restored.snapshot_captured_at_ms !== undefined && <div className="text-xs text-muted">
            Captured {stamp(restored.snapshot_captured_at_ms)}
          </div>}
          <details className="text-xs text-muted"><summary>Database SHA-256</summary>
            <code className="break-all">{restored.snapshot_sha256}</code>
          </details>
        </> : '—'}
      </BackupCell>
      <BackupCell label="Queue status">
        <span className={staleExport || (exporter?.queued != null && exporter.queued >= exporter.capacity) ? 'text-warn' : undefined}>
          {staleExport ? 'Last seen: ' : ''}{queue}{exporter?.queued != null && ` · ${exporter.queued}/${exporter.capacity}`}
        </span>
        {staleExport && <div className="text-xs text-warn">Exporter report stale</div>}
      </BackupCell>
      <BackupCell label="Exporter status">
        <span className={exporterStatus === 'Failed' ? 'text-warn' : undefined}>
          {staleExport && 'Last seen: '}{exporterStatus}
        </span>
      </BackupCell>
      <BackupCell label="Error history">
        {errors.length ? <ul>{errors.map(({ source, issue }, i) =>
          <li key={`${source}-${issue.at_ms}-${i}`}>{source} · {issue.reason}
            <div className="text-xs text-muted">{stamp(issue.at_ms)}</div>
          </li>)}</ul> : exporter && collector ? 'None reported' : 'Unknown'}
      </BackupCell>
    </tr>
  )
}

export function FleetBackupsPanel({ robotIds }: { robotIds: string[] }) {
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null)
  const [offline, setOffline] = useState(false)
  const [now, setNow] = useState(0)
  useEffect(() => {
    if (demo) return
    const controller = new AbortController()
    let timer: ReturnType<typeof setTimeout>
    let serverOffset = 0
    async function refresh() {
      try {
        const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(8000)])
        const res = await fetch('/api/fleet-backups', { cache: 'no-store', signal })
        if (!res.ok) throw new Error('Backup reports unavailable')
        const data: Snapshot = await res.json()
        if (!Array.isArray(data.robots) || !Number.isFinite(data.now_ms)) throw new Error('Invalid backup status')
        if (controller.signal.aborted) return
        serverOffset = data.now_ms - Date.now()
        setSnapshot(data)
        setOffline(false)
      } catch {
        if (!controller.signal.aborted) setOffline(true)
      } finally {
        if (!controller.signal.aborted) {
          setNow(Date.now() + serverOffset)
          timer = setTimeout(refresh, 30_000)
        }
      }
    }
    void refresh()
    return () => { controller.abort(); clearTimeout(timer) }
  }, [])
  const rows = new Map((snapshot?.robots ?? []).map(row => [row.robot_id, row]))
  for (const id of robotIds) {
    if (!rows.has(id)) rows.set(id, { robot_id: id, exporter: null, collector: null })
  }
  const message = demo ? 'Backup reporting unavailable in the static demo.'
    : offline ? 'Backup reports unavailable.' : !snapshot ? 'Loading backup reports…'
    : !snapshot.configured ? 'Backup reporting is not configured.'
    : snapshot.unavailable_sources?.length ? 'Report source unavailable: ' + snapshot.unavailable_sources.join(', ')
    : !rows.size ? 'No robot backup reports received.' : null

  return (
    <Panel title="Fleet Backups" subtitle="Backup age is measured from the capture time of the last verified off-robot snapshot." dense>
      {message && <p role="status" className="px-4 py-3 text-sm text-muted">{message}</p>}
      {rows.size > 0 && <div className="overflow-x-auto">
        <table className="block w-full text-left text-sm lg:table" aria-label="Fleet backup status">
          <thead className="sr-only text-muted lg:not-sr-only"><tr>{columns.map(c =>
            <th key={c} scope="col" className="px-4 py-2 font-normal">{c}</th>)}</tr></thead>
          <tbody className="block lg:table-row-group">{[...rows.values()].sort((a, b) => a.robot_id.localeCompare(b.robot_id)).map(row =>
            <BackupRow key={row.robot_id} row={row} now={now} offline={offline} />)}</tbody>
        </table>
      </div>}
    </Panel>
  )
}
