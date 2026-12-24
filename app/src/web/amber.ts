// Web-build shim: builds `window.amber` (the exact contract `main.tsx`
// declares — see its `declare global` block) backed by `amber web`
// (crates/amber/src/web.rs) instead of the Electron preload bridge.
//
// Spec: docs/superpowers/specs/2026-08-01-amber-ide-as-a-webapp-design.md.
// This file is PURE — no `WebSocket`/`MessageChannel`/`window`/`navigator`
// reference of its own, only the `SocketLike`/`PortLike` interfaces below
// (mirroring `app/src/client/router.ts`'s injectable shape) — so it is
// testable under vitest's `node` environment with fakes, the way
// `router.test.ts` tests `Router` with `FakeConn`/`FakePort`. The real
// WebSocket/MessageChannel/`window.postMessage` wiring lives in `install.ts`,
// which this module never imports and no test imports.
//
// --- Two WebSockets, not one (spec §4a: "One WebSocket per pane") ----------
// `amber web`'s `Client.open` (web.rs) is a single `Option<String>` per
// connection, and a raw BINARY frame carries NO session id — it is implicitly
// "whatever THIS connection currently has open". So one pane = one dedicated
// `/ws` connection (`PaneLink`), and everything that ISN'T pane data (session
// lifecycle, the daemon event stream, one-shot backlog dumps) rides a single
// separate `/ws` connection that never opens anything (`ControlLink`). This
// also means only `ControlLink` ever calls `dispatch()` for `sessions`/
// `error`/`activity`/`memory` — those are broadcast to EVERY connection
// server-side, so if every `PaneLink` also dispatched them the app would see
// N duplicate copies of the same event (and worse: `main.tsx` CONSUMES an
// `Error` while a dump is pending — a second copy would both resolve the dump
// AND draw a spurious red banner). `PaneLink` only ever forwards `exit` (only
// ever delivered to the connection with that session `open`) and its own
// `backlog` replay tag.
//
// --- Resize (2026-08-01 decision reversing the earlier "never resize" rule) -
// The browser MAY now resize its own pty: `Pane.tsx`'s FitAddon path runs
// unmodified (same as Electron), and its `{resize:{cols,rows}}` port message
// is forwarded here as a `{t:'resize',...}` JSON send on the pane's own
// socket, debounced (`RESIZE_DEBOUNCE_MS`) so a divider drag doesn't fire one
// over the wire per animation frame — see `PaneLink`'s port handler.
// `crates/amber/src/web.rs`'s `map_browser_msg` is the actual trust boundary
// (session must be live, cols/rows within sane bounds); this file just
// forwards, it does not validate.

import { decodeTasksReport, type TasksReport } from '../shared/tasks'
import type { LoadLayoutResult, SaveLayoutResult, LayoutVersion } from '../shared/layoutFile'
import { decodeMemoryGuardEvent, decodeProviderUsage, type MemoryGuardEvent } from '../shared/proto'
import type { WebStatus } from '../shared/webStatus'
import type { RouterSlot, RouterStatus } from '../shared/routerStatus'
import { parseRouterStatus } from '../shared/routerStatus'

export interface SocketLike {
  send(data: string | Uint8Array): void
  close(): void
  readonly readyState: number
  onopen: (() => void) | null
  onclose: (() => void) | null
  onerror: (() => void) | null
  onmessage: ((e: { data: unknown }) => void) | null
}
// Mirrors `WebSocket.OPEN` (a real `WebSocket`'s `readyState` numbering) so
// `install.ts`'s real sockets and this module's checks agree without either
// side importing the DOM lib's `WebSocket` type.
export const SOCKET_OPEN = 1

export interface PortLike {
  postMessage(m: unknown): void
  close(): void
  start(): void
  onmessage: ((e: { data: unknown }) => void) | null
}

// Capped exponential reconnect (W3): 250 ms doubling to a 10 s ceiling,
// equal jitter applied per schedule. The attempt counter resets once the
// upstream proves healthy again (PaneLink: a backlog marker is consumed;
// ControlLink: a fresh sessions snapshot lands) — a long-lived connection
// that drops therefore retries at the floor, while a flapping upstream
// backs off instead of hot-looping sockets.
export const RECONNECT_BASE_MS = 250
export const RECONNECT_MAX_MS = 10_000

/** Jittered delay before reconnect attempt `attempt` (0-based): half the
 * capped exponential base plus a uniform share of the other half, so the
 * delay always lies in `[base/2, base]`. `rand` is injectable for tests. */
export function reconnectDelayMs(attempt: number, rand: () => number = Math.random): number {
  const safeAttempt = Number.isSafeInteger(attempt) && attempt > 0 ? attempt : 0
  const base = Math.min(RECONNECT_MAX_MS, RECONNECT_BASE_MS * 2 ** safeAttempt)
  const fraction = rand()
  const clamped = fraction >= 0 && fraction <= 1 ? fraction : 0
  return Math.round(base / 2 + clamped * (base / 2))
}

// Matches main.tsx's layout-write debounce (see `PaneLink`'s doc comment) —
// same "only the settled size matters" policy, reused rather than a second number.
const RESIZE_DEBOUNCE_MS = 300

// ---- wire message shapes (pure parsing) ------------------------------------

export type ServerMsg =
  | { t: 'sessions'; sessions: unknown; upstreamFresh?: boolean }
  | { t: 'upstream'; fresh: false }
  | { t: 'exit'; name: string; code: number }
  | { t: 'error'; msg: string }
  // `epoch`/`endOffset`/`full` are the negotiated cursor fields
  // (`crates/amber/src/web/viewer.rs`): present only together, only when
  // this `open` carried a `cursor`. Legacy servers/markers omit all three.
  | { t: 'backlog'; name: string; epoch?: string; endOffset?: number; full?: boolean }
  | { t: 'backlogReply'; name: string }
  | { t: 'activity'; name: string }
  | { t: 'memory'; name: string; rss_kb: number; growing: boolean }
  | { t: 'memoryPressure'; level: 'normal' | 'warning' | 'critical'; current_kb: number; budget_kb: number; blocked: boolean }
  | { t: 'resourcePressure'; level: 'normal' | 'critical'; causes: Array<'cpu' | 'io' | 'memory'>; blocked: boolean }
  | { t: 'memoryGuard'; event: MemoryGuardEvent }
  // The report is null when the daemon has no task manager.
  | { t: 'tasks'; id: number; report: TasksReport | null }
  | { t: 'task-action-done'; id: number; reached: number; error: string | null }
  | { t: 'titleSet'; name: string; title: string | null }
  | { t: 'created'; name: string }
  | { t: 'closedSessions'; sessions: ClosedWebSession[] }
  | { t: 'piEvent'; name: string; seq: number; event: Record<string, unknown> }
  | { t: 'piStatus'; name: string; available: boolean }
  | { t: 'browserEvent'; event: unknown }
  | { t: 'browserAssociation'; ws: number; tab: number; browser?: unknown }
  | { t: 'browserFrame'; id: string; screenshotId?: string; generation?: number; pageIncarnation?: string }

export interface ClosedWebSession {
  id: string
  closedAt: number
  name: string
  cwd: string
  kind: string
  title?: string
  resumable: boolean
}

function parseClosedWebSessions(value: unknown): ClosedWebSession[] | null {
  if (!Array.isArray(value)) return null
  const out: ClosedWebSession[] = []
  for (const entry of value) {
    if (!entry || typeof entry !== 'object') continue
    const body = entry as Record<string, unknown>
    const id = body['id']
    const name = body['name']
    const cwd = body['cwd']
    const kind = body['kind']
    const closedAt = body['closedAt']
    if (typeof id !== 'string' || typeof name !== 'string' || typeof cwd !== 'string' || typeof kind !== 'string') continue
    if (typeof closedAt !== 'number' || !Number.isFinite(closedAt)) continue
    const title = body['title']
    if (title !== undefined && title !== null && typeof title !== 'string') continue
    const resumable = body['resumable']
    if (resumable !== undefined && typeof resumable !== 'boolean') continue
    out.push({
      id, closedAt, name, cwd, kind,
      ...(typeof title === 'string' ? { title } : {}),
      resumable: resumable === true,
    })
  }
  return out
}

/** Parse one JSON text frame from `amber web`. `null` for anything this
 * shim has no use for (malformed JSON, an unknown `t`). */
export function parseServerMsg(text: string): ServerMsg | null {
  let raw: Record<string, unknown>
  try {
    raw = JSON.parse(text) as Record<string, unknown>
  } catch {
    return null
  }
  switch (raw['t']) {
    case 'sessions':
      if (!Array.isArray(raw['sessions'])) return null
      return {
        t: 'sessions', sessions: raw['sessions'],
        ...('upstreamFresh' in raw ? { upstreamFresh: raw['upstreamFresh'] === true } : {}),
      }
    case 'upstream':
      // Losing the link invalidates its cache immediately. Only a full
      // sessions message can restore readiness, never a status event.
      return raw['fresh'] === false ? { t: 'upstream', fresh: false } : null
    case 'exit':
      return { t: 'exit', name: raw['name'] as string, code: raw['code'] as number }
    case 'error':
      return { t: 'error', msg: raw['msg'] as string }
    case 'backlog':
      // Additive cursor fields ride only when correctly typed; semantic
      // validation (decimal-string epoch, safe-integer offset) is
      // PaneLink's job, which treats any partial/invalid set as a legacy
      // full replay that can commit nothing.
      return {
        t: 'backlog', name: raw['name'] as string,
        ...(typeof raw['epoch'] === 'string' ? { epoch: raw['epoch'] } : {}),
        ...(typeof raw['endOffset'] === 'number' ? { endOffset: raw['endOffset'] } : {}),
        ...(typeof raw['full'] === 'boolean' ? { full: raw['full'] } : {}),
      }
    case 'backlogReply':
      return { t: 'backlogReply', name: raw['name'] as string }
    case 'activity':
      return { t: 'activity', name: raw['name'] as string }
    case 'memory':
      return {
        t: 'memory',
        name: raw['name'] as string,
        rss_kb: (raw['rss_kb'] as number) ?? 0,
        growing: (raw['growing'] as boolean) ?? false,
      }
    case 'memoryPressure': {
      const level = raw['level']
      if (level !== 'normal' && level !== 'warning' && level !== 'critical') return null
      return {
        t: 'memoryPressure',
        level,
        current_kb: (raw['current_kb'] as number) ?? 0,
        budget_kb: (raw['budget_kb'] as number) ?? 0,
        blocked: (raw['blocked'] as boolean) ?? false,
      }
    }
    case 'piEvent': {
      const event = raw['event']
      if (typeof raw['name'] !== 'string' || typeof raw['seq'] !== 'number'
        || !event || typeof event !== 'object' || Array.isArray(event)) return null
      return { t: 'piEvent', name: raw['name'], seq: raw['seq'], event: event as Record<string, unknown> }
    }
    case 'piStatus':
      if (typeof raw['name'] !== 'string' || typeof raw['available'] !== 'boolean') return null
      return { t: 'piStatus', name: raw['name'], available: raw['available'] }
    case 'resourcePressure': {
      const level = raw['level']
      const causes = raw['causes']
      if ((level !== 'normal' && level !== 'critical')
        || !Array.isArray(causes)
        || !causes.every((cause) => cause === 'cpu' || cause === 'io' || cause === 'memory')) return null
      return { t: 'resourcePressure', level, causes: [...causes] as Array<'cpu' | 'io' | 'memory'>, blocked: (raw['blocked'] as boolean) ?? false }
    }
    case 'memoryGuard': {
      const event = decodeMemoryGuardEvent(raw)
      return event && { t: 'memoryGuard', event }
    }
    case 'tasks':
      if (typeof raw['id'] !== 'number') return null
      return { t: 'tasks', id: raw['id'], report: decodeTasksReport(raw['report']) }
    case 'task-action-done':
      if (typeof raw['id'] !== 'number') return null
      return {
        t: 'task-action-done', id: raw['id'],
        reached: typeof raw['reached'] === 'number' ? raw['reached'] : 0,
        error: typeof raw['error'] === 'string' ? raw['error'] : null,
      }
    case 'titleSet':
      if (typeof raw['name'] !== 'string' || (raw['title'] !== null && typeof raw['title'] !== 'string')) return null
      return { t: 'titleSet', name: raw['name'], title: raw['title'] as string | null }
    case 'created':
      return typeof raw['name'] === 'string' ? { t: 'created', name: raw['name'] } : null
    case 'closedSessions': {
      const sessions = parseClosedWebSessions(raw['sessions'])
      return sessions === null ? null : { t: 'closedSessions', sessions }
    }
    case 'browserEvent':
      return { t: 'browserEvent', event: raw['event'] }
    case 'browserAssociation':
      if (typeof raw['ws'] !== 'number' || typeof raw['tab'] !== 'number') return null
      return { t: 'browserAssociation', ws: raw['ws'], tab: raw['tab'], ...(raw['browser'] !== undefined ? { browser: raw['browser'] } : {}) }
    case 'browserFrame':
      if (typeof raw['id'] !== 'string') return null
      return { t: 'browserFrame', id: raw['id'], ...(typeof raw['screenshotId'] === 'string' ? { screenshotId: raw['screenshotId'] } : {}), ...(typeof raw['generation'] === 'number' ? { generation: raw['generation'] } : {}), ...(typeof raw['pageIncarnation'] === 'string' ? { pageIncarnation: raw['pageIncarnation'] } : {}) }
    default:
      return null
  }
}

/** Map a broadcast-class `ServerMsg` to the `{frame:{type:'control',msg:{kind:...}}}`
 * shape `main.tsx`'s `toEvent` (and the Electron client's `daemon-event`)
 * expect. `exit`/`backlog`/`backlogReply` are excluded on purpose: `exit` is
 * handled by `PaneLink` (it needs no translation help, just a name/code
 * passthrough), and the backlog messages need the binary payload that
 * arrives in a separate frame — see `ControlLink`. Created/titleSet replies
 * are forwarded only when the web server correlates them to this operation. */
export function toDaemonEvent(
  m: Extract<ServerMsg, { t: 'sessions' | 'error' | 'activity' | 'memory' | 'memoryPressure' | 'resourcePressure' | 'memoryGuard' | 'tasks' | 'task-action-done' | 'titleSet' | 'created' | 'closedSessions' }>,
): unknown {
  switch (m.t) {
    case 'sessions':
      return { frame: { type: 'control', msg: { kind: 'Sessions', sessions: m.sessions } } }
    case 'error':
      return { frame: { type: 'control', msg: { kind: 'Error', msg: m.msg } } }
    case 'activity':
      return { frame: { type: 'control', msg: { kind: 'Activity', name: m.name } } }
    case 'memory':
      return {
        frame: {
          type: 'control',
          msg: { kind: 'MemoryStat', name: m.name, rss_kb: m.rss_kb, growing: m.growing },
        },
      }
    case 'memoryPressure':
      return {
        frame: {
          type: 'control',
          msg: {
            kind: 'MemoryPressure',
            level: m.level,
            current_kb: m.current_kb,
            budget_kb: m.budget_kb,
            blocked: m.blocked,
          },
        },
      }
    case 'resourcePressure':
      return {
        frame: {
          type: 'control',
          msg: { kind: 'ResourcePressure', level: m.level, causes: m.causes, blocked: m.blocked },
        },
      }
    case 'memoryGuard':
      return { frame: { type: 'control', msg: { kind: 'MemoryGuard', event: m.event } } }
    case 'tasks':
      return { frame: { type: 'control', msg: { kind: 'Tasks', request_id: m.id, report: m.report } } }
    case 'task-action-done':
      return { frame: { type: 'control', msg: { kind: 'TaskActionDone', request_id: m.id, reached: m.reached, error: m.error } } }
    case 'titleSet':
      return { frame: { type: 'control', msg: { kind: 'TitleSet', name: m.name, title: m.title } } }
    case 'created':
      return { frame: { type: 'control', msg: { kind: 'Created', name: m.name } } }
    case 'closedSessions':
      return {
        frame: {
          type: 'control',
          msg: {
            kind: 'ClosedSessions',
            sessions: m.sessions.map((session) => ({
              id: session.id,
              closed_at: session.closedAt,
              name: session.name,
              cwd: session.cwd,
              kind: session.kind,
              ...(session.title === undefined ? {} : { title: session.title }),
              resumable: session.resumable,
            })),
          },
        },
      }
  }
}

function toBytes(data: unknown): Uint8Array {
  return data instanceof Uint8Array ? data : new Uint8Array(data as ArrayBufferLike)
}

// ---- ControlLink: session lifecycle + the daemon event stream -------------

/** The one non-pane WebSocket: session lifecycle commands (create/kill/
 * rename/suspend/resume/dumpBacklog) out, and the `onDaemonEvent` stream in.
 * Never sends `{t:'open'}` — it has nothing to Attach, so it never receives
 * pty `Data`/`backlog` either. */
export class ControlLink {
  private socket: SocketLike
  private targets: Set<string> | null = null
  private displayedSnapshot = false
  private reconnectAttempt = 0

  get ready(): boolean {
    return this.targets !== null && this.socket.readyState === SOCKET_OPEN
  }

  hasTarget(name: string): boolean {
    return this.ready && !!this.targets?.has(name)
  }
  /** Names awaiting a `DumpBacklog` payload, FIFO. The hub processes one
   * client's queue strictly in order (`Client.tx` is a single bounded
   * channel), so a `backlogReply` marker and the binary that follows it are
   * always adjacent even with two dumps in flight for different sessions —
   * shifting the oldest pending name off this queue when the binary arrives
   * pairs them correctly without needing the marker to repeat the name past
   * matching a set of one. */
  private readonly dumpPending: string[] = []

  constructor(
    private readonly connectSocket: () => SocketLike,
    private readonly dispatch: (ev: unknown) => void,
  ) {
    this.socket = connectSocket()
    this.wire()
  }

  private wire(): void {
    const s = this.socket
    let ended = false
    // A pre-upgrade host has no marker. Once negotiated on this socket,
    // missing or malformed markers cannot silently re-enable writes.
    let requiresFreshness = false
    const pause = (): void => {
      this.targets = null
      this.dumpPending.length = 0
      this.dispatch({ status: 'upstream-lost' })
    }
    s.onclose = (): void => {
      if (ended || this.socket !== s) return
      ended = true
      this.targets = null
      this.dumpPending.length = 0
      this.dispatch({ status: 'disconnected' })
      setTimeout(() => {
        if (this.socket !== s) return
        this.socket = this.connectSocket()
        this.wire()
      }, reconnectDelayMs(this.reconnectAttempt++))
    }
    s.onerror = (): void => {
      try {
        s.close()
      } catch {
        /* onclose handles the retry */
      }
    }
    s.onmessage = (e: { data: unknown }): void => {
      if (ended || this.socket !== s) return
      if (typeof e.data !== 'string') {
        const name = this.dumpPending.shift()
        if (name !== undefined) {
          this.dispatch({
            frame: { type: 'control', msg: { kind: 'Backlog', name, data: toBytes(e.data) } },
          })
        }
        return
      }
      const msg = parseServerMsg(e.data)
      if (!msg) return
      if (msg.t === 'upstream') {
        requiresFreshness = true
        pause()
        return
      }
      if (msg.t === 'sessions') {
        requiresFreshness ||= msg.upstreamFresh !== undefined
        if (!Array.isArray(msg.sessions) || msg.sessions.some(row => typeof row?.name !== 'string')) {
          pause()
          return
        }
        if (requiresFreshness && msg.upstreamFresh !== true) {
          pause()
          // A cold visitor can inspect cached rows. Never replace an already
          // mounted workspace with a stale (possibly empty) cache.
          if (!this.displayedSnapshot && msg.sessions.length) {
            this.displayedSnapshot = true
            this.dispatch(toDaemonEvent(msg))
          }
          return
        }
        this.displayedSnapshot = true
        // A fresh authoritative snapshot proves the upstream healthy, so
        // the next drop retries from the backoff floor again.
        this.reconnectAttempt = 0
        const recovered = !this.ready
        this.targets = new Set(msg.sessions.map(row => row.name as string))
        this.dispatch(toDaemonEvent(msg))
        if (recovered) this.dispatch({ status: 'connected' })
        return
      }
      // Older web servers signal upstream loss with this exact error.
      if (msg.t === 'error' && msg.msg === 'daemon unreachable') {
        pause()
        return
      }
      if (msg.t === 'backlogReply') {
        this.dumpPending.push(msg.name)
        return
      }
      // `backlog` (the Attach-replay tag) and `exit` never reach this
      // connection — it never opens anything — but ignore rather than
      // assume, matching the "unknown t is ignored" discipline `app.js` and
      // `parse_browser_msg` already use.
      if (msg.t === 'backlog' || msg.t === 'exit' || msg.t === 'piEvent' || msg.t === 'piStatus') return
      if (msg.t === 'browserEvent') { this.dispatch({ browserEvent: msg.event }); return }
      if (msg.t === 'browserAssociation') { this.dispatch({ browserAssociation: { ws: msg.ws, tab: msg.tab, ...(msg.browser !== undefined ? { browser: msg.browser } : {}) } }); return }
      if (msg.t === 'browserFrame') { this.dispatch({ browserFrame: msg }); return }
      this.dispatch(toDaemonEvent(msg))
    }
  }

  send(msg: { t: string; [key: string]: unknown }): void {
    // Never store user intent across a socket boundary. In particular a Kill
    // must not outlive the list and confirmation that authorized it.
    const target = msg.t === 'move' ? msg.from
      : msg.t === 'create' || msg.t === 'reopenClosed' ? undefined : msg.name
    if (!this.ready || (typeof target === 'string' && !this.hasTarget(target))) {
      if (msg.t !== 'focus') this.dispatch({ notice: this.ready
        ? 'The session changed. Review the current list before trying again.'
        : 'Action not sent. Wait for Amber to reconnect.' })
      return
    }
    this.socket.send(JSON.stringify(msg))
  }
}

// ---- PaneLink: one dedicated connection per open pane ----------------------

/** The negotiated delta-replay cursor presented on `open` (W2). `epoch`
 * stays a decimal STRING end to end — ring epochs exceed JS's safe-integer
 * range, so it is only ever compared, never converted. */
export interface PaneCursor {
  epoch: string
  offset: number
}

/** Safety valve mirroring `router.ts`: bound deliveries awaiting the
 * renderer's parsed acknowledgement. Exceeding it means the renderer is
 * not draining, so the socket is recycled and the next `open` falls back
 * to a full replay rather than growing this list without bound. */
export const MAX_PENDING_PANE_DELIVERIES = 8192

function isSafeOffset(v: unknown): v is number {
  return typeof v === 'number' && Number.isSafeInteger(v) && v >= 0
}

function isEpochString(v: unknown): v is string {
  return typeof v === 'string' && v.length > 0 && /^[0-9]+$/.test(v)
}

/** One forwarded binary frame awaiting the renderer's parsed ack. */
interface PendingPaneDelivery {
  id: number
  generation: number
  /** Exclusive stream end this delivery commits when acked (null: none). */
  endOffset: number | null
  epoch: string | null
  acked: boolean
}

/**
 * What replay the next binary frame is. `'awaiting-announce'` spans the
 * window between our `open` and the server's `backlog` marker; a binary
 * frame landing there came from a wire that never announces (legacy), so
 * it is the untagged full replay. `'full'` resets the terminal,
 * `'delta'` appends at the presented cursor; `'full-uncommitted'` is a
 * full-shaped frame whose announcement carried no usable cursor fields,
 * so it renders (as a reset) but can commit no watermark.
 */
type PendingReplay = 'awaiting-announce' | 'full' | 'delta' | 'full-uncommitted'

/** One pane's dedicated `/ws` connection + the `MessageChannel` port bridged
 * to it (spec §2.2/§4a). Reproduces the preload's `pane-port` contract
 * exactly: raw pty bytes flow to `port.postMessage`, keystrokes flow back as
 * binary sends — `Pane.tsx` needs no changes to consume either end.
 *
 * Cursor negotiation (W2, mirroring `app/src/client/router.ts`): every
 * `open` carries an additive `cursor`. A fresh `PaneLink` presents
 * `{epoch:'0',offset:0}` — a new terminal is empty and must take the full
 * replay the server answers with `full:true`. A surviving link presents
 * its COMMITTED watermark (epoch string + absolute offset) only when
 * every delivery posted to the pane has been acknowledged as parsed
 * (`{generation, deliveryId, parsed:true}` back over the port); the
 * committed cursor advances exclusively over that contiguous acked
 * prefix — never on announcement, never on `postMessage`. An
 * unacknowledged delivery at reconnect time makes the applied prefix
 * uncertain, so the old generation is invalidated and `{epoch:'0'}`
 * forces a controlled full reset instead of risking a duplicated prefix.
 * A legacy server ignores `cursor` and answers with the bare marker:
 * the frame still renders as a full reset but commits nothing.
 *
 * The server-side viewer thread reconnects to the daemon itself after a
 * backend drop and re-announces on THIS socket from the cursor
 * ORIGINALLY sent at `open` (`viewer.rs`). If the terminal has since
 * advanced past that cursor, the re-announced delta would overlap bytes
 * already applied. That overlap is detected below and never applied:
 * the frame is swallowed, the socket is recycled, and the next `open`
 * presents the safe committed cursor (or `{epoch:'0'}` — a full reset —
 * when the acked prefix is uncertain). A re-announced FULL replay is
 * always safe to apply as a reset. The pane itself is never remounted
 * for any of this; input is dropped, never queued or replayed. */
export class PaneLink {
  private socket: SocketLike
  private retry: ReturnType<typeof setTimeout> | null = null
  private reconnectAttempt = 0
  // --- W2 cursor state (one link == one mounted terminal's lifetime) ---
  private generation = 0
  private nextDeliveryId = 1
  private deliveries: PendingPaneDelivery[] = []
  private committedEpoch: string | null = null
  private committedOffset = 0
  private announcedEpoch: string | null = null
  private announcedEnd: number | null = null
  private streamEpoch: string | null = null
  private streamEnd: number | null = null
  private pendingKind: PendingReplay | null = null
  /** Cursor presented by the CURRENT socket's `open` — the start the
   * server replays deltas from, including on its internal reconnects. */
  private sentCursor: PaneCursor = { epoch: '0', offset: 0 }
  /** This socket is being torn down because its stream can no longer be
   * spliced safely; every further frame on it is swallowed. */
  private poisoned = false
  // Debounces the pane's own `{resize:{cols,rows}}` port message (below) —
  // cleared and restarted on every one, so only the size the drag SETTLES on
  // reaches the wire. Mirrors main.tsx's 300 ms "no write mid-drag" layout
  // debounce (same policy: only the settled value matters), reused rather
  // than inventing a second number.
  private resizeTimer: ReturnType<typeof setTimeout> | null = null
  // Set by our own `close()`. Without this, `close()`'s own `socket.close()`
  // fires `onclose` like any other drop and schedules a reconnect — a pane
  // deliberately closed (unmount/workspace-switch) would resurrect a zombie
  // socket a second later, the exact leak task 2 warns about.
  private closed = false

  constructor(
    private readonly session: string,
    private readonly connectSocket: () => SocketLike,
    private readonly port: PortLike,
    private readonly onExit: (name: string, code: number) => void,
    private readonly onReady: (ready: boolean) => void = () => {},
    private readonly canInput: () => boolean = () => true,
  ) {
    this.socket = connectSocket()
    this.wire()
    this.port.onmessage = (e: { data: unknown }): void => {
      const m = e.data as {
        data?: Uint8Array
        resize?: { cols: number; rows: number }
        generation?: unknown
        deliveryId?: unknown
        parsed?: unknown
      }
      // Parsed acknowledgement from the renderer's ordered xterm callback
      // (see `Pane.tsx`/`replayQueue.ts`): the ONLY proof that bytes were
      // consumed, hence the only thing that may advance the committed
      // cursor. Stale generations/unknown ids/non-parsed messages are
      // ignored — they cannot prove the current terminal parsed anything.
      if ('parsed' in m) {
        if (
          m.parsed === true
          && isSafeOffset(m.generation)
          && typeof m.deliveryId === 'number'
          && Number.isSafeInteger(m.deliveryId)
        ) {
          this.onParsedAck(m.generation, m.deliveryId)
        }
        return
      }
      // Input on a poisoned socket is dropped, never queued for replay:
      // the socket is being recycled and a keystroke must not land twice
      // (or on a stream whose position we no longer trust).
      if (!this.closed && !this.poisoned && m.data && this.canInput() && this.socket.readyState === SOCKET_OPEN) {
        this.socket.send(m.data instanceof Uint8Array ? m.data : new Uint8Array(m.data))
      }
      // The browser may now resize its own pty (2026-08-01 decision reversing
      // the earlier "never resize" rule — see the file header). Debounced:
      // `crates/amber/src/web.rs`'s `map_browser_msg` is the actual bounds/
      // liveness check, this just paces the wire.
      if (m.resize) {
        const cols = m.resize.cols
        const rows = m.resize.rows
        if (this.resizeTimer !== null) clearTimeout(this.resizeTimer)
        this.resizeTimer = setTimeout(() => {
          this.resizeTimer = null
          if (!this.closed && !this.poisoned && this.canInput() && this.socket.readyState === SOCKET_OPEN) {
            this.socket.send(JSON.stringify({ t: 'resize', name: this.session, cols, rows }))
          }
        }, RESIZE_DEBOUNCE_MS)
      }
    }
    this.port.start()
  }

  private wire(): void {
    const s = this.socket
    const session = this.session
    s.onopen = (): void => {
      if (this.closed || this.socket !== s || this.retry !== null) return
      // Sent on EVERY (re)connect, first one included — there is no separate
      // "queued open at construction time" path competing with it, which is
      // what let the spike's `everConnected` guard exist to fix a double-
      // Attach in the first place. One trigger, one send. The cursor rides
      // along (see `sendOpen`): `{epoch:'0'}` opts a fresh terminal into
      // the announcement; a surviving terminal presents its committed
      // watermark instead.
      this.sendOpen(s)
      // Empty shells can be silent. Transport availability does not imply
      // that a command has completed or that the agent is working.
      this.onReady(true)
    }
    s.onclose = (): void => {
      if (this.closed || this.socket !== s || this.retry !== null) return
      if (this.resizeTimer !== null) clearTimeout(this.resizeTimer)
      this.resizeTimer = null
      this.onReady(false)
      this.retry = setTimeout(() => {
        this.retry = null
        if (this.closed || this.socket !== s) return
        this.socket = this.connectSocket()
        this.wire()
      }, reconnectDelayMs(this.reconnectAttempt++))
    }
    s.onerror = (): void => {
      try {
        s.close()
      } catch {
        /* onclose handles the retry */
      }
    }
    s.onmessage = (e: { data: unknown }): void => {
      if (this.closed || this.socket !== s || this.retry !== null) return
      // A poisoned socket is being torn down (see `poisonSocket`): swallow
      // everything it still delivers so no overlapping or unspliceable
      // frame can reach the pane. The reconnect presents a safe cursor.
      if (this.poisoned) return
      if (typeof e.data !== 'string') {
        this.onBinaryFrame(toBytes(e.data))
        return
      }
      const msg = parseServerMsg(e.data)
      if (!msg) return
      if (msg.t === 'backlog') {
        this.onBacklogMarker(msg)
        return
      }
      if (msg.t === 'exit') {
        this.onExit(msg.name, msg.code)
        return
      }
      // The server already reports the host grid. A Mosaic tile follows it
      // locally, without changing the shared PTY or adding a React update.
      if (msg.t === 'sessions' && Array.isArray(msg.sessions)) {
        const row = msg.sessions.find(item => item?.name === session)
        if (row && Number.isInteger(row.cols) && Number.isInteger(row.rows)
          && row.cols > 1 && row.cols <= 1000 && row.rows > 0 && row.rows <= 500) {
          this.port.postMessage({ hostGrid: { cols: row.cols, rows: row.rows } })
        }
      }
    }
  }

  /**
   * Send the `open` for one socket generation, choosing the replay the
   * surviving terminal actually needs (mirrors `router.ts::sendAttach`).
   * The committed watermark is presented ONLY when every delivery so far
   * has been acknowledged — an unacknowledged delivery makes the applied
   * prefix uncertain (the renderer may be mid-parse), so the old
   * generation is invalidated and `{epoch:'0',offset:0}` forces a
   * controlled full reset on the replacement socket. With no committed
   * watermark yet, `{epoch:'0',offset:0}` still opts this connection
   * into the announcement that establishes the cursor.
   */
  private sendOpen(s: SocketLike): void {
    const uncertain = this.deliveries.some((d) => !d.acked)
    this.generation += 1
    // The previous generation can no longer be acknowledged meaningfully:
    // its deliveries are dropped, and any late ack for them is stale.
    this.deliveries = []
    this.announcedEpoch = null
    this.announcedEnd = null
    this.streamEpoch = null
    this.streamEnd = null
    this.poisoned = false
    let cursor: PaneCursor
    if (!uncertain && this.committedEpoch !== null && isSafeOffset(this.committedOffset)) {
      cursor = { epoch: this.committedEpoch, offset: this.committedOffset }
    } else {
      if (uncertain) {
        // Never let a later reconnect resurrect the uncertain prefix as
        // a delta start: the terminal may hold a partial slice of it.
        this.committedEpoch = null
        this.committedOffset = 0
      }
      cursor = { epoch: '0', offset: 0 }
    }
    this.sentCursor = cursor
    this.pendingKind = 'awaiting-announce'
    s.send(JSON.stringify({ t: 'open', name: this.session, cursor }))
  }

  /** Tag one delivery for the pane port, exactly mirroring `router.ts`:
   * full replays carry `backlog:true` (the pane resets), deltas and live
   * frames do not. The delivery commits its end offset only when the
   * renderer acknowledges it as parsed. */
  private tagDelivery(endOffset: number | null, epoch: string | null): PendingPaneDelivery {
    const delivery: PendingPaneDelivery = {
      id: this.nextDeliveryId++,
      generation: this.generation,
      endOffset,
      epoch,
      acked: false,
    }
    this.deliveries.push(delivery)
    return delivery
  }

  /**
   * Advance the committed watermark over the contiguous acked prefix.
   * Stale generations and unknown ids are ignored: they cannot prove the
   * current terminal parsed anything.
   */
  private onParsedAck(generation: number, deliveryId: number): void {
    if (generation !== this.generation) return
    const delivery = this.deliveries.find((d) => d.id === deliveryId)
    if (!delivery || delivery.generation !== generation) return
    delivery.acked = true
    while (this.deliveries[0]?.acked) {
      const head = this.deliveries.shift() as PendingPaneDelivery
      if (head.endOffset !== null && head.epoch !== null) {
        this.committedEpoch = head.epoch
        this.committedOffset = head.endOffset
      }
    }
  }

  /** Forget every cursor claim. The next `open` presents `{epoch:'0'}`
   * and takes a full replay — the safe fallback for a stream position
   * this link can no longer describe (legacy wire, unsafe offset). */
  private clearCommitted(): void {
    this.committedEpoch = null
    this.committedOffset = 0
    this.announcedEpoch = null
    this.announcedEnd = null
    this.streamEpoch = null
    this.streamEnd = null
  }

  /**
   * Recycle this socket because its stream can no longer be spliced
   * safely (overlap, length mismatch, pending-delivery bound). Every
   * further frame on it is swallowed; `onclose` drives the jittered
   * reconnect, whose `open` presents the committed cursor when the
   * acked prefix has drained by then, else a full-reset `{epoch:'0'}`.
   * The mounted pane and its geometry are untouched — only the
   * transport generation turns over.
   */
  private poisonSocket(): void {
    this.pendingKind = null
    this.poisoned = true
    try {
      this.socket.close()
    } catch {
      /* onclose drives the reconnect; a socket that refuses to close
         still cannot deliver past the `poisoned` guard above. */
    }
  }

  /**
   * Classify a `backlog` marker. All-negotiated-fields + decimal epoch +
   * safe offset is a cursor announcement; nothing at all is the legacy
   * bare marker; anything partial or unsafe is malformed and must render
   * as a full reset that commits nothing.
   */
  private classifyMarker(msg: Extract<ServerMsg, { t: 'backlog' }>): 'legacy' | 'malformed' | 'negotiated' {
    const present = [msg.epoch, msg.endOffset, msg.full].filter((v) => v !== undefined).length
    if (present === 0) return 'legacy'
    if (
      present === 3
      && isEpochString(msg.epoch)
      && isSafeOffset(msg.endOffset)
      && typeof msg.full === 'boolean'
    ) {
      return 'negotiated'
    }
    return 'malformed'
  }

  /** Arm the pending replay from a negotiated announcement. Sets the
   * expected stream position; commits nothing (that waits for the ack). */
  private armNegotiated(epoch: string, endOffset: number, full: boolean): void {
    this.announcedEpoch = epoch
    this.announcedEnd = endOffset
    this.streamEpoch = epoch
    this.streamEnd = endOffset
    this.pendingKind = full ? 'full' : 'delta'
  }

  /**
   * Handle one `backlog` marker — the announcement for the one binary
   * frame that follows it (including a zero-length frame).
   *
   * Before the first frame of this socket generation (`awaiting-announce`,
   * or a duplicate marker still awaiting its frame) the announcement
   * simply describes that frame; a duplicate replaces the pending one
   * because nothing for it has been posted to the pane yet.
   *
   * On a LIVE stream (`pendingKind === null`) a marker is unsolicited:
   * the server-side viewer reconnected to the daemon and re-announced
   * from the cursor sent at `open`. A full replay is safe (reset, then
   * apply) and supersedes queued deliveries under a new generation. A
   * delta is safe ONLY when nothing has been applied beyond the sent
   * cursor yet — committed and announced stream positions both still
   * sit exactly on it — because its bytes start there; anything further
   * means those bytes are already (or are being) applied and the delta
   * would duplicate them. Overlap is never applied: the socket is
   * recycled and the next `open` resumes from the safe committed cursor.
   */
  private onBacklogMarker(msg: Extract<ServerMsg, { t: 'backlog' }>): void {
    const kind = this.classifyMarker(msg)
    const firstCycle = this.pendingKind !== null

    if (kind === 'negotiated') {
      const epoch = msg.epoch as string
      const endOffset = msg.endOffset as number
      const full = msg.full as boolean
      if (!full && (this.sentCursor.epoch === '0' || epoch !== this.sentCursor.epoch || endOffset < this.sentCursor.offset)) {
        // A delta from a stream identity/position we never presented
        // cannot be spliced onto this terminal under any reading.
        this.clearCommitted()
        this.poisonSocket()
        return
      }
      if (firstCycle) {
        this.armNegotiated(epoch, endOffset, full)
      } else if (full) {
        // Unsolicited full replay: payload is the whole scrollback, so
        // the pane's reset makes overlap impossible. Supersede anything
        // still queued from the old generation (its acks would never
        // legitimately arrive — `replayQueue` drops superseded frames).
        this.generation += 1
        this.deliveries = []
        this.armNegotiated(epoch, endOffset, full)
      } else if (
        this.committedEpoch === epoch
        && this.streamEpoch === epoch
        && this.committedOffset === this.sentCursor.offset
        && this.streamEnd === this.sentCursor.offset
      ) {
        // Nothing applied beyond the sent cursor: this delta is exactly
        // the missing tail, appended in the same generation.
        this.armNegotiated(epoch, endOffset, full)
      } else {
        // OVERLAP: the terminal has already applied bytes past the
        // sent cursor (committed, or announced/in-flight via
        // `streamEnd`), and this delta starts again at the sent cursor.
        // Never apply it: recycle the socket and resume from the safe
        // committed cursor on the next open.
        this.poisonSocket()
        return
      }
    } else {
      // Legacy bare marker or malformed announcement: the next frame is
      // a full replay that commits nothing. On a live stream that is an
      // unsolicited re-announce — supersede queued deliveries under a
      // new generation, as for a negotiated full.
      if (!firstCycle) {
        this.generation += 1
        this.deliveries = []
      }
      this.announcedEpoch = null
      this.announcedEnd = null
      this.pendingKind = 'full-uncommitted'
    }
    // The upstream answered an attach: it is healthy, so the next drop
    // retries from the backoff floor.
    this.reconnectAttempt = 0
  }

  /** Forward one binary frame to the pane port under the cursor state
   * machine. Mirrors `router.ts`'s Data arms exactly. */
  private onBinaryFrame(bytes: Uint8Array): void {
    // Bound pending state BEFORE copying anything further: a renderer
    // that stops acknowledging must not let this list (or the pane
    // queue behind it) grow without bound. The dropped frame is
    // recovered by the full replay the recycled socket's open forces.
    if (this.deliveries.length >= MAX_PENDING_PANE_DELIVERIES) {
      this.clearCommitted()
      this.poisonSocket()
      return
    }
    const pending = this.pendingKind
    if (pending !== null) {
      this.pendingKind = null
      if (pending === 'awaiting-announce') {
        // Old daemon/legacy wire: no announcement exists, so this IS the
        // untagged full replay. Drop any committed watermark — nothing
        // on that wire maintains it.
        this.clearCommitted()
        const delivery = this.tagDelivery(null, null)
        this.port.postMessage({ data: bytes, backlog: true, generation: delivery.generation, deliveryId: delivery.id })
        return
      }
      if (pending === 'full-uncommitted') {
        // Full-shaped frame with no usable cursor fields: render the
        // reset, commit nothing, and forget the old watermark (the
        // snapshot's start offset is unknowable, so a later delta from
        // it would duplicate the replayed prefix).
        this.clearCommitted()
        const delivery = this.tagDelivery(null, null)
        this.port.postMessage({ data: bytes, backlog: true, generation: delivery.generation, deliveryId: delivery.id })
        return
      }
      // Committable replay: 'full' resets first, 'delta' appends. Either
      // way it commits `announcedEnd` only once parsed — the frame's own
      // length is never counted (a full replay carries the mode preamble).
      if (pending === 'delta') {
        // A delta must be EXACTLY the bytes between the presented
        // cursor and the announced end. Any other length means the
        // stream position does not match the announcement — applying
        // it would silently duplicate or skip a prefix, so recycle.
        const expected = (this.announcedEnd as number) - this.sentCursor.offset
        if (
          this.announcedEpoch !== this.sentCursor.epoch
          || expected < 0
          || bytes.length !== expected
        ) {
          this.clearCommitted()
          this.poisonSocket()
          return
        }
      }
      const delivery = this.tagDelivery(this.announcedEnd, this.announcedEpoch)
      this.port.postMessage(
        pending === 'full'
          ? { data: bytes, backlog: true, generation: delivery.generation, deliveryId: delivery.id }
          : { data: bytes, generation: delivery.generation, deliveryId: delivery.id },
      )
      return
    }
    // Live output after the replay. Its exclusive end continues from the
    // announced stream position; it commits only on ack. Raw bytes only —
    // the administrative full-replay preamble never enters this accounting
    // because a committable announcement sets `streamEnd` absolutely.
    let endOffset: number | null = null
    if (this.streamEnd !== null) {
      endOffset = this.streamEnd + bytes.length
      this.streamEnd = endOffset
    }
    const delivery = this.tagDelivery(endOffset, endOffset !== null ? this.streamEpoch : null)
    this.port.postMessage({ data: bytes, generation: delivery.generation, deliveryId: delivery.id })
  }

  /** Tear down this pane: close the port, then the socket. No `{t:'close'}`
   * send — simply closing the connection makes the server's own
   * `remove_client` -> `detach_if_unwanted` do the identical Detach, and a
   * `{t:'close'}` after the daemon has already forgotten the session (or
   * before the very first `open` lands) would just draw a spurious
   * "no such session" error back at nobody. */
  /**
   * Hand back a borrowed pty grid (spec §2.3) without closing the pane.
   *
   * The server releases on socket death anyway — that is what covers a phone
   * that walks out of Wi-Fi range — but waiting for a TCP timeout would leave
   * the desktop squeezed for as long as it takes. This is the fast path for
   * the common case: the user un-zoomed, backgrounded the tab, or closed it.
   */
  release(): void {
    // A fit posted just before the user leaves desktop/focus mode is still
    // sitting in this debounce window. Cancel it before releasing the borrowed
    // grid or that stale resize can arrive afterward and immediately re-borrow
    // the geometry we just handed back.
    if (this.resizeTimer !== null) {
      clearTimeout(this.resizeTimer)
      this.resizeTimer = null
    }
    if (this.closed || this.socket.readyState !== SOCKET_OPEN) return
    this.socket.send(JSON.stringify({ t: 'release' }))
  }

  close(): void {
    this.closed = true
    if (this.retry !== null) clearTimeout(this.retry)
    if (this.resizeTimer !== null) clearTimeout(this.resizeTimer)
    // Ask for the grid back before the socket goes; the server-side release on
    // close is the backstop, not the primary path.
    this.release()
    this.port.close()
    this.socket.close()
  }
}

// ---- PiPaneLink: event-only semantic Pi connection -------------------------

/** A graphical Pi pane deliberately does not send `open`, binary input, or
 * resize. It carries only whitelisted semantic events and Pi commands. */
export class PiPaneLink {
  private socket: SocketLike
  private closed = false
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null
  private reconnectAttempt = 0

  constructor(
    private readonly session: string,
    private readonly connectSocket: () => SocketLike,
    private readonly port: PortLike,
    private readonly canSend: () => boolean = () => true,
  ) {
    this.socket = connectSocket()
    this.wire()
    this.port.onmessage = (e: { data: unknown }): void => {
      const command = (e.data as { command?: import('../shared/proto').PiCommand })?.command
      if (!command || this.closed || this.socket.readyState !== SOCKET_OPEN || !this.canSend()) return
      switch (command.kind) {
        case 'Snapshot':
          this.socket.send(JSON.stringify({ t: 'piOpen', name: this.session }))
          break
        case 'Prompt':
          this.socket.send(JSON.stringify({
            t: 'piPrompt', name: this.session, message: command.message, delivery: command.delivery,
          }))
          break
        case 'PromptWithAttachments':
          this.socket.send(JSON.stringify({
            t: 'piPromptWithAttachments', name: this.session, requestId: command.requestId,
            message: command.message, delivery: command.delivery, attachments: command.attachments,
          }))
          break
        case 'UploadBegin':
          this.socket.send(JSON.stringify({
            t: 'piUploadBegin', name: this.session, requestId: command.requestId,
            filename: command.filename, mimeType: command.mimeType, size: command.size,
          }))
          break
        case 'UploadChunk':
          this.socket.send(JSON.stringify({
            t: 'piUploadChunk', name: this.session, requestId: command.requestId,
            attachmentId: command.attachmentId, offset: command.offset, data: command.data,
          }))
          break
        case 'UploadFinish':
          this.socket.send(JSON.stringify({
            t: 'piUploadFinish', name: this.session, requestId: command.requestId,
            attachmentId: command.attachmentId,
          }))
          break
        case 'UploadCancel':
          this.socket.send(JSON.stringify({
            t: 'piUploadCancel', name: this.session, requestId: command.requestId,
            attachmentId: command.attachmentId,
          }))
          break
        case 'SubagentStatus':
          this.socket.send(JSON.stringify({ t: 'piSubagentStatus', name: this.session, requestId: command.requestId }))
          break
        case 'SubagentTranscript':
          this.socket.send(JSON.stringify({
            t: 'piSubagentTranscript', name: this.session, requestId: command.requestId,
            runId: command.runId, ...(command.index === undefined ? {} : { index: command.index }),
          }))
          break
        case 'SubagentControl':
          this.socket.send(JSON.stringify({
            t: 'piSubagentControl', name: this.session, requestId: command.requestId,
            action: command.action, runId: command.runId,
            ...(command.childId === undefined ? {} : { childId: command.childId }),
            ...(command.index === undefined ? {} : { index: command.index }),
            ...(command.message === undefined ? {} : { message: command.message }),
          }))
          break
        case 'Abort':
          this.socket.send(JSON.stringify({ t: 'piAbort', name: this.session }))
          break
        case 'SetThinkingLevel':
          this.socket.send(JSON.stringify({ t: 'piThinking', name: this.session, level: command.level }))
          break
      }
    }
    this.port.start()
  }

  private wire(): void {
    const socket = this.socket
    socket.onopen = (): void => {
      if (this.closed || this.socket !== socket) return
      this.reconnectAttempt = 0
      socket.send(JSON.stringify({ t: 'piOpen', name: this.session }))
    }
    socket.onclose = (): void => {
      // A replaced socket may still deliver a late close callback. It must not
      // invalidate the replacement transport or schedule a second reconnect.
      if (this.closed || this.socket !== socket) return
      this.port.postMessage({ msg: { kind: 'PiBridgeStatus', name: this.session, available: false } })
      if (this.reconnectTimer !== null) return
      this.reconnectTimer = setTimeout(() => {
        this.reconnectTimer = null
        if (this.closed) return
        this.socket = this.connectSocket()
        this.wire()
      }, reconnectDelayMs(this.reconnectAttempt++))
    }
    socket.onerror = (): void => {
      if (this.closed || this.socket !== socket) return
      try { socket.close() } catch { /* onclose handles retry */ }
    }
    socket.onmessage = (e: { data: unknown }): void => {
      if (this.closed || this.socket !== socket || typeof e.data !== 'string') return
      const msg = parseServerMsg(e.data)
      if (!msg || (msg.t !== 'piEvent' && msg.t !== 'piStatus') || msg.name !== this.session) return
      this.port.postMessage({
        msg: msg.t === 'piEvent'
          ? { kind: 'PiEvent', name: msg.name, seq: msg.seq, event: msg.event }
          : { kind: 'PiBridgeStatus', name: msg.name, available: msg.available },
      })
    }
  }

  close(): void {
    this.closed = true
    if (this.reconnectTimer !== null) {
      clearTimeout(this.reconnectTimer)
      this.reconnectTimer = null
    }
    if (this.socket.readyState === SOCKET_OPEN) {
      this.socket.send(JSON.stringify({ t: 'piClose', name: this.session }))
    }
    this.port.close()
    this.socket.close()
  }
}

// ---- window.amber -----------------------------------------------------------

export interface AmberDeps {
  connectSocket: () => SocketLike
  newChannel: () => { port1: PortLike; port2: unknown }
  postPanePort: (session: string, port2: unknown, mode?: 'terminal' | 'pi') => void
  clipboard: { writeText: (text: string) => Promise<void>; readText: () => Promise<string> }
  /** Remote image paste: upload one image, resolve its host temp path. The
   * real implementation (install.ts) POSTs `/api/clipboard-image` behind the
   * same cookie boundary as `/api/sessions`. Injected so this file stays
   * fetch-free and testable with fakes. */
  pasteImage: (session: string, file: File) => Promise<string>
  home: string
  machineName: string
  softwareGl: boolean
  // Layout CAS (spec 2026-08-01 §6), injected so this file stays fetch-free
  // and testable with fakes (the rest of the file's discipline). The real
  // implementations (install.ts) round-trip `/api/layout` on `amber web`
  // (crates/amber/src/web.rs), behind the same cookie boundary as
  // `/api/sessions`.
  layoutGet: () => Promise<LoadLayoutResult>
  layoutSave: (text: string, version: LayoutVersion) => Promise<SaveLayoutResult>
  // Cookie-gated `/api/router/*` on `amber web`. Injected so this file stays
  // fetch-free; `install.ts` supplies the real wrappers.
  routerApi: RouterApi
  // Cookie-gated `GET /api/usage`. Returns the raw body; the shim decodes it
  // with the same tolerant decoder the control wire uses.
  usageApi: (refresh?: boolean) => Promise<unknown>
  browserApi: BrowserApi
}

export interface BrowserApi {
  context: (value: unknown) => Promise<Record<string, unknown>>
  command: (value: unknown, context?: unknown) => Promise<Record<string, unknown>>
  recovery: (value: unknown) => Promise<Record<string, unknown>>
  snapshot: () => Promise<Record<string, unknown>>
  importWorkspace: (value: unknown) => Promise<Record<string, unknown>>
  frame: (id: string) => Promise<Record<string, unknown>>
}

export interface RouterApi {
  status: () => Promise<string>
  action: (action: string) => Promise<{ ok: boolean; error?: string }>
  slots: () => Promise<{ ok: boolean; error?: string; slots: RouterSlot[] }>
  saveSlots: (slots: unknown[]) => Promise<{ ok: boolean; error?: string }>
  revealKey: (name: string) => Promise<string>
  logTail: () => Promise<string>
}

function notImplemented(name: string): () => never {
  return () => {
    throw new Error(`window.amber.${name}: not available in the web build`)
  }
}

/** Build the full `window.amber` contract (the exact shape `main.tsx`
 * declares globally) over `deps`. Kept separate from `install.ts` so this
 * whole file stays free of `WebSocket`/`MessageChannel`/`window` and is
 * importable under vitest's `node` environment. */
/**
 * Web-only extension to the `window.amber` surface.
 *
 * NOT added to the renderer's `Window['amber']` declaration on purpose: the
 * renderer must never learn a host-specific method (spec §0.1). Only
 * `install.ts` — which is web-only by definition — sees this type.
 */
export type WebAmber = Window['amber'] & {
  /**
   * Hand back every borrowed pty grid without tearing panes down (spec §2.3).
   * Called on `visibilitychange:hidden` and `pagehide`: a phone in a pocket
   * must not keep the desktop squeezed to phone width.
   */
  releaseGrids: () => void
  browserFrame: (id: string) => Promise<Record<string, unknown>>
}

function fanBrowserPayload(reply: Record<string, unknown>, emitEvent: (event: unknown) => void, emitAssociation: (value: unknown) => void): void {
  const association = reply['association']
  if (association && typeof association === 'object' && !Array.isArray(association)) {
    const record = association as Record<string, unknown>
    emitAssociation({ ws: record['ws'], tab: record['tab'], ...(record['browser'] !== undefined ? { browser: record['browser'] } : {}) })
  }
  const events = reply['events']
  if (Array.isArray(events)) {
    for (const entry of events) {
      if (entry && typeof entry === 'object' && !Array.isArray(entry) && 'event' in entry) emitEvent((entry as { event: unknown }).event)
    }
  }
}

export function createAmber(deps: AmberDeps): WebAmber {
  let onEvent: ((d: unknown) => void) | null = null
  const pending: unknown[] = []
  const tabBrowserListeners = new Set<(event: unknown) => void>()
  let associationListener: ((value: unknown) => void) | null = null
  const emitBrowserEvent = (event: unknown): void => { for (const listener of tabBrowserListeners) listener(event) }
  const emitAssociation = (value: unknown): void => { associationListener?.(value) }
  const dispatch = (ev: unknown): void => {
    if (ev && typeof ev === 'object') {
      if ('browserEvent' in ev) { emitBrowserEvent((ev as { browserEvent: unknown }).browserEvent); return }
      if ('browserAssociation' in ev) { emitAssociation((ev as { browserAssociation: unknown }).browserAssociation); return }
    }
    if (onEvent) onEvent(ev)
    else pending.push(ev)
  }

  const control = new ControlLink(deps.connectSocket, dispatch)
  const panes = new Map<string, PaneLink>()
  const piPanes = new Map<string, PiPaneLink>()
  let lastBrowserContext: unknown

  const api: Window['amber'] = {
    nativeTools: false,
    softwareGl: deps.softwareGl,
    homeDir: deps.home,
    machineName: deps.machineName,
    // The browser build is never an ssh mirror; it IS the remote surface.
    remoteHost: '',
    connectHost: notImplemented('connectHost'),
    onConnectHostPrompt: (): void => {},

    onDaemonEvent: (cb): void => {
      onEvent = cb
      for (const ev of pending.splice(0)) cb(ev)
    },

    // --- §2.2/§4a: the pane MessageChannel path, one socket per pane -------
    openPane: (session): void => {
      piPanes.get(session)?.close()
      piPanes.delete(session)
      // A remount (workspace switch) before the old pane's close lands must
      // not leak a second socket+port for the same name — mirrors the
      // Electron client's `router.ts::attach`.
      panes.get(session)?.close()
      const channel = deps.newChannel()
      const report = (ready: boolean): void => dispatch({ paneConnection: { name: session, ready } })
      report(false)
      const link = new PaneLink(session, deps.connectSocket, channel.port1, (name, code) =>
        dispatch({ frame: { type: 'control', msg: { kind: 'Exit', name, code } } }),
        report, () => control.hasTarget(session),
      )
      panes.set(session, link)
      deps.postPanePort(session, channel.port2, 'terminal')
    },
    closePane: (session): void => {
      panes.get(session)?.close()
      panes.delete(session)
      dispatch({ paneConnection: { name: session, ready: true } })
    },
    openPiPane: (session): void => {
      panes.get(session)?.close()
      panes.delete(session)
      piPanes.get(session)?.close()
      const channel = deps.newChannel()
      const link = new PiPaneLink(session, deps.connectSocket, channel.port1, () => control.hasTarget(session))
      piPanes.set(session, link)
      deps.postPanePort(session, channel.port2, 'pi')
    },
    closePiPane: (session): void => {
      piPanes.get(session)?.close()
      piPanes.delete(session)
    },

    // --- session lifecycle: existing browser whitelist ----------------------
    createSession: (name, cwd, sessionKind, title): void => control.send({ t: 'create', name, cwd, kind: sessionKind, ...(title === undefined ? {} : { title }) }),
    killSession: (name): void => control.send({ t: 'kill', name }),
    setSessionTitle: (name, title): void => control.send({ t: 'set-title', name, title }),
    renameSession: (from, to): void => control.send({ t: 'move', from, to }),
    suspendSession: (name): void => control.send({ t: 'suspend', name }),
    resumeSession: (name): void => control.send({ t: 'resume', name }),
    setSessionProtected: (name, protect): void => control.send({ t: 'set-protected', name, protected: protect }),
    resolvePause: (name, action, since): void => control.send({ t: 'resolve-pause', name, action, since }),
    setPaneMemoryLimit: (name, mb): void => control.send({ t: 'set-memory-limit', name, mb }),
    // Asked every two seconds: silent while there is nobody to ask.
    getTasks: (requestId, open, history): void => {
      if (control.ready) control.send({ t: 'tasks', id: requestId, open, history })
    },
    taskAction: (requestId, { pane, pid, start_time, whole_tree, action }): void => {
      if (control.hasTarget(pane)) {
        control.send({ t: 'task-action', id: requestId, name: pane, pid, startTime: start_time, wholeTree: whole_tree, action })
        return
      }
      const error = control.ready ? 'That pane is closed.' : "Amber isn't connected right now. Nothing was done."
      dispatch(toDaemonEvent({ t: 'task-action-done', id: requestId, reached: 0, error }))
    },
    focusSession: (name): void => control.send({ t: 'focus', name }),
    dumpBacklog: (name): void => control.send({ t: 'dumpBacklog', name }),
    listClosedSessions: (): void => control.send({ t: 'listClosed' }),
    reopenClosedSession: (id, name): void => control.send({ t: 'reopenClosed', id, name }),
    forgetClosedSession: (id): void => control.send({ t: 'forgetClosed', id }),
    setBrowserContext: async (context): Promise<unknown> => {
      lastBrowserContext = context
      const reply = await deps.browserApi.context(context)
      fanBrowserPayload(reply, emitBrowserEvent, emitAssociation)
      return reply
    },
    browserCommand: async (command): Promise<unknown> => {
      const reply = await deps.browserApi.command(command, lastBrowserContext)
      fanBrowserPayload(reply, emitBrowserEvent, emitAssociation)
      return { ok: reply['ok'] === true, ...(reply['result'] !== undefined ? { result: reply['result'] } : {}), ...(typeof reply['error'] === 'string' ? { error: reply['error'] } : {}) }
    },
    importWorkspaceBrowsers: async (value): Promise<unknown> => deps.browserApi.importWorkspace(value),
    snapshotWorkspaceBrowsers: async (): Promise<unknown> => deps.browserApi.snapshot(),
    browserRecovery: async (value): Promise<unknown> => deps.browserApi.recovery(value),
    onTabBrowserEvent: (cb): (() => void) => {
      tabBrowserListeners.add(cb)
      return () => { tabBrowserListeners.delete(cb) }
    },
    onBrowserAssociation: (cb): void => { associationListener = cb },

    // --- native browser API, not a stub (spec §3 "Clipboard" row) ----------
    clipboardWrite: (text): void => {
      void deps.clipboard.writeText(text)
    },
    clipboardRead: (): Promise<string> => deps.clipboard.readText(),
    // --- remote image paste: the injected upload, nothing else --------------
    pasteImage: (session, file): Promise<string> => deps.pasteImage(session, file),

    // --- layout CAS (spec §6): thin passthrough to the injected HTTP hooks.
    // `main.tsx`'s persist effect is what actually implements the CAS retry/
    // merge (mergeLayout) — this file only needs to round-trip the wire
    // shape, exactly like every other method here.
    loadLayout: (): Promise<LoadLayoutResult> => deps.layoutGet(),
    saveLayout: (text, version): Promise<SaveLayoutResult> => deps.layoutSave(text, version),

    // --- §7 cuts + native dialogs: visible-throw stubs, never a silent no-op
    saveWorkspaceFile: notImplemented('saveWorkspaceFile'),
    openWorkspaceFile: notImplemented('openWorkspaceFile'),
    pickFolder: notImplemented('pickFolder'),
    // Path resolution is desktop-only (main-process fs.stat) — but unlike the
    // stubs above this sits on a hot interaction path (every selection change
    // in Pane.tsx calls it), so a synchronous throw here was an uncaught
    // exception on every mouse selection in the web build. `null` is the
    // documented "cannot resolve" result (see main.tsx's declared
    // `Promise<string | null>` contract and Pane.tsx's `abs ? ... : null`
    // handling) — decline gracefully instead of throwing.
    resolvePath: (): Promise<string | null> => Promise.resolve(null),
    revealPath: notImplemented('revealPath'),
    editorOpenDialog: notImplemented('editorOpenDialog'),
    editorRead: notImplemented('editorRead'),
    editorSave: notImplemented('editorSave'),
    editorSaveDialog: notImplemented('editorSaveDialog'),
    editorDraftWrite: notImplemented('editorDraftWrite'),
    editorDraftRead: notImplemented('editorDraftRead'),
    editorDraftClear: notImplemented('editorDraftClear'),
    editorInlineImages: notImplemented('editorInlineImages'),
    claudeNames: notImplemented('claudeNames'),
    // Desktop-only: the daemon-side budget control messages are not on the
    // browser whitelist, so there is nothing honest to send.
    getMemoryBudget: notImplemented('getMemoryBudget'),
    setMemoryBudget: notImplemented('setMemoryBudget'),

    // Agent plan quota (design 2026-09-01 §3). Rides an authenticated HTTP
    // route rather than the pane socket — the browser control whitelist is
    // deliberately not widened — and the reply is pushed into the SAME daemon
    // event stream the desktop uses, so the renderer needs no host branch.
    getUsage: (refresh = false): void => {
      void deps
        .usageApi(refresh)
        .then((body) => {
          const raw = (body as { providers?: unknown } | null)?.providers
          const providers = Array.isArray(raw) ? raw.map(decodeProviderUsage) : []
          dispatch({ frame: { type: 'control', msg: { kind: 'Usage', providers } } })
        })
        .catch(() => {
          // A failed poll leaves the last snapshot in place; the next tick
          // retries. Never dispatch an empty list on failure — that would read
          // as "no quota" rather than "not fetched".
        })
    },

    // --- remote access (spec 2026-08-22 §9) --------------------------------
    // The browser IS the remote client; it has no service to manage and no
    // business reading the host's token. These report their own absence
    // rather than throwing, because `main.tsx` calls `webStatus` on mount and
    // an uncaught throw there would take the whole toolbar down.
    webStatus: (): Promise<WebStatus> =>
      Promise.resolve({
        // A page served BY `amber web` cannot manage the service serving it.
        // `main.tsx` hides the pill on this flag rather than painting a
        // permanent red error badge on every phone.
        managed: false,
        unit: 'unknown',
        port: 0,
        url: '',
        tailscale: 'not-installed',
        host: '',
        hasToken: false,
        clients: [],
        sessions: null,
        uptimeSecs: null,
        error: 'remote access is managed from the desktop app',
      }),
    webAction: (): Promise<{ ok: boolean; error?: string }> =>
      Promise.resolve({ ok: false, error: 'not available in the browser' }),
    webUrl: (): Promise<string> => Promise.resolve(''),
    webLogTail: (): Promise<string> => Promise.resolve(''),
    webOpenLocal: (): Promise<void> => Promise.resolve(),

    // --- local router (design 2026-09-01, hosted desktop view 2026-09-01) --
    // Same cookie boundary as `/api/sessions`. The shim never holds the
    // router's bearer token; `amber web` loads it server-side. Keys arrive
    // only from `revealKey`, on a deliberate press.
    routerStatus: async (): Promise<RouterStatus> =>
      parseRouterStatus(await deps.routerApi.status()),
    routerAction: (action: string): Promise<{ ok: boolean; error?: string }> =>
      deps.routerApi.action(action),
    routerSlots: (): Promise<{ ok: boolean; error?: string; slots: RouterSlot[] }> =>
      deps.routerApi.slots(),
    routerSaveSlots: (slots: RouterSlot[]): Promise<{ ok: boolean; error?: string }> =>
      deps.routerApi.saveSlots(slots),
    routerRevealKey: (name: string): Promise<string> => deps.routerApi.revealKey(name),
    routerLogTail: (): Promise<string> => deps.routerApi.logTail(),
    // No `/api/router/*` complete endpoint exists, and the browser must never
    // see the router Bearer token — so enhancement stays a desktop feature.
    routerEnhance: (): Promise<{ ok: boolean; error?: string }> =>
      Promise.resolve({ ok: false, error: 'prompt enhancement needs the desktop app' }),
  }
  return {
    ...api,
    browserFrame: (id: string) => deps.browserApi.frame(id),
    releaseGrids: (): void => {
      for (const link of panes.values()) link.release()
    },
  }
}
