# Kirra Console — Production Deployment & Operations

The hardening record and runbook for running the console as a customer-facing
operations surface. Companion to `REVIEW.md` (design/UX pass). Everything here
is implemented and verified unless explicitly listed under **Known gaps**.

## What this application is — and is not

The console is a **read-only observation surface** over the Kirra verifier.
By construction it cannot actuate, register, or clear anything: the server-side
proxy forwards **GET only**, against a regex **allow-list** of verifier read
paths. Write paths (operator clearance grants, node registration) live in the
verifier's own operator console (`static/console.html`) and the Vite dashboard,
deliberately. Keep that split until per-operator sessions exist (see gaps).

## Runtime configuration (all server-side; nothing reaches the bundle)

| Variable | Effect |
|---|---|
| `KIRRA_API_URL` | Verifier base URL. **Unset → demo mode** (bundled simulated fleet, clearly labeled at nav, page, and shell level). |
| `KIRRA_ADMIN_TOKEN` | Bearer for admin-gated reads. Injected by the proxy per-request; never sent to the browser. |
| `KIRRA_CLIENT_ID` | `x-kirra-client-id` for identity-gated reads. |

Set in `console/.env.local` (dev) or the process environment (prod).

## R2 sensor health on Live Fleet

The panel polls the server proxy every two seconds. For the R2 split-ingress
deployment, keep the main verifier URL and give the console its own auditor
credential for the sensor read. For a systemd-managed console, add the following
to the console service's `[Service]` section, then daemon-reload and restart the
console. The credential is delivered read-only to the service user.

```ini
Environment=KIRRA_API_URL=http://127.0.0.1:8090
Environment=KIRRA_SENSOR_READ_ORIGIN=https://127.0.0.1:8445
LoadCredential=r2-console-auditor:/etc/kirra/credentials/r2-console-auditor
Environment=KIRRA_SENSOR_AUDITOR_FILE=%d/r2-console-auditor
Environment=NODE_EXTRA_CA_CERTS=/etc/kirra/r2-report-ca.pem
```

For other launchers, set the same environment variables before launching Node
and point `KIRRA_SENSOR_AUDITOR_FILE` at a private file readable by the console.
Only the exact sensor-health GET uses this HTTPS origin and bearer. Configure
both sensor settings together. An incomplete configuration or a failed read
shows Disconnected. Omitting both settings keeps the existing single-verifier
deployment. Protect the console with operator login and keep the sensor
reporter's write credential separate.

Verify via the console's own listener (port 3184 on the R2 bench):

```sh
curl -fsS http://127.0.0.1:3184/api/kirra/console/sensor-health
```

This snapshot covers the dedicated R2 SQLite verifier. A receipt five seconds
old is labeled **Stale**. Receipt age uses verifier time plus elapsed time at
the browser. Freshness, the last confidence score, and the reported hardware
fault are separate fields. An unavailable read shows **Disconnected** and
clears displayed measurements. The static public build labels both rows as
demo with no live readings.

## Serving

```bash
npm ci && npm run build && npm start        # or:
node .next/standalone/server.js             # output: 'standalone' bundle
```

`output: 'standalone'` produces a self-contained server for container images.
Containerize per the repository's supply-chain policy (digest-pinned base
images, cosign signing — see `.github/workflows/docker.yml` for the pattern).

## Hardening implemented (verify with `npm run smoke` + `curl -I`)

- **Proxy** (`app/api/kirra/[...path]/route.ts`):
  - 10 s upstream timeout on every read (504 to the client); the SSE stream
    path is exempt (long-lived) but aborts on client disconnect
  - per-IP sliding-window rate limit (240 req/min, bounded memory) → 429
  - query-string length cap (414); GET-only; path allow-list (403)
  - structured JSON request logs on stdout (`src: kirra-proxy`, request id,
    path, status, duration, upstream status/error) — ship with any log agent
  - `x-request-id` echoed on every response for support correlation;
    upstream error detail is logged server-side, never returned to clients
- **Headers** (`next.config.mjs`, applied to every response including the API):
  `X-Frame-Options: DENY`, `nosniff`, `Referrer-Policy`, `Permissions-Policy`,
  CSP (`frame-ancestors 'none'; object-src 'none'; base-uri 'self'`),
  `poweredByHeader: false`
- **Failure containment**: route-segment error boundary (`app/error.tsx`) and
  root boundary (`app/global-error.tsx`) — a screen crash never blanks the
  console, and the recovery copy states that the UI is not the fleet
- **Live event transport (SSE)**: the fleet hook attaches to the verifier's
  real posture stream (`GET /system/posture/stream`) once a live snapshot
  succeeds; each pushed event schedules a coalesced snapshot refetch so the
  table stays authoritative, and polling relaxes to a 30 s heartbeat while the
  stream is open. Any stream error falls back to full-rate polling and retries
  with backoff — never worse than the pre-SSE behavior. The proxy streams SSE
  unbuffered (push-pump + `no-transform`/`x-accel-buffering: no`) so
  `EventSource` fires `onopen` immediately. The Overview and Live screens show
  the live transport (`SSE stream` vs `polling`). Verified end-to-end against a
  running verifier: a node registration pushed an event over the stream and the
  new node appeared in the table.
- **Data-layer resilience** (pre-existing, kept): every hook aborts in-flight
  requests on unmount, distinguishes demo/abort/failure, settles to labeled
  demo data, and keeps re-polling — network interruptions self-heal
- **Determinism**: demo data uses a seeded PRNG and fixed epoch; all times
  render in pinned UTC (`lib/format.ts`) — no hydration drift, no ambiguous
  local timestamps for distributed operators
- **Supply chain**: `package-lock.json` committed; `npm ci` in CI; fonts
  self-hosted (no build-time network); CI actions SHA-pinned (repo M-6 gate)

## CI gate (`.github/workflows/ci.yml` → `console` job)

`npm ci` → typecheck → lint → production build → headless smoke
(`scripts/smoke.mjs`): all 18 routes must return 200 and render with **zero
page errors** (catches hydration regressions), the shell must compose, and the
quick-nav keyboard flow must navigate. Locally:
`npm run smoke` (set `KIRRA_SMOKE_CHROMIUM` to reuse a preinstalled browser).

## Security posture — read before exposing this to a network

1. **The console has no user authentication of its own.** Anyone who can reach
   it gets read access to whatever the configured token can read. Deploy behind
   an authenticating reverse proxy / SSO (oauth2-proxy, IAP, mTLS mesh). This
   is a deliberate scope line, not an oversight: adding a half-measure login to
   a read-only surface would imply session security that doesn't exist yet.
2. The rate limiter is per-instance and in-memory. Multi-replica deployments
   should rate-limit at the edge as well.
3. The CSP does not lock `script-src` (Next inline bootstrap requires nonce
   plumbing). All scripts are same-origin and no third-party requests are made
   at runtime; full nonce-based CSP is a tracked gap.
4. The token grants **read** scopes only in spirit — but it is the *admin*
   token today. When the verifier's per-principal tokens (WS-1 `auditor` role)
   are provisioned, use one: the proxy needs no change.

## Known gaps before enterprise deployment (ranked)

1. **Per-operator sessions + RBAC** — requires the verifier's operator
   registry (#314); until then, SSO-in-front is the supported model.
2. **Auditor-role token instead of admin token** — supported by the verifier
   today; a deployment choice, documented above.
3. **Nonce-based CSP**, error-reporter integration (the boundaries and
   structured logs are the hook points), OpenTelemetry spans on the proxy.
4. **Test depth** — the smoke gate covers rendering and navigation; component
   and contract tests (wire types vs verifier serde) are the next layer.
5. **Preview screens in customer deployments** — the 12 simulated screens are
   labeled at three levels; a build-time flag to hide them entirely is a
   product decision awaiting real customer telemetry to replace them.
