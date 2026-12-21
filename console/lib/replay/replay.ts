// Recorded cycle replay — the console's contract for the verifier's
// AUDITOR-scoped `GET /console/replays` and `GET /console/replays/{id}`.
//
// The verifier joins the #1215 cycle-record evidence the R2 witnesses write
// (perception → proposal → release → actuation, one record per control cycle)
// and re-verifies every record with the same functions `kirra-replay --joined`
// runs. This file is the hand-written TypeScript side of that wire shape. The
// canonical fixture is `contracts/console_replay_v1.json`, emitted by the Rust
// test `replays::tests::console_replay_contract_fixture_is_current`; the
// conformance test `replay.test.mjs` next to this file decodes the same file.
//
// Read-only by construction: nothing here writes anywhere. The console reads
// through the same-origin GET-only proxy, which keeps the token server-side.
//
// FAIL-CLOSED decoding: an unknown source, actuation outcome, trigger or stage
// shape THROWS rather than rendering as something it is not. A replay that
// quietly showed an unrecognized outcome as "actuated" would be the flight
// recorder lying about the flight. The one tolerated unknown is a consistency
// FINDING tag: it is still shown, verbatim and marked as unrecognized, because
// hiding a finding is worse than presenting it plainly.

import type { Tone } from '@/lib/types'

export const REPLAY_CONTRACT_VERSION = 1

export type ReplaySource = 'stage_events' | 'joined_artifact' | 'incident_capture'
const SOURCES: readonly string[] = ['stage_events', 'joined_artifact', 'incident_capture']

export type CaptureTrigger =
  | 'DENY_VERDICT' | 'TOKEN_REJECTION' | 'STALE_FRAME' | 'MRC_ENTRY' | 'DEADLINE_MISS' | 'LIVENESS_RAMP'
const TRIGGERS: readonly string[] = [
  'DENY_VERDICT', 'TOKEN_REJECTION', 'STALE_FRAME', 'MRC_ENTRY', 'DEADLINE_MISS', 'LIVENESS_RAMP',
]

export type Stage = 'perception' | 'proposal' | 'release' | 'actuation'
const STAGES: readonly string[] = ['perception', 'proposal', 'release', 'actuation']

export interface PerceptionEvent {
  scan_sequence: number
  camera_sequence: number | null
  tracker_generation: number
  evidence_digest: string
  raw_speed_cap_mps: number
  stabilized_speed_cap_mps: number
  object_count: number
  camera_healthy: boolean | null
  t_wall_ms: number
  stage_duration_ms: number
}

export interface ProposalEvent {
  scan_sequence: number
  proposal_digest: string
  evidence_digest: string
  verdict: string
  admitted: boolean
  reason_code: string | null
  t_wall_ms: number
  stage_duration_ms: number
}

export interface CaptureRecordRef { decision_seq: number; proposal_digest: string; source: string }

export interface ReleaseEvent {
  scan_sequence: number
  proposal_digest: string
  evidence_digest: string
  release_sequence: number
  release_nonce: number
  linear_mps: number
  angular_rad_s: number
  expires_at_ms: number
  t_wall_ms: number
  stage_duration_ms: number
  gateway_capture_ref?: CaptureRecordRef
  consumer_epoch?: number
}

export type ActuationOutcome =
  | { kind: 'actuated' }
  | { kind: 'refused'; reason: string }
  | { kind: 'liveness_ramp' }

export interface ActuationEvent {
  release_sequence: number
  release_nonce: number
  outcome: ActuationOutcome
  issued_linear_mps?: number
  issued_angular_rad_s?: number
  t_wall_ms: number
}

export type Completeness = { kind: 'complete' } | { kind: 'partial'; missing: Stage[] }

export interface JoinAnomaly { field: string; detail: string }

export interface JoinedCycleRecord {
  scan_sequence: number
  completeness: Completeness
  anomalies: JoinAnomaly[]
  perception?: PerceptionEvent
  proposal?: ProposalEvent
  release?: ReleaseEvent
  actuation?: ActuationEvent
}

/** A consistency finding: its tag plus every value it compared, verbatim. */
export interface ConsistencyFinding { finding: string; fields: Record<string, unknown> }

export interface ReplayCycle {
  record: JoinedCycleRecord
  findings: ConsistencyFinding[]
  triggers: CaptureTrigger[]
}

export interface ReplayView {
  id: string
  source: ReplaySource
  trigger: CaptureTrigger | null
  events_evicted_before_capture: number | null
  parse_errors: { line: number; error: string }[]
  summary: { records: number; complete: number; partial: number; with_findings: number; with_anomalies: number }
  consistent: boolean
  cycles: ReplayCycle[]
}

export interface ReplayEntry {
  id: string
  format: 'stage_events' | 'joined'
  bytes: number
  modified_ms: number
  too_large: boolean
}

export interface ReplayList { recordings: ReplayEntry[]; max_file_bytes: number }

// ── Decoding ─────────────────────────────────────────────────────────────

export class ReplayContractError extends Error {
  constructor(msg: string) { super(`replay contract: ${msg}`); this.name = 'ReplayContractError' }
}

type Obj = Record<string, unknown>
function obj(v: unknown, where: string): Obj {
  if (typeof v !== 'object' || v === null || Array.isArray(v)) throw new ReplayContractError(`${where} is not an object`)
  return v as Obj
}
function arr(v: unknown, where: string): unknown[] {
  if (!Array.isArray(v)) throw new ReplayContractError(`${where} is not an array`)
  return v
}
function num(o: Obj, k: string, where: string): number {
  const v = o[k]
  if (typeof v !== 'number') throw new ReplayContractError(`${where}.${k} is not a number`)
  return v
}
function str(o: Obj, k: string, where: string): string {
  const v = o[k]
  if (typeof v !== 'string') throw new ReplayContractError(`${where}.${k} is not a string`)
  return v
}
function bool(o: Obj, k: string, where: string): boolean {
  const v = o[k]
  if (typeof v !== 'boolean') throw new ReplayContractError(`${where}.${k} is not a boolean`)
  return v
}
function optNum(o: Obj, k: string, where: string): number | null {
  const v = o[k]
  if (v === null || v === undefined) return null
  if (typeof v !== 'number') throw new ReplayContractError(`${where}.${k} is not a number or null`)
  return v
}
function member<T extends string>(v: unknown, set: readonly string[], where: string): T {
  if (typeof v !== 'string' || !set.includes(v)) {
    throw new ReplayContractError(`${where} is ${JSON.stringify(v)}, which this console does not know how to present — refusing rather than guessing`)
  }
  return v as T
}

function decodePerception(raw: unknown, w: string): PerceptionEvent {
  const o = obj(raw, w)
  const cam = o.camera_healthy
  if (cam !== null && cam !== undefined && typeof cam !== 'boolean') throw new ReplayContractError(`${w}.camera_healthy is not a boolean or null`)
  return {
    scan_sequence: num(o, 'scan_sequence', w),
    camera_sequence: optNum(o, 'camera_sequence', w),
    tracker_generation: num(o, 'tracker_generation', w),
    evidence_digest: str(o, 'evidence_digest', w),
    raw_speed_cap_mps: num(o, 'raw_speed_cap_mps', w),
    stabilized_speed_cap_mps: num(o, 'stabilized_speed_cap_mps', w),
    object_count: num(o, 'object_count', w),
    camera_healthy: (cam ?? null) as boolean | null,
    t_wall_ms: num(o, 't_wall_ms', w),
    stage_duration_ms: num(o, 'stage_duration_ms', w),
  }
}

function decodeProposal(raw: unknown, w: string): ProposalEvent {
  const o = obj(raw, w)
  const rc = o.reason_code
  if (rc !== null && rc !== undefined && typeof rc !== 'string') throw new ReplayContractError(`${w}.reason_code is not a string or null`)
  return {
    scan_sequence: num(o, 'scan_sequence', w),
    proposal_digest: str(o, 'proposal_digest', w),
    evidence_digest: str(o, 'evidence_digest', w),
    verdict: str(o, 'verdict', w),
    admitted: bool(o, 'admitted', w),
    reason_code: (rc ?? null) as string | null,
    t_wall_ms: num(o, 't_wall_ms', w),
    stage_duration_ms: num(o, 'stage_duration_ms', w),
  }
}

function decodeRelease(raw: unknown, w: string): ReleaseEvent {
  const o = obj(raw, w)
  const out: ReleaseEvent = {
    scan_sequence: num(o, 'scan_sequence', w),
    proposal_digest: str(o, 'proposal_digest', w),
    evidence_digest: str(o, 'evidence_digest', w),
    release_sequence: num(o, 'release_sequence', w),
    release_nonce: num(o, 'release_nonce', w),
    linear_mps: num(o, 'linear_mps', w),
    angular_rad_s: num(o, 'angular_rad_s', w),
    expires_at_ms: num(o, 'expires_at_ms', w),
    t_wall_ms: num(o, 't_wall_ms', w),
    stage_duration_ms: num(o, 'stage_duration_ms', w),
  }
  if (o.gateway_capture_ref !== undefined && o.gateway_capture_ref !== null) {
    const r = obj(o.gateway_capture_ref, `${w}.gateway_capture_ref`)
    out.gateway_capture_ref = {
      decision_seq: num(r, 'decision_seq', `${w}.gateway_capture_ref`),
      proposal_digest: str(r, 'proposal_digest', `${w}.gateway_capture_ref`),
      source: str(r, 'source', `${w}.gateway_capture_ref`),
    }
  }
  const ep = optNum(o, 'consumer_epoch', w)
  if (ep !== null) out.consumer_epoch = ep
  return out
}

// serde's externally-tagged SCREAMING_SNAKE enum: unit variants are bare
// strings, `Refused { reason }` is `{ "REFUSED": { "reason": … } }`.
function decodeOutcome(raw: unknown, w: string): ActuationOutcome {
  if (typeof raw === 'string') {
    switch (raw) {
      case 'ACTUATED': return { kind: 'actuated' }
      case 'LIVENESS_RAMP': return { kind: 'liveness_ramp' }
    }
  } else if (typeof raw === 'object' && raw !== null && 'REFUSED' in raw) {
    const r = obj((raw as Obj).REFUSED, `${w}.REFUSED`)
    return { kind: 'refused', reason: str(r, 'reason', `${w}.REFUSED`) }
  }
  throw new ReplayContractError(`${w} is ${JSON.stringify(raw)} — an unknown actuation outcome; refusing rather than guessing`)
}

function decodeActuation(raw: unknown, w: string): ActuationEvent {
  const o = obj(raw, w)
  const out: ActuationEvent = {
    release_sequence: num(o, 'release_sequence', w),
    release_nonce: num(o, 'release_nonce', w),
    outcome: decodeOutcome(o.outcome, `${w}.outcome`),
    t_wall_ms: num(o, 't_wall_ms', w),
  }
  const l = optNum(o, 'issued_linear_mps', w)
  const a = optNum(o, 'issued_angular_rad_s', w)
  if (l !== null) out.issued_linear_mps = l
  if (a !== null) out.issued_angular_rad_s = a
  return out
}

function decodeCompleteness(raw: unknown, w: string): Completeness {
  const o = obj(raw, w)
  switch (o.kind) {
    case 'complete': return { kind: 'complete' }
    case 'partial':
      return { kind: 'partial', missing: arr(o.missing, `${w}.missing`).map((s, i) => member<Stage>(s, STAGES, `${w}.missing[${i}]`)) }
    default:
      throw new ReplayContractError(`${w}.kind is ${JSON.stringify(o.kind)} — refusing rather than guessing`)
  }
}

function decodeRecord(raw: unknown, w: string): JoinedCycleRecord {
  const o = obj(raw, w)
  const rec: JoinedCycleRecord = {
    scan_sequence: num(o, 'scan_sequence', w),
    completeness: decodeCompleteness(o.completeness, `${w}.completeness`),
    anomalies: arr(o.anomalies, `${w}.anomalies`).map((a, i) => {
      const x = obj(a, `${w}.anomalies[${i}]`)
      return { field: str(x, 'field', `${w}.anomalies[${i}]`), detail: str(x, 'detail', `${w}.anomalies[${i}]`) }
    }),
  }
  if (o.perception != null) rec.perception = decodePerception(o.perception, `${w}.perception`)
  if (o.proposal != null) rec.proposal = decodeProposal(o.proposal, `${w}.proposal`)
  if (o.release != null) rec.release = decodeRelease(o.release, `${w}.release`)
  if (o.actuation != null) rec.actuation = decodeActuation(o.actuation, `${w}.actuation`)
  return rec
}

function decodeFinding(raw: unknown, w: string): ConsistencyFinding {
  const o = obj(raw, w)
  const { finding, ...fields } = o
  if (typeof finding !== 'string') throw new ReplayContractError(`${w}.finding is not a string`)
  return { finding, fields }
}

/** Decode one `GET /console/replays/{id}` body, FAIL-CLOSED. */
export function decodeReplayView(raw: unknown): ReplayView {
  const o = obj(raw, 'replay')
  const s = obj(o.summary, 'replay.summary')
  const trig = o.trigger
  return {
    id: str(o, 'id', 'replay'),
    source: member<ReplaySource>(o.source, SOURCES, 'replay.source'),
    trigger: trig === null || trig === undefined ? null : member<CaptureTrigger>(trig, TRIGGERS, 'replay.trigger'),
    events_evicted_before_capture: optNum(o, 'events_evicted_before_capture', 'replay'),
    parse_errors: arr(o.parse_errors, 'replay.parse_errors').map((p, i) => {
      const x = obj(p, `replay.parse_errors[${i}]`)
      return { line: num(x, 'line', `replay.parse_errors[${i}]`), error: str(x, 'error', `replay.parse_errors[${i}]`) }
    }),
    summary: {
      records: num(s, 'records', 'replay.summary'),
      complete: num(s, 'complete', 'replay.summary'),
      partial: num(s, 'partial', 'replay.summary'),
      with_findings: num(s, 'with_findings', 'replay.summary'),
      with_anomalies: num(s, 'with_anomalies', 'replay.summary'),
    },
    consistent: bool(o, 'consistent', 'replay'),
    cycles: arr(o.cycles, 'replay.cycles').map((c, i) => {
      const w = `replay.cycles[${i}]`
      const x = obj(c, w)
      return {
        record: decodeRecord(x.record, `${w}.record`),
        findings: arr(x.findings, `${w}.findings`).map((f, j) => decodeFinding(f, `${w}.findings[${j}]`)),
        triggers: arr(x.triggers, `${w}.triggers`).map((t, j) => member<CaptureTrigger>(t, TRIGGERS, `${w}.triggers[${j}]`)),
      }
    }),
  }
}

/** Decode one `GET /console/replays` body, FAIL-CLOSED. */
export function decodeReplayList(raw: unknown): ReplayList {
  const o = obj(raw, 'list')
  return {
    max_file_bytes: num(o, 'max_file_bytes', 'list'),
    recordings: arr(o.recordings, 'list.recordings').map((r, i) => {
      const w = `list.recordings[${i}]`
      const x = obj(r, w)
      return {
        id: str(x, 'id', w),
        format: member<'stage_events' | 'joined'>(x.format, ['stage_events', 'joined'], `${w}.format`),
        bytes: num(x, 'bytes', w),
        modified_ms: num(x, 'modified_ms', w),
        too_large: bool(x, 'too_large', w),
      }
    }),
  }
}

// ── Presentation ─────────────────────────────────────────────────────────

/** The cycle's wall-clock anchor: the earliest stage any witness recorded. */
export function cycleTime(c: ReplayCycle): number | null {
  const r = c.record
  const ts = [r.perception?.t_wall_ms, r.proposal?.t_wall_ms, r.release?.t_wall_ms, r.actuation?.t_wall_ms]
    .filter((t): t is number => typeof t === 'number')
  return ts.length ? Math.min(...ts) : null
}

/**
 * What actually reached the wheels this cycle, in m/s: the issued command when
 * the consumer actuated (or ramped), 0 when it refused or nothing was released.
 * Never the would-have-been command — a refusal issued nothing.
 */
export function cycleIssuedSpeed(c: ReplayCycle): number {
  const a = c.record.actuation
  if (!a || a.outcome.kind === 'refused') return 0
  return Math.abs(a.issued_linear_mps ?? 0)
}

/** One-word outcome of the cycle, for the timeline and the log. */
export function cycleOutcome(c: ReplayCycle): { label: string; tone: Tone } {
  const r = c.record
  if (c.findings.length > 0) return { label: 'FINDING', tone: 'crit' }
  if (r.actuation?.outcome.kind === 'refused') return { label: 'REFUSED', tone: 'crit' }
  if (r.actuation?.outcome.kind === 'liveness_ramp') return { label: 'RAMP', tone: 'warn' }
  if (r.proposal && !r.proposal.admitted) return { label: 'DENY', tone: 'crit' }
  if (r.actuation?.outcome.kind === 'actuated') {
    return r.proposal?.verdict === 'Clamp' ? { label: 'CLAMP', tone: 'warn' } : { label: 'ACTUATED', tone: 'safe' }
  }
  if (r.proposal?.admitted && !r.release) return { label: 'NO RELEASE', tone: 'warn' }
  if (r.release && !r.actuation) return { label: 'UNWITNESSED', tone: 'warn' }
  return { label: 'PARTIAL', tone: 'muted' }
}

/** Plain-language text for each known finding; unknown tags render verbatim. */
export const FINDING_TEXT: Record<string, string> = {
  released_command_exceeds_stabilized_cap: 'The release authorized a speed above the stabilized perception cap.',
  release_without_admission: 'A release exists for a proposal the checker did not admit.',
  actuation_differs_from_release: 'The consumer issued a different command than the release authorized.',
  refusal_claims_issued_command: 'A refused actuation claims it issued a command.',
  completeness_misstated: 'The artifact misstates which stages are present (edited or truncated).',
  anomaly_set_misstated: 'The artifact under-reports its own chain anomalies (edited or truncated).',
  downstream_without_upstream: 'A downstream stage is present without the stage that authorizes it.',
  capture_ref_digest_mismatch: 'The gateway capture reference points at a different proposal.',
}

export function findingText(f: ConsistencyFinding): string {
  return FINDING_TEXT[f.finding] ?? `Unrecognized finding "${f.finding}" — shown verbatim.`
}

export const TRIGGER_LABEL: Record<CaptureTrigger, string> = {
  DENY_VERDICT: 'checker deny',
  TOKEN_REJECTION: 'token rejected',
  STALE_FRAME: 'stale frame',
  MRC_ENTRY: 'MRC entry',
  DEADLINE_MISS: 'deadline miss',
  LIVENESS_RAMP: 'liveness ramp',
}

export const SOURCE_LABEL: Record<ReplaySource, string> = {
  stage_events: 'raw stage events · joined by the verifier',
  joined_artifact: 'joined artifact · re-verified',
  incident_capture: 'incident capture · re-verified',
}
