import { isEditorName } from '../shared/editorName'
import { isAgentKind } from './store'

/**
 * Drop frozen names the daemon no longer lists. An empty session list is not
 * authority: it is also what a client sees before the first snapshot, and
 * wiping the map then forgets every user freeze.
 */
export function pruneFrozenMap<T>(
  frozen: Record<string, T> | undefined,
  liveNames: readonly string[],
  sessionCount: number,
): Record<string, T> | undefined {
  if (!frozen) return frozen
  if (sessionCount === 0 && Object.keys(frozen).length > 0) return frozen
  const live = new Set(liveNames)
  let changed = false
  const next: Record<string, T> = {}
  for (const [name, value] of Object.entries(frozen)) {
    if (live.has(name)) next[name] = value
    else changed = true
  }
  return changed ? next : frozen
}

export interface FreezeSession {
  name: string
  kind: string
  alive: boolean
  run_state?: string | null | undefined
}

export interface FreezeRepair {
  /** Sidecar says frozen, daemon still has a running agent. */
  suspend: string[]
  /** Daemon restored a manual suspend the sidecar does not list. */
  addFrozen: string[]
  /** Unfreeze finished; the run_state left `suspended`. */
  clearResumePending: string[]
}

/**
 * Bring the sidecar `frozen` map and the daemon's manual suspend back together
 * after a restart. Pressure parks (`resource-suspended` / `memory-suspended`)
 * are not user freezes. `resumePending` blocks the snap-back where an unfreeze
 * is still waiting for the daemon to leave `suspended`.
 */
export function planFreezeRepair(input: {
  frozen: Readonly<Record<string, unknown>>
  sessions: readonly FreezeSession[]
  suspended: ReadonlySet<string>
  resumePending: ReadonlySet<string>
}): FreezeRepair {
  const suspend: string[] = []
  const addFrozen: string[] = []
  const clearResumePending: string[] = []
  for (const session of input.sessions) {
    const state = session.run_state ?? ''
    if (input.resumePending.has(session.name) && state !== 'suspended') {
      clearResumePending.push(session.name)
    }
    if (!session.alive || !isAgentKind(session.kind)) continue
    const running = state === '' || state === 'claude'
    if (Object.prototype.hasOwnProperty.call(input.frozen, session.name)
      && running
      && !input.suspended.has(session.name)
      && !input.resumePending.has(session.name)) {
      suspend.push(session.name)
    }
    if (state === 'suspended'
      && !Object.prototype.hasOwnProperty.call(input.frozen, session.name)
      && !input.resumePending.has(session.name)) {
      addFrozen.push(session.name)
    }
  }
  return { suspend, addFrozen, clearResumePending }
}

/** Daemon sessions in a tab. Editors and browser rails have no suspend. */
export function tabSessionNames(panes: readonly { name: string; kind?: string | undefined }[]): string[] {
  return panes
    .filter((pane) => pane.kind !== 'editor' && pane.kind !== 'browser' && !isEditorName(pane.name) && !pane.name.startsWith('browser-'))
    .map((pane) => pane.name)
}
