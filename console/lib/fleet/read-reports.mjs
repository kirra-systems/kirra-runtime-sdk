import { constants } from 'node:fs'
import { open, readdir } from 'node:fs/promises'
import path from 'node:path'

export async function readReports(root, summarize, now) {
  if (!root) return { configured: false, robots: [] }
  if (!path.isAbsolute(root)) throw new Error('Expected absolute fleet report directory')
  const robots = []
  for (const entry of await readdir(root, { withFileTypes: true })) {
    if (!entry.isFile() || !/^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}\.json$/.test(entry.name)) continue
    const id = entry.name.slice(0, -5)
    let file
    try {
      file = await open(path.join(root, entry.name), constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK)
      const stat = await file.stat()
      if (!stat.isFile() || stat.size > 8192) continue
      const buf = Buffer.alloc(8193)
      const { bytesRead } = await file.read(buf)
      if (bytesRead !== stat.size) continue
      const row = summarize(JSON.parse(buf.toString('utf8', 0, bytesRead)), id, now)
      if (row) robots.push(row)
    } catch { /* An incomplete or unreadable report supplies no evidence. */ }
    finally { await file?.close() }
  }
  return { configured: true, robots: robots.sort((a,b) => a.robot_id.localeCompare(b.robot_id)) }
}
