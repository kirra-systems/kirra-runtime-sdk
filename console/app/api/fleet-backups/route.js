import { backupStatus } from '../../../lib/backups/status.mjs'

export const runtime = 'nodejs'
export const dynamic = 'force-dynamic'

export async function GET() {
  const headers = { 'Cache-Control': 'no-store' }
  try {
    return Response.json(await backupStatus(process.env.KIRRA_BACKUP_REPORT_DIR), { headers })
  } catch {
    return Response.json({ error: 'Backup reports unavailable' }, { status: 503, headers })
  }
}
