// Correlate per-session DumpBacklog requests with their Backlog replies. The
// daemon replies asynchronously over the shared control channel (no request id
// on the wire — the session NAME is the correlation key), so this collects
// replies by name with at most two requests outstanding at any moment: each
// reply is consumed (optionally transformed, e.g. tail-truncated for a reduced
// export) and released before the next request goes out, instead of fanning
// out every pane at once and holding all scrollback in memory until assembly.
//
// Name-only correlation cannot prove a reply belongs to THIS operation (a
// closed pane's name reused by a new session is indistinguishable on the wire),
// so this module does not fake it: captures are single-flight (a second call
// while one is active resolves blocked, issuing no requests), resolvers are
// unregistered by callback identity (a settling operation can never delete a
// newer operation's resolver), and late replies for a settled operation are
// ignored. Callers additionally verify dumped names are still live before
// assembling a save.
//
// The cumulative transformed bytes are capped at ingress (default: the
// portable decoded budget): the first reply over the cap stops the capture,
// prunes every retained reference, unregisters in-flight resolvers, and
// resolves `overBudget` — never a partial result to assemble. Exactly at the
// cap is allowed, so more than eight panes still succeed when their actual
// histories are small.
//
// A missing reply (timeout, daemon Error, abort) is reported in `stragglers`
// and is deliberately distinct from an empty ring: an empty Uint8Array reply
// lands in `dumps` with length 0. Resolvers receive null for "no scrollback
// will arrive" (e.g. the daemon answered Error for a pane that died mid-save).

import {
  WORKSPACE_SCROLLBACK_MAX_BYTES,
  WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES,
} from '../shared/workspaceFile'

export interface DumpResult {
  dumps: Record<string, Uint8Array>
  /** Names with no scrollback received (timeout, error reply, abort, identity loss). Ordered as requested. */
  stragglers: string[]
  cancelled?: boolean
  /** Another capture was already in flight; no requests were issued. */
  blocked?: boolean
  /**
   * Cumulative transformed bytes exceeded the budget: the capture stopped at
   * ingress on the first reply over budget, retained references were pruned
   * (`dumps` is empty), and in-flight requests were unregistered. Callers
   * must not assemble or write a partial save from this result.
   */
  overBudget?: boolean
  /** Effective cumulative budget (decoded bytes) that was exceeded, when `overBudget`. */
  budgetBytes?: number
}

export type DumpResolver = (data: Uint8Array | null) => void

export interface CollectDumpsOptions {
  /** Outstanding requests cap. Hard-clamped to 1..2 — the capture window never exceeds two. */
  concurrency?: number
  /** Per-pane reply wait. Defaults to the positional timeoutMs, else 5 s. */
  perRequestTimeoutMs?: number
  /** Whole-operation wait. Defaults to 60 s. */
  operationTimeoutMs?: number
  signal?: AbortSignal | undefined
  onProgress?: ((done: number, total: number, name: string) => void) | undefined
  /** Consume each reply as it lands; the returned bytes are what gets stored (a copy, so the raw reply can be released). */
  transform?: ((name: string, data: Uint8Array) => Uint8Array) | undefined
  /**
   * Cumulative cap on transformed (stored) bytes, enforced at ingress: the
   * first reply that would push the total over the cap stops the capture.
   * Defaults to the portable decoded budget; exactly at the cap is allowed.
   */
  maxTotalBytes?: number | undefined
}

/** Largest "recent history" tail offered per pane, before the equal-ceiling shrink below. */
export const RECENT_TAIL_MAX_BYTES = 256 * 1024

/** Worst-case decoded bytes of a full-history capture of `paneCount` panes (2 MiB ring each). */
export function fullProjectionBytes(paneCount: number): number {
  return paneCount * WORKSPACE_SCROLLBACK_MAX_BYTES
}

/** True when even worst-case full rings fit the portable decoded budget. */
export function fullWithinBudget(paneCount: number): boolean {
  return fullProjectionBytes(paneCount) <= WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES
}

/**
 * Equal per-pane ceiling for a recent-history export: 256 KiB per pane, shrunk
 * so the whole export fits the portable decoded budget (45 panes → 256 KiB,
 * 11.25 MiB decoded; 100 panes → a smaller equal ceiling shown before proceeding).
 */
export function recentCeilingBytes(paneCount: number): number {
  if (!Number.isFinite(paneCount) || paneCount <= 0) return RECENT_TAIL_MAX_BYTES
  const equalShare = Math.floor(WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES / paneCount)
  return Math.min(RECENT_TAIL_MAX_BYTES, equalShare)
}

/** Copy of the last `ceiling` bytes (a copy, not a subarray, so the full reply buffer can be released). */
export function tailBytes(data: Uint8Array, ceiling: number): Uint8Array {
  if (data.length <= ceiling) return data
  return data.slice(data.length - ceiling)
}

// A pane that dies mid-save makes its in-flight `DumpBacklog` reply come back as
// a daemon `Error` ("no such session: <name>") instead of a `Backlog`. While a
// save is collecting dumps, we resolve that name as missing (null — never as
// an empty ring) and swallow the Error so it doesn't ALSO surface as a red
// daemon-error banner. Match by the daemon's exact suffix form so one pending
// name can't match another's message.
export function matchDumpError(msg: string, pending: Iterable<string>): string | null {
  for (const name of pending) if (msg.endsWith(name)) return name
  return null
}

// Single-flight: one capture operation at a time, module-wide. A second call
// resolves immediately as blocked without issuing requests, so two operations
// can never register resolvers for the same name in the shared map.
let activeCapture = false

export function collectDumps(
  names: string[],
  request: (name: string) => void,
  register: (name: string, cb: DumpResolver) => void,
  unregister: (name: string, cb: DumpResolver) => void,
  timeoutMs = 5000,
  options: CollectDumpsOptions = {},
): Promise<DumpResult> {
  // Dedupe (order-preserving): a name listed twice is one dump, requested once.
  const queue = [...new Set(names)]
  if (queue.length === 0) return Promise.resolve({ dumps: {}, stragglers: [] })
  if (activeCapture) {
    return Promise.resolve({ dumps: {}, stragglers: [...queue], blocked: true })
  }
  activeCapture = true

  const concurrency = Math.max(1, Math.min(2, Math.floor(options.concurrency ?? 2) || 2))
  const perRequestMs = options.perRequestTimeoutMs ?? timeoutMs
  const operationMs = options.operationTimeoutMs ?? 60_000
  const maxTotalBytes = options.maxTotalBytes === undefined
    ? WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES
    : Math.max(0, options.maxTotalBytes)
  const total = queue.length

  return new Promise((resolve) => {
    const dumps: Record<string, Uint8Array> = {}
    const missing = new Set<string>()
    const inFlight = new Map<string, { cb: DumpResolver; timer: ReturnType<typeof setTimeout> }>()
    let nextIndex = 0
    let done = 0
    let settled = false
    let retainedBytes = 0
    let overBudget = false
    let opTimer: ReturnType<typeof setTimeout> | null = null

    const finish = (cancelled = false): void => {
      if (settled) return
      settled = true
      if (opTimer !== null) { clearTimeout(opTimer); opTimer = null }
      options.signal?.removeEventListener('abort', onAbort)
      for (const [name, entry] of inFlight) {
        clearTimeout(entry.timer)
        unregister(name, entry.cb)
        missing.add(name)
      }
      inFlight.clear()
      for (let i = nextIndex; i < total; i++) missing.add(queue[i]!)
      activeCapture = false
      resolve({
        dumps,
        stragglers: queue.filter((name) => missing.has(name)),
        ...(cancelled ? { cancelled: true } : {}),
        ...(overBudget ? { overBudget: true, budgetBytes: maxTotalBytes } : {}),
      })
    }
    const onAbort = (): void => finish(true)

    const settleOne = (name: string, data: Uint8Array | null): void => {
      const entry = inFlight.get(name)
      if (!entry) return // late/duplicate reply for an already-settled pane: ignore
      inFlight.delete(name)
      clearTimeout(entry.timer)
      // Always unregister (identity-guarded by the caller): the live-reply path
      // already removed it, the timeout/error path has not — either way no
      // resolver for a settled pane may linger in the shared map.
      unregister(name, entry.cb)
      done += 1
      if (data !== null) {
        let bytes: Uint8Array | null = null
        try { bytes = options.transform ? options.transform(name, data) : data }
        catch { missing.add(name) }
        if (bytes !== null) {
          // Ingress budget on the transformed bytes actually retained: the
          // first reply that pushes the cumulative total over the cap stops
          // the capture here — no further requests, retained references
          // pruned, in-flight resolvers unregistered by finish().
          if (retainedBytes + bytes.length > maxTotalBytes) {
            overBudget = true
            missing.add(name)
            for (const key of Object.keys(dumps)) delete dumps[key]
            retainedBytes = 0
            options.onProgress?.(done, total, name)
            finish()
            return
          }
          dumps[name] = bytes
          retainedBytes += bytes.length
        }
      } else {
        missing.add(name)
      }
      options.onProgress?.(done, total, name)
      if (done >= total) { finish(); return }
      pump()
    }

    const pump = (): void => {
      while (!settled && inFlight.size < concurrency && nextIndex < total) {
        const name = queue[nextIndex++]!
        const cb: DumpResolver = (data) => settleOne(name, data)
        const entry = { cb, timer: setTimeout(() => settleOne(name, null), perRequestMs) }
        inFlight.set(name, entry)
        register(name, cb)
        try { request(name) }
        catch { settleOne(name, null) }
      }
    }

    if (options.signal) {
      if (options.signal.aborted) { finish(true); return }
      options.signal.addEventListener('abort', onAbort, { once: true })
    }
    opTimer = setTimeout(() => finish(), operationMs)
    pump()
    if (done >= total) finish()
  })
}
