// Isolated scrollback dumps: one dedicated daemon socket per dump request.
//
// The shared control connection correlates replies by session NAME only, so a
// reply that arrives late (after the renderer timed the request out and a new
// pane reused the name) is indistinguishable from the new request's reply.
// A dedicated socket per request removes the ambiguity at the transport: the
// client utility process sends `DumpBacklog` on a fresh socket, forwards the
// matching `backlog` frame to the renderer tagged with the request id, then
// destroys the socket. Timeout or renderer cancel destroys it too, so a late
// daemon reply has nowhere to land. At most two dumps run at once (the
// renderer window is also two); a third request fails immediately as a tagged
// Error instead of queueing or opening a third socket. No automatic retry.

import net from 'node:net'
import { encode, Decoder } from '../shared/proto'

/** The renderer's control port, structurally: replies ride the same hop as shared-connection frames. */
export interface DumpReplySink {
  postMessage: (message: unknown) => void
}

interface PendingDump {
  requestId: number
  name: string
  socket: net.Socket
  timer: ReturnType<typeof setTimeout>
  settled: boolean
}

export class IsolatedDumpClient {
  private readonly pending = new Map<number, PendingDump>()
  private readonly maxConcurrent: number
  private readonly timeoutMs: number

  private readonly createSocket: (path: string) => net.Socket

  constructor(
    private readonly socketPath: string,
    private readonly sink: () => DumpReplySink | null,
    options: { maxConcurrent?: number; timeoutMs?: number; createSocket?: (path: string) => net.Socket } = {},
  ) {
    // Hard cap mirrors the renderer's two-wide capture window; a caller
    // asking for more never raises it.
    this.maxConcurrent = Math.max(1, Math.min(2, Math.floor(options.maxConcurrent ?? 2) || 2))
    this.timeoutMs = options.timeoutMs ?? 10_000
    // Seam for tests (in-memory sockets); production dials the daemon socket.
    // A write before 'connect' is buffered by net and flushed on connect.
    this.createSocket = options.createSocket ?? ((path) => net.createConnection({ path }))
  }

  /** Dumps currently holding a socket. Exposed for tests/diagnostics. */
  get activeCount(): number {
    return this.pending.size
  }

  request(requestId: number, name: string): void {
    if (!Number.isSafeInteger(requestId) || requestId <= 0 || typeof name !== 'string' || name.length === 0) return
    // Reissuing an id retires its previous socket silently: that request can
    // never post a reply, exactly like a cancelled one.
    const previous = this.pending.get(requestId)
    if (previous) this.finish(previous, null)
    if (this.pending.size >= this.maxConcurrent) {
      this.post({ frame: { type: 'control', msg: { kind: 'Error', msg: `dump busy: ${name}`, requestId } } })
      return
    }

    let socket: net.Socket
    try {
      socket = this.createSocket(this.socketPath)
    } catch {
      this.post({ frame: { type: 'control', msg: { kind: 'Error', msg: `dump connect failed: ${name}`, requestId } } })
      return
    }
    const entry: PendingDump = {
      requestId,
      name,
      socket,
      settled: false,
      timer: setTimeout(() => this.fail(entry, `dump timed out: ${name}`), this.timeoutMs),
    }
    this.pending.set(requestId, entry)
    const decoder = new Decoder()
    socket.on('data', (chunk: Buffer) => {
      if (entry.settled) return
      try {
        decoder.feed(new Uint8Array(chunk))
        for (let f = decoder.next(); f; f = decoder.next()) {
          if (entry.settled) return
          if (f.type === 'backlog') {
            // Strict correlation: only this session's reply on this socket
            // settles the request. Anything else is ignored, never forwarded.
            if (f.session === name) {
              this.finish(entry, { frame: { type: 'control', msg: { kind: 'Backlog', name, data: f.bytes, requestId } } })
              return
            }
          } else if (f.type === 'control' && f.msg.kind === 'Error') {
            // Legacy daemon error contract, verbatim (e.g. "no such session: X").
            this.finish(entry, { frame: { type: 'control', msg: { kind: 'Error', msg: f.msg.msg, requestId } } })
            return
          }
          // Any other frame on a dump socket is not a dump reply: ignore it.
        }
      } catch {
        this.fail(entry, `dump decode failed: ${name}`)
      }
    })
    // 'close' always follows 'error'; settle there so no path posts twice.
    socket.on('error', () => {})
    socket.on('close', () => this.fail(entry, `dump connection closed: ${name}`))
    try {
      socket.write(encode({ type: 'control', msg: { kind: 'DumpBacklog', name } }))
    } catch {
      this.fail(entry, `dump connect failed: ${name}`)
    }
  }

  /** Renderer cancelled (timeout/abort already settled it renderer-side): destroy the socket, post nothing. */
  cancel(requestId: number): void {
    const entry = this.pending.get(requestId)
    if (entry) this.finish(entry, null)
  }

  /** Destroy every pending dump socket without posting. */
  closeAll(): void {
    for (const entry of [...this.pending.values()]) this.finish(entry, null)
  }

  private fail(entry: PendingDump, msg: string): void {
    this.finish(entry, { frame: { type: 'control', msg: { kind: 'Error', msg, requestId: entry.requestId } } })
  }

  private finish(entry: PendingDump, message: unknown): void {
    if (entry.settled) return
    entry.settled = true
    clearTimeout(entry.timer)
    if (this.pending.get(entry.requestId) === entry) this.pending.delete(entry.requestId)
    entry.socket.destroy()
    if (message !== null) this.post(message)
  }

  private post(message: unknown): void {
    try {
      this.sink()?.postMessage(message)
    } catch {
      // Renderer already gone; the socket is destroyed either way.
    }
  }
}
