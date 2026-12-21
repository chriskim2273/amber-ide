// Module-level scrollback-replay handoff for workspace load. The load
// orchestration stages saved scrollback keyed by the freshly minted session
// name; each Pane consumes (and deletes) its entry ONCE in its [session] mount
// effect, writing the bytes into xterm before wiring the live port.
//
// A module singleton (not a Pane prop) so it never enters Pane's memo signature
// — adding a prop would defeat the "xterm outside React reconciliation" invariant
// and reconcile every terminal on each drag mousemove. Entries persist until
// consumed: a new-mode workspace's panes only mount when the user first VISITS
// that workspace (SplitView renders the active tab only), which can be long after
// the load committed. Fresh daemon sessions have empty backlog, so the staged
// history writes first and live output appends after — display-correct ordering.
//
// Staged bytes are owned by an import generation: staging a newer generation
// supersedes (drops) every unconsumed entry of the older one, cancelling a
// generation drops its entries, and a stale generation finishing late can never
// overwrite a newer import's bytes. Consumption is destructive (take deletes),
// so replaced/removed panes release their history instead of leaking it.

import { trimLeadingPartialGraphics } from './terminalImages'

const staged = new Map<string, Uint8Array>()
let stagedGeneration = 0
let nextGeneration = 0

/** Mint the generation token for a new import. */
export function beginReplayGeneration(): number {
  nextGeneration += 1
  return nextGeneration
}

/**
 * Stage one import's scrollback under `generation` (a fresh one when omitted).
 * A newer generation supersedes all unconsumed entries from older generations;
 * a stale generation (older than the currently staged one) is dropped whole.
 * Returns the generation the bytes were staged under.
 */
export function stageReplay(map: Record<string, Uint8Array>, generation?: number): number {
  const gen = generation ?? beginReplayGeneration()
  if (gen < stagedGeneration) return stagedGeneration
  if (gen > stagedGeneration) staged.clear()
  stagedGeneration = gen
  for (const [name, data] of Object.entries(map)) staged.set(name, data)
  return gen
}

/**
 * Consume (once) the staged history for `session`. The existing terminal
 * partial-graphics handling trims a leading half image chunk, so a reduced
 * export's tail — which can begin mid-transfer — never prints base64 garbage
 * at the top of the scrollback.
 */
export function takeReplay(session: string): Uint8Array | undefined {
  const data = staged.get(session)
  if (data === undefined) return undefined
  staged.delete(session)
  return trimLeadingPartialGraphics(data)
}

/** Drop every unconsumed entry staged under `generation` (cancelled/failed import). Stale generations are a no-op. */
export function cancelReplayGeneration(generation: number): void {
  if (generation !== stagedGeneration) return
  staged.clear()
}

/** Unconsumed staged entries still held for hidden panes. */
export function pendingReplayCount(): number {
  return staged.size
}
