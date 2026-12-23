import { controllerStatus } from '../../../lib/controllers/status.mjs'

export const runtime = 'nodejs'
export const dynamic = 'force-dynamic'

export async function GET() {
  const headers = { 'Cache-Control': 'no-store' }
  try {
    return Response.json(await controllerStatus(process.env.KIRRA_CONTROLLER_REPORT_DIR), { headers })
  } catch {
    return Response.json({ error: 'Controller reports unavailable' }, { status: 503, headers })
  }
}
