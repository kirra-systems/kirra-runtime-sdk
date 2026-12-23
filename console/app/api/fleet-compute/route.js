import { computeStatus } from '../../../lib/compute/status.mjs'

export const runtime = 'nodejs'
export const dynamic = 'force-dynamic'

export async function GET() {
  const headers = { 'Cache-Control': 'no-store' }
  try {
    return Response.json(await computeStatus(process.env.KIRRA_COMPUTE_REPORT_DIR), { headers })
  } catch {
    return Response.json({ error: 'Compute reports unavailable' }, { status: 503, headers })
  }
}
