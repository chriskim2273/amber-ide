import type { Frame } from '../shared/proto'

/**
 * Poll the session list instead of `WatchSessions`.
 *
 * `WatchSessions` also delivers one `MemoryStat` per session, in one tight
 * loop, into the daemon watcher queue. A queue of 32 evicts the client once
 * the live session count passes it. The utility process then reconnects and
 * `reattachAll()` makes the renderer reset every pane.
 * `ListSessionsDetailed` is answered on the connection thread.
 */
export const DESKTOP_SESSION_POLL_MS = 2_000

/** Whether to list the sessions now rather than at the next poll. */
export function changesSessions(frame: Frame): boolean {
  if (frame.type !== 'control' || frame.msg.kind !== 'MemoryGuard') return false
  const { kind } = frame.msg.event
  return kind === 'paused' || kind === 'resumed' || kind === 'agent-parked'
}

type Sender = { send(frame: Frame): void }

export function startDesktopSessionSync(conn: Sender, pollMs = DESKTOP_SESSION_POLL_MS): () => void {
  conn.send({ type: 'control', msg: { kind: 'WatchMemoryPressure', version: 2 } })
  conn.send({ type: 'control', msg: { kind: 'WatchMemoryGuard', version: 1 } })
  const list = (): void => {
    conn.send({ type: 'control', msg: { kind: 'ListSessionsDetailed' } })
  }
  list()
  const timer = setInterval(list, pollMs)
  return () => clearInterval(timer)
}
