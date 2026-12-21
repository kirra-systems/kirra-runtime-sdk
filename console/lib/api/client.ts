import type { SensorHealthSnapshot } from './sensor-health'
import { PROXY_BASE } from './config'
import type { AuditPage, AuditVerify, ConsoleAnalytics, ConsoleRuntime, ConsoleSites, ConsoleVersions, FabricState, FabricTelemetry, FederationReports, FleetNodePosture, HealthResponse, NodeHistory } from './types'

// Sentinel thrown when the proxy reports demo mode (no backend configured).
// Distinguishes "intentionally offline" from "backend down" for labeling.
export class DemoMode extends Error {
  constructor() { super('demo'); this.name = 'DemoMode' }
}

// Static-demo builds (the hosted GitHub Pages demo, `output: export`) have no
// server proxy at all, so every read short-circuits straight to the DemoMode
// sentinel — the hooks then render bundled demo data and label it truthfully.
// Set at build time only; a normal server build leaves this unset and reads
// live through the proxy exactly as before.
const STATIC_DEMO = process.env.NEXT_PUBLIC_KIRRA_STATIC_DEMO === '1'

async function getJSON<T>(path: string, signal?: AbortSignal): Promise<T> {
  if (STATIC_DEMO) throw new DemoMode()
  const res = await fetch(`${PROXY_BASE}${path}`, {
    method: 'GET',
    headers: { accept: 'application/json' },
    cache: 'no-store',
    signal,
  })
  if (res.headers.get('x-kirra-mode') === 'demo') throw new DemoMode()
  if (!res.ok) throw new Error(`GET ${path} → ${res.status}`)
  return (await res.json()) as T
}

export const kirra = {
  health: (signal?: AbortSignal) => getJSON<HealthResponse>('/health', signal),
  fleetPosture: (signal?: AbortSignal) => getJSON<{ fleet: FleetNodePosture[] }>('/fleet/posture', signal),
  nodePosture: (id: string, signal?: AbortSignal) =>
    getJSON<FleetNodePosture>(`/fleet/posture/${encodeURIComponent(id)}`, signal),
  auditVerify: (signal?: AbortSignal) => getJSON<AuditVerify>('/system/audit/verify', signal),
  auditPage: (limit = 12, signal?: AbortSignal) => getJSON<AuditPage>(`/console/audit?limit=${limit}`, signal),
  fabricTelemetry: (signal?: AbortSignal) => getJSON<FabricTelemetry>('/fabric/telemetry', signal),
  nodeHistory: (id: string, signal?: AbortSignal) =>
    getJSON<NodeHistory>(`/fleet/history/${encodeURIComponent(id)}`, signal),
  federationReports: (assetId: string, signal?: AbortSignal) =>
    getJSON<FederationReports>(`/federation/reports/${encodeURIComponent(assetId)}`, signal),
  fabricState: (signal?: AbortSignal) => getJSON<FabricState>('/fabric/state', signal),
  sensorHealth: (signal?: AbortSignal) => getJSON<SensorHealthSnapshot>('/console/sensor-health', signal),
  runtime: (signal?: AbortSignal) => getJSON<ConsoleRuntime>('/console/runtime', signal),
  analytics: (windowMs: number, signal?: AbortSignal) =>
    getJSON<ConsoleAnalytics>(`/console/analytics?window_ms=${windowMs}`, signal),
  sites: (signal?: AbortSignal) => getJSON<ConsoleSites>('/console/sites', signal),
  versions: (signal?: AbortSignal) => getJSON<ConsoleVersions>('/console/versions', signal),
  // Recorded cycle replay — raw JSON; decoded fail-closed by lib/replay/replay.ts.
  replays: (signal?: AbortSignal) => getJSON<unknown>('/console/replays', signal),
  replay: (id: string, signal?: AbortSignal) =>
    getJSON<unknown>(`/console/replays/${encodeURIComponent(id)}`, signal),
}
