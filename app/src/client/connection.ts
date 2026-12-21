import net from 'node:net'
import { encode, Decoder, type Frame } from '../shared/proto'

export type ConnectionEpoch = number
type FrameCb = (f: Frame, epoch: ConnectionEpoch) => void
type VoidCb = (epoch: ConnectionEpoch) => void

/**
 * Byte bound on data buffered for this socket (user-space `writableLength`
 * once the kernel buffer is full). Past it, `send` drops the frame instead
 * of growing the queue without limit behind a stalled daemon reader: a
 * dropped input frame is lost visibly (never replayed), and control frames
 * are re-issued on the next `open`. One frame on an EMPTY queue is always
 * attempted, however large, so a legal single frame can never be made
 * unsendable by the bound itself.
 */
export const MAX_SOCKET_WRITABLE_BYTES = 4 * 1024 * 1024

/**
 * The origin a refused send is reported under: the session a frame belongs
 * to (data routing, or a named control message), `Rename`'s source, or the
 * shared `'control'` bucket for connection-wide frames. Derived only from
 * routing fields — never from payload bytes, so a refusal report can never
 * leak terminal input/output content.
 */
export function sendRefusalOrigin(frame: Frame): string {
  if (frame.type === 'data' || frame.type === 'backlog') return sanitizeOrigin(frame.session)
  const msg = frame.msg
  if ('name' in msg && typeof msg.name === 'string') return sanitizeOrigin(msg.name)
  if (msg.kind === 'Rename') return sanitizeOrigin(msg.from)
  return 'control'
}

function sanitizeOrigin(raw: string): string {
  const spaced = [...raw].map((ch) => {
    const code = ch.codePointAt(0) ?? 0
    return code <= 31 || code === 127 ? ' ' : ch
  }).join('')
  const cleaned = spaced.replace(/\s+/g, ' ').trim().slice(0, 128)
  return cleaned.length > 0 ? cleaned : 'control'
}

export type SendRefusalSink = (message: string) => void

/**
 * Rate-bounded sink for send-refusal reports. The first refusal per origin
 * posts immediately; repeats inside the window are counted and folded into
 * the next posted message, so a saturated socket cannot spam the renderer
 * (one Error per keystroke) while the loss stays visible. A throwing sink
 * (e.g. a disentangled control port) is swallowed — reporting a refusal
 * must never kill the caller that hit it.
 */
export class SendRefusalNotifier {
  private readonly lastPostedAt = new Map<string, number>()
  private readonly suppressed = new Map<string, number>()

  constructor(
    private readonly sink: SendRefusalSink,
    private readonly opts: { windowMs?: number; now?: () => number } = {},
  ) {}

  notify(origin: string): void {
    const now = (this.opts.now ?? Date.now)()
    const windowMs = this.opts.windowMs ?? 5000
    const last = this.lastPostedAt.get(origin)
    if (last !== undefined && now - last < windowMs) {
      this.suppressed.set(origin, (this.suppressed.get(origin) ?? 0) + 1)
      return
    }
    const dropped = this.suppressed.get(origin) ?? 0
    this.suppressed.set(origin, 0)
    this.lastPostedAt.set(origin, now)
    // The message must not END with the origin: the renderer matches daemon
    // dump errors by name suffix (dumps.ts `matchDumpError`), and a refusal
    // report must never be swallowed as one. It also carries no payload.
    const suffix = dropped > 0 ? ` (+${dropped} more dropped)` : ''
    const message =
      `amber: message for ${origin} was not sent (daemon connection unavailable or saturated); ` +
      `dropped, not queued or replayed${suffix} — your input was not delivered`
    try {
      this.sink(message)
    } catch (err) {
      console.warn('amber: failed to report dropped send:', err)
    }
  }
}

export class Connection {
  private socket: net.Socket | null = null
  private decoder = new Decoder()
  private frameCbs: FrameCb[] = []
  private openCbs: VoidCb[] = []
  private closeCbs: VoidCb[] = []
  private closed = false
  private attempt = 0
  private epoch = 0
  private overflowWarned = false

  constructor(private readonly path: string) {}

  on(event: 'frame', cb: FrameCb): void
  on(event: 'open', cb: VoidCb): void
  on(event: 'close', cb: VoidCb): void
  on(event: 'frame' | 'open' | 'close', cb: FrameCb | VoidCb): void {
    if (event === 'frame') this.frameCbs.push(cb as FrameCb)
    else if (event === 'open') this.openCbs.push(cb as VoidCb)
    else this.closeCbs.push(cb as VoidCb)
  }

  connect(): void {
    if (this.closed) return
    this.decoder = new Decoder()
    this.overflowWarned = false
    const socket = net.createConnection({ path: this.path })
    const epoch = ++this.epoch
    this.socket = socket
    const current = (): boolean => !this.closed && this.socket === socket
    socket.on('connect', () => {
      if (!current()) return
      this.attempt = 0; for (const cb of this.openCbs) cb(epoch)
    })
    socket.on('data', (chunk: Buffer) => {
      if (!current()) return
      // Decoder.next() throws on an oversized frame or an unknown tag. An
      // uncaught throw here would kill the whole utilityProcess (control + every
      // pane share this socket). Instead, drop the poisoned connection: destroy
      // the socket so the 'close' handler reconnects with a fresh Decoder.
      try {
        this.decoder.feed(new Uint8Array(chunk))
        for (let f = this.decoder.next(); f; f = this.decoder.next()) for (const cb of this.frameCbs) cb(f, epoch)
      } catch (err) {
        console.warn('amber: dropping connection after frame decode error:', err)
        socket.destroy()
      }
    })
    socket.on('close', () => {
      if (!current()) return
      this.socket = null
      for (const cb of this.closeCbs) cb(epoch)
      this.scheduleReconnect(epoch)
    })
    socket.on('error', (err) => { if (current()) console.warn('amber: socket error:', err) /* 'close' follows */ })
  }

  private scheduleReconnect(epoch: ConnectionEpoch): void {
    if (this.closed) return
    const delay = Math.min(2000, 100 * 2 ** this.attempt)
    this.attempt += 1
    setTimeout(() => { if (!this.closed && this.epoch === epoch) this.connect() }, delay)
  }

  /**
   * Queue `frame` for the daemon, bounded by `MAX_SOCKET_WRITABLE_BYTES`.
   * Returns false when the frame was NOT queued — no socket, an
   * unencodable frame, a synchronous write failure (the socket is then
   * destroyed so `close` reconnects), or a full write queue. Dropped
   * frames are never replayed by this layer.
   */
  send(frame: Frame): boolean {
    const socket = this.socket
    if (!socket) return false
    let bytes: Uint8Array
    try {
      bytes = encode(frame)
    } catch (err) {
      console.warn('amber: dropping unencodable frame:', err)
      return false
    }
    if (socket.writableLength > 0 && socket.writableLength + bytes.length > MAX_SOCKET_WRITABLE_BYTES) {
      if (!this.overflowWarned) {
        this.overflowWarned = true
        console.warn(
          `amber: dropping frame of ${bytes.length} bytes: socket queue holds ${socket.writableLength} ` +
          `of at most ${MAX_SOCKET_WRITABLE_BYTES} queued bytes`,
        )
      }
      return false
    }
    try {
      socket.write(bytes)
    } catch (err) {
      console.warn('amber: dropping connection after socket write failure:', err)
      socket.destroy()
      return false
    }
    if (socket.writableLength < MAX_SOCKET_WRITABLE_BYTES) this.overflowWarned = false
    return true
  }

  /**
   * Destroy the current socket so the `close` handler reconnects (and the
   * caller's `open` path re-issues lifecycle state). Bounded by the socket
   * epoch: with no live socket this is a no-op — a reconnect is already
   * pending or `connect()` was never called — so repeated resets cannot
   * spin. Queued-but-unsent frames on the destroyed socket are discarded,
   * never replayed; callers must only reset when a dropped frame is
   * recoverable that way (e.g. a lifecycle control the reattach re-issues).
   */
  reset(): void {
    this.socket?.destroy()
  }

  /** Bytes currently buffered for this socket (0 once drained/disconnected). */
  queuedBytes(): number {
    return this.socket?.writableLength ?? 0
  }

  close(): void { this.closed = true; const socket = this.socket; this.socket = null; socket?.destroy() }
}
