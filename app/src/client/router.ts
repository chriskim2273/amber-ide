import type { Frame } from '../shared/proto'
import { sendRefusalOrigin } from './connection'

export interface PortLike {
  postMessage(m: unknown): void
  on(e: 'message', cb: (e: { data: unknown }) => void): void
  start(): void
  close(): void
}

interface ConnLike {
  // Returns false only when the frame was NOT queued (see Connection.send);
  // legacy fakes return void/undefined, which is NOT a refusal.
  send(f: Frame): boolean | void
  // Optional bounded connection reset (destroy socket -> reconnect -> the
  // `open` path re-issues lifecycle state). Absent on legacy fakes.
  reset?: () => void
  on(e: 'frame', cb: (f: Frame) => void): void
  on(e: 'open', cb: () => void): void
}

export interface RouterOptions {
  /**
   * Called with the refused frame's origin (session name or `'control'`)
   * whenever `conn.send` explicitly refuses a frame. The owner wires this
   * to a rate-bounded Error on the renderer control port. Invoked under a
   * guard: a throwing callback must never escape into a port/connection
   * handler and kill the shared utility process.
   */
  onSendRefused?: (origin: string) => void
}

// Renderer -> utility messages over a pane port. The ack shape returns
// `{generation, deliveryId, parsed: true}` only after the renderer's ordered
// xterm write callback for that delivery has fired.
type Outbound =
  | { data: Uint8Array }
  | { resize: { cols: number; rows: number } }
  | { generation: number; deliveryId: number; parsed: boolean }
type PiOutbound = { command: import('../shared/proto').PiCommand }

/** The client's delta-replay watermark: ring epoch + absolute byte position. */
export interface Watermark {
  epoch: string
  offset: number
}

/**
 * What replay we expect next for a session. `awaiting-ack` covers the window
 * between sending Attach and the daemon's AttachBacklog announcement; if a
 * Data frame lands in that window the peer is an OLD daemon that never
 * announces — that frame is then the untagged legacy full replay.
 */
type PendingReplay = 'awaiting-ack' | 'full' | 'delta'

/** One forwarded Data frame awaiting the renderer's parsed acknowledgement. */
interface PendingDelivery {
  id: number
  generation: number
  /** Exclusive stream end this delivery commits when acked (null: commits nothing). */
  endOffset: number | null
  epoch: string | null
  acked: boolean
  /** Payload bytes held against the session's outstanding budget until acked. */
  bytes: number
}

/**
 * Per-mounted-terminal replay cursor. `committed*` is the ONLY watermark a
 * re-Attach may present, and it advances exclusively when the renderer
 * acknowledges parsed deliveries in order (see `onParsedAck`). Announced
 * and in-flight positions live in `announced*`/`streamEnd` and never leak
 * into a resume claim: a disconnect between announcement, delivery and
 * parse re-requests from the last committed byte, so nothing is skipped
 * and nothing already shown is appended twice.
 */
interface Cursor {
  generation: number
  committedEpoch: string | null
  committedOffset: number
  announcedEpoch: string | null
  announcedEnd: number | null
  /** Expected exclusive end after the announced replay + live lengths so far. */
  streamEnd: number | null
  pendingKind: PendingReplay | null
  deliveries: PendingDelivery[]
  /**
   * Payload bytes posted to this session's port and not yet acked as
   * parsed — the MessagePort backlog this session can make us hold. Only
   * shrinks on ack (per delivery, in order), on generation invalidation
   * (`sendAttach` releases every credit) or on detach (cursor dropped).
   */
  outstandingBytes: number
  /**
   * The byte/count budget overflowed: further Data frames are dropped
   * (never posted, never counted into `streamEnd`, never committed)
   * until the posted prefix has drained by ack — then `onParsedAck`
   * forces one full Attach — or an explicit detach/attach/reattach
   * supersedes the stream. While set, no Attach is issued, so a stalled
   * renderer cannot turn overflow into a reconnect/replay loop.
   */
  resetPending: boolean
}

// Safety valves against a renderer that never acks. The byte bound is the
// real one (a stalled port otherwise retains every posted byte); the count
// bound stops a flood of tiny frames. Either overflow enters the same
// drop-until-drained state above instead of growing forever.
const MAX_PENDING_DELIVERIES = 8192
export const MAX_OUTSTANDING_BYTES = 4 * 1024 * 1024

function isSafeOffset(v: unknown): v is number {
  return typeof v === 'number' && Number.isSafeInteger(v) && v >= 0
}

/** Epochs stay decimal strings (they can exceed JS's safe-integer range). */
function isEpoch(v: unknown): v is string {
  return typeof v === 'string' && v.length > 0 && /^[0-9]+$/.test(v)
}

export class Router {
  private readonly ports = new Map<string, PortLike>()
  private readonly piPorts = new Map<string, PortLike>()
  // Per-session cursors, consulted ONLY by reattachAll() — whose terminals
  // are ALIVE and already hold their history, so they want just the missing
  // tail. A fresh mount (attach()) sends `{epoch:'0'}` instead: its new
  // xterm is empty and must take the full replay anyway, but the opt-in key
  // still buys the announcement that establishes the cursor for the next
  // reconnect. Cursors are removed on detach().
  private readonly cursors = new Map<string, Cursor>()
  private nextDeliveryId = 1
  // Latched on the first lifecycle reset until the next `open`: one dropped
  // Attach/Detach resets the connection at most once per outage, so a
  // saturated socket cannot turn lifecycle recovery into a reset loop.
  // The `open` path's re-Attach/re-watch on the fresh socket is the retry.
  private resetLatched = false

  constructor(private readonly conn: ConnLike, private readonly opts: RouterOptions = {}) {
    this.conn.on('frame', (f) => {
      if (f.type === 'control' && (f.msg.kind === 'PiEvent' || f.msg.kind === 'PiBridgeStatus')) {
        const piPort = this.piPorts.get(f.msg.name)
        if (piPort) {
          try {
            piPort.postMessage({ msg: f.msg })
          } catch (err) {
            // A dead semantic port must not kill the shared connection:
            // release just this pane's subscription.
            console.warn(`amber: dropping Pi port for ${f.msg.name} after post failure:`, err)
            this.closePi(f.msg.name)
          }
        }
        return
      }
      if (f.type === 'control' && f.msg.kind === 'AttachBacklog') {
        const { name, epoch, end_offset, full } = f.msg
        if (!this.ports.has(name)) return
        const cursor = this.cursorFor(name)
        // An overflowed stream drops everything until it drains and its
        // forced full Attach supersedes it; a racing announcement from
        // the old generation must not re-arm replay tracking.
        if (cursor.resetPending) return
        if (isEpoch(epoch) && isSafeOffset(end_offset)) {
          cursor.announcedEpoch = epoch
          cursor.announcedEnd = end_offset
          cursor.streamEnd = end_offset
          cursor.pendingKind = full ? 'full' : 'delta'
        } else {
          // Unsafe JS offset / malformed epoch: never claim it. The frame
          // that follows still renders (as a full reset), but nothing from
          // this announcement can be committed, so the next attach falls
          // back to `{epoch:'0'}` — a full replay.
          cursor.announcedEpoch = null
          cursor.announcedEnd = null
          cursor.streamEnd = null
          cursor.pendingKind = 'full'
        }
        // Deliberately NOT committed here: `end_offset` is only a claim
        // about the next Data frame. It becomes the watermark when the
        // renderer acks that frame as parsed.
        return
      }
      if (f.type === 'data') {
        const port = this.ports.get(f.session)
        if (!port) return
        const cursor = this.cursorFor(f.session)
        // Overflowed stream: drop the frame WITHOUT posting it, counting
        // it into `streamEnd`, or committing anything for it. The posted
        // prefix still drains by ack; recovery is the forced full Attach
        // in `onParsedAck` (or an explicit detach/attach/reattach).
        if (cursor.resetPending) {
          cursor.pendingKind = null
          return
        }
        const pending = cursor.pendingKind
        cursor.pendingKind = null
        // Reserve the delivery's bytes against the session budget BEFORE
        // posting. A single frame on an empty budget is always posted —
        // a legal full replay must fit — but nothing queues behind a
        // renderer that never acks.
        if (this.wouldOverflow(cursor, f.bytes.length)) {
          this.enterOverflow(cursor)
          return
        }
        if (pending === 'awaiting-ack') {
          // Old daemon: no announcement exists on its wire, so this Data IS
          // the legacy replay. Tag it so the renderer resets — and drop any
          // committed watermark, which nothing on that wire maintains.
          cursor.committedEpoch = null
          cursor.committedOffset = 0
          cursor.announcedEpoch = null
          cursor.announcedEnd = null
          cursor.streamEnd = null
          const delivery = this.tagDelivery(cursor, null, null, f.bytes.length)
          this.postDelivery(f.session, port, { data: f.bytes, backlog: true, generation: delivery.generation, deliveryId: delivery.id })
          return
        }
        if (pending !== null) {
          // Ack'd replay: 'full' resets the terminal first; 'delta' appends
          // to what the surviving terminal already shows. Either way the
          // delivery commits `announcedEnd` only once parsed — the frame's
          // own length is never counted (a full replay carries the
          // administrative mode preamble, and a ring snapshot starts at an
          // evicted offset, not at 0).
          const delivery = this.tagDelivery(cursor, cursor.announcedEnd, cursor.announcedEpoch, f.bytes.length)
          this.postDelivery(
            f.session,
            port,
            pending === 'full'
              ? { data: f.bytes, backlog: true, generation: delivery.generation, deliveryId: delivery.id }
              : { data: f.bytes, generation: delivery.generation, deliveryId: delivery.id },
          )
          return
        }
        // Live output after the replay. Its exclusive end continues from
        // the announced stream position; it commits only on ack.
        let endOffset: number | null = null
        if (cursor.streamEnd !== null) {
          endOffset = cursor.streamEnd + f.bytes.length
          cursor.streamEnd = endOffset
        }
        const delivery = this.tagDelivery(cursor, endOffset, endOffset !== null ? cursor.announcedEpoch : null, f.bytes.length)
        this.postDelivery(f.session, port, { data: f.bytes, generation: delivery.generation, deliveryId: delivery.id })
      }
    })
    this.conn.on('open', () => {
      this.resetLatched = false
      if (this.piPorts.size === 0) return
      this.dispatch({ type: 'control', msg: { kind: 'WatchPiEvents', version: 1 } }, true)
      for (const session of this.piPorts.keys()) this.requestPiSnapshot(session)
    })
  }

  /**
   * Send one frame, handling an explicit refusal (`false` from
   * Connection.send, or a throw from a legacy/foreign conn) instead of
   * silently losing it. A refused frame is NEVER replayed from here:
   * input/paste and Pi commands are dropped (the refusal is reported so
   * the loss is visible and the user can retype), while a dropped
   * LIFECYCLE frame (Attach/Detach/Watch/snapshot request) would wedge
   * its pane forever — nothing else re-issues it on a live-but-saturated
   * socket — so it triggers one bounded connection reset; the existing
   * `open` path (reattachAll / Pi re-watch) re-issues it on the fresh
   * socket. `undefined` (legacy void senders) is not a refusal.
   */
  private dispatch(frame: Frame, lifecycle = false): void {
    let accepted: boolean | void
    try {
      accepted = this.conn.send(frame)
    } catch (err) {
      console.warn('amber: connection send threw; treating frame as refused:', err)
      accepted = false
    }
    if (accepted !== false) return
    this.notifyRefused(sendRefusalOrigin(frame))
    if (lifecycle) this.resetOnce()
  }

  private notifyRefused(origin: string): void {
    try {
      this.opts.onSendRefused?.(origin)
    } catch (err) {
      console.warn(`amber: send-refusal callback for ${origin} failed:`, err)
    }
  }

  private resetOnce(): void {
    if (this.resetLatched) return
    this.resetLatched = true
    try {
      this.conn.reset?.()
    } catch (err) {
      console.warn('amber: connection reset after dropped lifecycle frame failed:', err)
    }
  }

  private cursorFor(session: string): Cursor {
    let cursor = this.cursors.get(session)
    if (!cursor) {
      cursor = {
        generation: 0,
        committedEpoch: null,
        committedOffset: 0,
        announcedEpoch: null,
        announcedEnd: null,
        streamEnd: null,
        pendingKind: null,
        deliveries: [],
        outstandingBytes: 0,
        resetPending: false,
      }
      this.cursors.set(session, cursor)
    }
    return cursor
  }

  private tagDelivery(cursor: Cursor, endOffset: number | null, epoch: string | null, bytes: number): PendingDelivery {
    const delivery: PendingDelivery = {
      id: this.nextDeliveryId++,
      generation: cursor.generation,
      endOffset,
      epoch,
      acked: false,
      bytes,
    }
    cursor.deliveries.push(delivery)
    cursor.outstandingBytes += bytes
    return delivery
  }

  /**
   * Would posting `bytes` more exceed this session's unacked budget? The
   * first delivery on an empty budget always fits the byte bound (one
   * legal frame, e.g. a full replay, must be postable); the delivery
   * COUNT bound has no such allowance.
   */
  private wouldOverflow(cursor: Cursor, bytes: number): boolean {
    if (cursor.deliveries.length >= MAX_PENDING_DELIVERIES) return true
    return cursor.outstandingBytes > 0 && cursor.outstandingBytes + bytes > MAX_OUTSTANDING_BYTES
  }

  /**
   * Enter the overflow state for one stream: drop everything further
   * until the already-posted prefix drains by ack (then one forced full
   * Attach resets it) or an explicit detach/attach/reattach supersedes
   * it. Stream-end tracking is voided so no later ack can commit over
   * the dropped gap; the committed watermark itself is left untouched
   * until that full Attach clears it. Other sessions are unaffected.
   */
  private enterOverflow(cursor: Cursor): void {
    cursor.resetPending = true
    cursor.streamEnd = null
    cursor.announcedEpoch = null
    cursor.announcedEnd = null
    cursor.pendingKind = null
  }

  /**
   * Post one delivery, releasing the whole stream on failure: a throwing
   * port is dead, so detach (credits released with the cursor, daemon
   * told) instead of letting the exception kill the shared connection
   * or retrying into a loop. Recovery is the next explicit attach.
   */
  private postDelivery(session: string, port: PortLike, message: unknown): void {
    try {
      port.postMessage(message)
    } catch (err) {
      console.warn(`amber: dropping terminal stream for ${session} after post failure:`, err)
      this.detach(session)
    }
  }

  /**
   * Advance the committed watermark over the contiguous acked prefix.
   * Stale generations, unknown ids and non-`parsed` messages are ignored:
   * they cannot prove the current terminal parsed anything.
   */
  private onParsedAck(session: string, generation: number, deliveryId: number): void {
    const cursor = this.cursors.get(session)
    if (!cursor || generation !== cursor.generation) return
    const delivery = cursor.deliveries.find((d) => d.id === deliveryId)
    if (!delivery || delivery.generation !== generation) return
    delivery.acked = true
    while (cursor.deliveries[0]?.acked) {
      const head = cursor.deliveries.shift() as PendingDelivery
      cursor.outstandingBytes -= head.bytes
      if (head.endOffset !== null && head.epoch !== null) {
        cursor.committedEpoch = head.epoch
        cursor.committedOffset = head.endOffset
      }
    }
    // Drained: an overflowed stream now takes its ONE forced full Attach
    // (clean reset via the daemon's tagged full replay). Until this
    // point nothing was re-attached, so a permanently stalled renderer
    // causes drops, not a replay/disconnect loop.
    if (cursor.resetPending && cursor.deliveries.length === 0) {
      this.sendAttach(session, { fresh: true })
    }
  }

  attach(session: string, port: PortLike): void {
    this.closePi(session)
    // Every re-acquire (client relaunch, workspace switch) brokers a NEW
    // MessageChannelMain, so overwriting the entry without closing the old port
    // leaked one per re-acquire. The superseded port has no reader left — the
    // renderer already dropped its end.
    const superseded = this.ports.get(session)
    if (superseded) this.closeQuietly(session, superseded)
    this.ports.set(session, port)
    port.on('message', (e) => {
      // A superseded port must never inject input or acknowledgements
      // into the stream that replaced it (queued messages can race the
      // replacement). Only the port currently registered for the session
      // may speak for it.
      if (this.ports.get(session) !== port) return
      const msg = e.data as Outbound | null
      if (!msg || typeof msg !== 'object') return
      if ('data' in msg) {
        if (msg.data instanceof Uint8Array) {
          this.dispatch({ type: 'data', session, bytes: msg.data })
        }
      } else if ('resize' in msg) {
        this.dispatch({ type: 'control', msg: { kind: 'Resize', name: session, cols: msg.resize.cols, rows: msg.resize.rows } })
      } else if ('parsed' in msg) {
        if (
          msg.parsed === true
          && isSafeOffset(msg.generation)
          && typeof msg.deliveryId === 'number'
          && Number.isSafeInteger(msg.deliveryId)
        ) {
          this.onParsedAck(session, msg.generation, msg.deliveryId)
        }
      }
    })
    port.start()
    // A new port always means a NEW terminal: main mints one MessageChannel per
    // `openPane`, and the renderer only asks for one when it mounts a Pane
    // ([session] effect) or its client process was replaced (portEpoch) — never
    // for a terminal that is still holding its history. So this attach must
    // present NO watermark. Reusing one handed a cold xterm a delta starting at
    // an arbitrary byte of someone else's stream: the pane lost every line the
    // user could see, and (worse) it never received the live application's
    // mode enables — a full-screen TUI's alt-screen/mouse sequences are written
    // once, at startup, and are long evicted from the capped ring. The result
    // was a corrupted-looking pane whose wheel no longer reached the app.
    this.sendAttach(session, { fresh: true })
  }

  attachPi(session: string, port: PortLike): void {
    // Mode replacement is exclusive: release any PTY subscription before the
    // semantic view becomes active, so a GUI pane never drives hidden terminal
    // replay or resize work.
    this.detach(session)
    const supersededPi = this.piPorts.get(session)
    if (supersededPi) this.closeQuietly(session, supersededPi)
    this.piPorts.set(session, port)
    port.on('message', (e) => {
      if (this.piPorts.get(session) !== port) return
      const msg = e.data as PiOutbound
      if (msg?.command) {
        this.dispatch({ type: 'control', msg: { kind: 'PiBridgeCommand', name: session, command: msg.command } })
      }
    })
    port.start()
    this.dispatch({ type: 'control', msg: { kind: 'WatchPiEvents', version: 1 } }, true)
    this.requestPiSnapshot(session)
  }

  closePi(session: string): void {
    const port = this.piPorts.get(session)
    if (!port) return
    this.piPorts.delete(session)
    this.closeQuietly(session, port)
  }

  private closeQuietly(session: string, port: PortLike): void {
    try {
      port.close()
    } catch (err) {
      console.warn(`amber: closing port for ${session} failed:`, err)
    }
  }

  private requestPiSnapshot(session: string): void {
    // Lifecycle: re-issued on every `open`, so a reset recovers it — and a
    // snapshot dropped on a saturated socket must not strand the Pi pane
    // waiting for a reply that will never come.
    this.dispatch({
      type: 'control',
      msg: { kind: 'PiBridgeCommand', name: session, command: { kind: 'Snapshot' } },
    }, true)
  }

  reattachAll(): void {
    // The terminals this re-Attaches are ALIVE: the connection dropped, not the
    // panes, so each one still holds its history and its modes and wants only
    // the missing tail.
    for (const [session] of this.ports) this.sendAttach(session, { fresh: false })
  }

  /**
   * Attach, choosing the replay the peer's terminal actually needs.
   *
   * `fresh` (a new terminal) sends `{epoch:'0'}` — "new-style client, no
   * watermark yet", which the daemon answers with the FULL scrollback plus, for
   * a full-screen application, its live mode preamble (`amber_core::modes`).
   * The stored cursor is deliberately NOT consulted: it describes bytes a
   * terminal that no longer exists had already rendered.
   *
   * A re-attach of a surviving terminal presents the COMMITTED watermark
   * (bytes the renderer acknowledged as parsed) when we have one and every
   * delivered frame has been acknowledged. If any delivery is still
   * unacknowledged, the applied prefix is uncertain — the renderer may be
   * mid-parse — so the old generation is invalidated and `{epoch:'0'}`
   * forces a controlled full reset instead of risking a duplicated or
   * skipped prefix. With no committed watermark yet it likewise sends
   * `{epoch:'0'}` — which still opts the connection into the
   * `AttachBacklog` ack so later reconnects can use a delta.
   *
   * Either way the `resume` KEY is present: that is the opt-in for the ack, and
   * the daemon now answers an opt-in attach with exactly one replay frame even
   * when it is empty, so the `awaiting-ack` arm is always consumed by the
   * replay itself.
   */
  private sendAttach(session: string, opts: { fresh: boolean }): void {
    const cursor = this.cursorFor(session)
    // An overflowed stream always re-attaches FULL: bytes were dropped
    // past the committed prefix, so no delta may be claimed over them.
    const forceFull = opts.fresh || cursor.resetPending
    const uncertain = forceFull || cursor.deliveries.some((d) => !d.acked)
    cursor.generation += 1
    // The previous generation can no longer be acknowledged meaningfully:
    // its deliveries are dropped (every outstanding byte credit is
    // released with them), and any late ack for them is stale.
    cursor.deliveries = []
    cursor.outstandingBytes = 0
    cursor.resetPending = false
    cursor.announcedEpoch = null
    cursor.announcedEnd = null
    cursor.streamEnd = null
    if (forceFull) {
      cursor.committedEpoch = null
      cursor.committedOffset = 0
    }
    const resume: Watermark = !uncertain && cursor.committedEpoch !== null
      ? { epoch: cursor.committedEpoch, offset: cursor.committedOffset }
      : { epoch: '0', offset: 0 }
    cursor.pendingKind = 'awaiting-ack'
    this.dispatch({
      type: 'control',
      msg: { kind: 'Attach', name: session, resume },
    }, true)
  }

  /**
   * Drop a pane: close its port, forget it, and release the daemon-side
   * subscription.
   *
   * This had no callers, which cost three ways in a process designed to outlive
   * every pane: the map grew unboundedly (session names are minted fresh and
   * never reused), each entry pinned a live `MessagePortMain`, and
   * `reattachAll()` re-`Attach`ed long-dead names on every reconnect — each one
   * drawing a daemon `Error: no such session` into the app's red error banner.
   * It also left the daemon streaming a closed pane's output into nothing.
   */
  detach(session: string): void {
    // Stale cursors never survive disposal, even for a portless name.
    // Deleting the cursor releases every outstanding byte credit with
    // it — nothing remains accountable to the dead port.
    this.cursors.delete(session)
    const port = this.ports.get(session)
    if (!port) return // unknown/already detached: no port to close, nothing to tell the daemon
    this.ports.delete(session)
    this.closeQuietly(session, port)
    this.dispatch({ type: 'control', msg: { kind: 'Detach', name: session } }, true)
  }

  /** Release renderer views when the resident browser host hides its UI. */
  detachAll(): void {
    for (const session of [...this.ports.keys()]) this.detach(session)
    for (const session of [...this.piPorts.keys()]) this.closePi(session)
  }

  /** Live pane count. Daemon-state-free observable for the leak regression test. */
  attachedCount(): number {
    return this.ports.size
  }

  attachedPiCount(): number {
    return this.piPorts.size
  }

  /** Unacked posted bytes held for a session (0 for unknown/detached). */
  outstandingBytes(session: string): number {
    return this.cursors.get(session)?.outstandingBytes ?? 0
  }
}
