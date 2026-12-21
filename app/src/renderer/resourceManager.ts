import { parseName } from '../shared/names'
import { isAgentKind } from './store'

export interface ResourceSession {
  name: string
  cwd: string
  kind: string
  alive: boolean
  slot?: number | undefined
  title?: string | undefined
  run_state?: string | null | undefined
  protected?: boolean | undefined
}

export interface ResourceRow {
  name: string
  slot: number
  title: string
  kind: string
  cwd: string
  alive: boolean
  rssKb: number | null
  runState: string | null
  frozen: boolean
  protected: boolean
  ws: number | null
  tab: number | null
  stateLabel: string
}

export function resourceStateLabel(row: {
  alive: boolean
  frozen: boolean
  kind: string
  runState: string | null
}): string {
  if (!row.alive) return 'Exited'
  if (row.runState === 'resource-suspended') return 'Parked for resources'
  if (row.runState === 'memory-suspended') return 'Parked for memory'
  if (row.runState === 'shell-fallback') return 'Shell fallback'
  if (row.runState === 'claude-retrying') return 'Retrying'
  if (row.runState === 'suspended' || row.frozen) return 'Frozen by you'
  if (row.runState === 'suspend-failed') return 'Suspend failed'
  if (!isAgentKind(row.kind)) return 'Running'
  return 'Running'
}

/**
 * Task-manager rows. Memory-desc, then slot, so the heaviest live session is
 * first. Unknown memory sorts after every measured session.
 */
export function resourceRows(
  sessions: readonly ResourceSession[],
  mem: Readonly<Record<string, { rssKb: number } | undefined>>,
  frozen: ReadonlySet<string>,
  titles: Readonly<Record<string, string | undefined>>,
): ResourceRow[] {
  return sessions.map((session): ResourceRow => {
    const parsed = parseName(session.name)
    const rssKb = mem[session.name]?.rssKb ?? null
    const runState = session.run_state ?? null
    const rowFrozen = frozen.has(session.name)
    return {
      name: session.name,
      slot: session.slot ?? 0,
      title: session.title || titles[session.name] || session.cwd,
      kind: session.kind,
      cwd: session.cwd,
      alive: session.alive,
      rssKb,
      runState,
      frozen: rowFrozen,
      protected: session.protected ?? false,
      ws: parsed ? parsed.ws : null,
      tab: parsed ? parsed.tab : null,
      stateLabel: resourceStateLabel({ alive: session.alive, frozen: rowFrozen, kind: session.kind, runState }),
    }
  }).sort((a, b) => {
    const am = a.rssKb ?? -1
    const bm = b.rssKb ?? -1
    if (am !== bm) return bm - am
    const as = a.slot || Number.MAX_SAFE_INTEGER
    const bs = b.slot || Number.MAX_SAFE_INTEGER
    if (as !== bs) return as - bs
    return a.name.localeCompare(b.name)
  })
}

/** Other daemon sessions that share this row's workspace and tab. */
export function tabPeerNames(rows: readonly ResourceRow[], name: string): string[] {
  const row = rows.find((item) => item.name === name)
  if (!row || row.ws === null || row.tab === null) return [name]
  return rows.filter((item) => item.alive && item.ws === row.ws && item.tab === row.tab).map((item) => item.name)
}
