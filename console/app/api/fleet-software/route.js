import { softwareStatus } from '../../../lib/software/status.mjs'

export const runtime = 'nodejs'
export const dynamic = 'force-dynamic'

export async function GET() {
  const headers = { 'Cache-Control': 'no-store' }
  try {
    return Response.json(await softwareStatus(process.env.KIRRA_SOFTWARE_REPORT_DIR), { headers })
  } catch {
    return Response.json({ error: 'Software reports unavailable' }, { status: 503, headers })
  }
}
