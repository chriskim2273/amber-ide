import { describe, it, expect } from 'vitest'
import { Router, MAX_OUTSTANDING_BYTES, type PortLike } from './router'
import type { Frame } from '../shared/proto'

class FakeConn {
  sent: Frame[] = []
  private frameCb: ((f: Frame) => void) | null = null
  private openCb: (() => void) | null = null
  send(f: Frame): void { this.sent.push(f) }
  on(e: 'frame' | 'open', cb: ((f: Frame) => void) | (() => void)): void {
    if (e === 'frame') this.frameCb = cb as (f: Frame) => void
    else this.openCb = cb as () => void
  }
  emit(f: Frame): void { this.frameCb?.(f) }
  emitOpen(): void { this.openCb?.() }
}

function announce(conn: FakeConn, name: string, epoch: string, endOffset: number, full: boolean): void {
  conn.emit({ type: 'control', msg: { kind: 'AttachBacklog', name, epoch, end_offset: endOffset, full } })
}

function lastResume(conn: FakeConn): { epoch: string; offset: number } | undefined {
  for (let i = conn.sent.length - 1; i >= 0; i--) {
    const f = conn.sent[i] as { type: string; msg?: { kind: string; resume?: { epoch: string; offset: number } } }
    if (f.type === 'control' && f.msg?.kind === 'Attach') return f.msg.resume
  }
  return undefined
}

function ack(port: FakePort, generation: number, deliveryId: number): void {
  port.fromRenderer({ generation, deliveryId, parsed: true })
}

function attachCount(conn: FakeConn, name?: string): number {
  return conn.sent.filter((f) => f.type === 'control' && f.msg.kind === 'Attach'
    && (name === undefined || (f.msg as { name?: string }).name === name)).length
}

function lastResumeFor(conn: FakeConn, name: string): { epoch: string; offset: number } | undefined {
  for (let i = conn.sent.length - 1; i >= 0; i--) {
    const f = conn.sent[i] as { type: string; msg?: { kind: string; name?: string; resume?: { epoch: string; offset: number } } }
    if (f.type === 'control' && f.msg?.kind === 'Attach' && f.msg?.name === name) return f.msg.resume
  }
  return undefined
}

/**
 * A conn whose send behaviour is configurable: explicit `false` refusal,
 * explicit `true` accept, legacy void (undefined), or a throw. `reset`
 * counts calls so lifecycle-reset bounding is observable.
 */
class ConfigurableConn {
  sent: Frame[] = []
  resets = 0
  mode: 'false' | 'true' | 'void' | 'throw' = 'false'
  private frameCb: ((f: Frame) => void) | null = null
  private openCb: (() => void) | null = null
  send(f: Frame): boolean | void {
    this.sent.push(f)
    if (this.mode === 'throw') throw new Error('send exploded')
    if (this.mode === 'false') return false
    if (this.mode === 'true') return true
    return undefined
  }
  reset(): void { this.resets += 1 }
  on(e: 'frame' | 'open', cb: ((f: Frame) => void) | (() => void)): void {
    if (e === 'frame') this.frameCb = cb as (f: Frame) => void
    else this.openCb = cb as () => void
  }
  emit(f: Frame): void { this.frameCb?.(f) }
  emitOpen(): void { this.openCb?.() }
}

class FakePort implements PortLike {
  posted: unknown[] = []
  closed = false
  private cb: ((e: { data: unknown }) => void) | null = null
  postMessage(m: unknown): void { this.posted.push(m) }
  on(_e: 'message', cb: (e: { data: unknown }) => void): void { this.cb = cb }
  start(): void {}
  close(): void { this.closed = true }
  fromRenderer(data: unknown): void { this.cb?.({ data }) }
}

describe('Router', () => {
  it('sends Attach and routes that session\'s data to its port only', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const portA = new FakePort()
    const portB = new FakePort()
    router.attach('sA', portA)
    router.attach('sB', portB)

    expect(conn.sent.filter((f) => f.type === 'control' && f.msg.kind === 'Attach')).toHaveLength(2)

    conn.emit({ type: 'data', session: 'sA', bytes: new Uint8Array([1, 2, 3]) })
    // First frame after an Attach is the daemon's scrollback replay, so it
    // carries the backlog tag (see the dedicated tests below).
    expect(portA.posted).toEqual([{ data: new Uint8Array([1, 2, 3]), backlog: true, generation: 1, deliveryId: 1 }])
    expect(portB.posted).toEqual([])
  })

  it('forwards renderer keystrokes and resize as frames', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    conn.sent.length = 0

    port.fromRenderer({ data: new Uint8Array([97, 98]) })
    port.fromRenderer({ resize: { cols: 100, rows: 40 } })

    expect(conn.sent).toEqual([
      { type: 'data', session: 's', bytes: new Uint8Array([97, 98]) },
      { type: 'control', msg: { kind: 'Resize', name: 's', cols: 100, rows: 40 } },
    ])
  })

  it('reattachAll re-sends Attach for every attached session', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    router.attach('sA', new FakePort())
    router.attach('sB', new FakePort())
    conn.sent.length = 0
    router.reattachAll()
    const attaches = conn.sent.filter((f) => f.type === 'control' && f.msg.kind === 'Attach')
    expect(attaches).toHaveLength(2)
  })

  it('detach drops the session, closes its port and tells the daemon', () => {
    // `detach()` had NO callers, so every session ever opened stayed in the map
    // with a live MessagePortMain — an unbounded leak in a process that is meant
    // to outlive every pane.
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    conn.sent.length = 0

    router.detach('s')

    expect(port.closed).toBe(true)
    expect(conn.sent).toEqual([{ type: 'control', msg: { kind: 'Detach', name: 's' } }])
    expect(router.attachedCount()).toBe(0)
    // Data for a detached session must go nowhere, not to a dead port.
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    expect(port.posted).toEqual([])
  })

  it('detachAll also closes semantic panes when the resident UI is hidden', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attachPi('pi-hidden', port)
    router.detachAll()
    expect(port.closed).toBe(true)
    expect(router.attachedPiCount()).toBe(0)
  })

  it('detachAll drains every pane subscription while leaving the control client usable', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const a = new FakePort(); const b = new FakePort()
    router.attach('a', a); router.attach('b', b); conn.sent.length = 0
    router.detachAll()
    expect(a.closed).toBe(true); expect(b.closed).toBe(true)
    expect(conn.sent).toEqual([
      { type: 'control', msg: { kind: 'Detach', name: 'a' } },
      { type: 'control', msg: { kind: 'Detach', name: 'b' } },
    ])
    expect(router.attachedCount()).toBe(0)
  })

  it('a detached session is not re-Attached on reconnect', () => {
    // reattachAll() fired for every name the router had ever seen. A closed
    // pane's name draws `Error: no such session` from the daemon, which the app
    // surfaces in its red error banner — so a reconnect after a long session
    // popped errors for panes the user closed hours earlier.
    const conn = new FakeConn()
    const router = new Router(conn)
    router.attach('gone', new FakePort())
    router.attach('live', new FakePort())
    router.detach('gone')
    conn.sent.length = 0

    router.reattachAll()

    expect(conn.sent).toEqual([{
      type: 'control',
      msg: { kind: 'Attach', name: 'live', resume: { epoch: '0', offset: 0 } },
    }])
  })

  it('re-attaching a session closes the port it supersedes', () => {
    // Every re-acquire (client relaunch, workspace switch) brokers a fresh
    // MessageChannelMain. Overwriting the map entry without closing the old one
    // leaked a port per re-acquire.
    const conn = new FakeConn()
    const router = new Router(conn)
    const first = new FakePort()
    const second = new FakePort()
    router.attach('s', first)
    router.attach('s', second)

    expect(first.closed).toBe(true)
    expect(second.closed).toBe(false)
    expect(router.attachedCount()).toBe(1)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([7]) })
    expect(first.posted).toEqual([])
    expect(second.posted).toEqual([{ data: new Uint8Array([7]), backlog: true, generation: 2, deliveryId: 1 }])
  })

  it('tags only the first data frame after an Attach as the backlog', () => {
    // The daemon replays the whole scrollback as ONE Data frame in reply to
    // Attach, before any live output. The renderer must clear before a RE-attach
    // replay (or history duplicates) but must never clear on live output (that
    // wipes the pane — observed live when the renderer tried to infer it).
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)

    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2]) })
    expect(port.posted).toEqual([
      { data: new Uint8Array([1]), backlog: true, generation: 1, deliveryId: 1 },
      { data: new Uint8Array([2]), generation: 1, deliveryId: 2 },
    ])
  })

  it('re-arms the backlog tag on every reattachAll', () => {
    // A reconnect re-Attaches, so a fresh replay follows and must be tagged
    // again — this is the path where a missed tag duplicated history.
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2]) })
    port.posted.length = 0

    router.reattachAll()
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([3]) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([4]) })
    expect(port.posted).toEqual([
      { data: new Uint8Array([3]), backlog: true, generation: 2, deliveryId: 3 },
      { data: new Uint8Array([4]), generation: 2, deliveryId: 4 },
    ])
  })

  it('detaching an unknown session is a no-op', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    router.detach('never-attached')
    expect(conn.sent).toEqual([])
  })

  it('an acked full replay is tagged; a delta replay is appended without a reset', () => {
    // The whole point of the watermark: a surviving terminal (reconnect) must
    // NOT be reset-and-replayed — only the missing tail arrives, untagged.
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)

    // The attach opted in via {epoch:'0'}; the daemon announces a FULL replay.
    conn.emit({
      type: 'control',
      msg: { kind: 'AttachBacklog', name: 's', epoch: '7', end_offset: 100, full: true },
    })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    expect(port.posted).toEqual([{ data: new Uint8Array([1]), backlog: true, generation: 1, deliveryId: 1 }])

    // Detach + reconnect with the tracked watermark.
    router.detach('s')
    const port2 = new FakePort()
    conn.sent.length = 0
    router.attach('s', port2) // fresh mount: epoch '0' again, never the tracked watermark
    expect(conn.sent).toEqual([{
      type: 'control',
      msg: { kind: 'Attach', name: 's', resume: { epoch: '0', offset: 0 } },
    }])
    conn.sent.length = 0
    conn.emit({
      type: 'control',
      msg: { kind: 'AttachBacklog', name: 's', epoch: '7', end_offset: 150, full: false },
    })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2]) })
    // Delta: NO backlog tag — the renderer must append, never reset here.
    expect(port2.posted).toEqual([{ data: new Uint8Array([2]), generation: 1, deliveryId: 2 }])
  })

  it('a fresh mount presents no stale watermark, so its cold terminal gets the full replay', () => {
    // The renderer asks for a port on every Pane mount — a rebuilt pane, a
    // workspace switch, a renderer reload — and each one is a NEW empty xterm.
    // Reusing the previous terminal's watermark answered that cold terminal
    // with a delta: it lost every line it should have shown, and never received
    // the live application's startup modes (alt screen / mouse reporting),
    // which is what broke the pane's scrolling.
    const conn = new FakeConn()
    const router = new Router(conn)
    router.attach('s', new FakePort())
    conn.emit({
      type: 'control',
      msg: { kind: 'AttachBacklog', name: 's', epoch: '7', end_offset: 100, full: true },
    })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(30) })
    conn.sent.length = 0

    const remounted = new FakePort()
    router.attach('s', remounted)

    expect(conn.sent).toEqual([{
      type: 'control',
      msg: { kind: 'Attach', name: 's', resume: { epoch: '0', offset: 0 } },
    }])
    // And the daemon answers a zero watermark with a full replay, which the
    // renderer resets for (the terminal is empty, so this is a no-op there).
    conn.emit({
      type: 'control',
      msg: { kind: 'AttachBacklog', name: 's', epoch: '7', end_offset: 400, full: true },
    })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([5]) })
    expect(remounted.posted).toEqual([{ data: new Uint8Array([5]), backlog: true, generation: 2, deliveryId: 2 }])
  })

  it('reattachAll presents the tracked watermark so a healthy daemon answers with a delta', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    // The ack'd replay is covered by end_offset (100)...
    conn.emit({
      type: 'control',
      msg: { kind: 'AttachBacklog', name: 's', epoch: '7', end_offset: 100, full: true },
    })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    ack(port, 1, 1) // renderer parsed the replay: 100 is now committed
    // ...and the live tail after it advances the watermark to 130, once acked.
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(30) })
    ack(port, 1, 2)
    port.posted.length = 0
    conn.sent.length = 0

    router.reattachAll()
    expect(conn.sent).toEqual([{
      type: 'control',
      msg: { kind: 'Attach', name: 's', resume: { epoch: '7', offset: 130 } },
    }])
  })

  it('mode replacement closes the prior port and detaches the terminal exactly once', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const terminal = new FakePort()
    const semantic = new FakePort()
    router.attach('pi', terminal)
    conn.sent.length = 0

    router.attachPi('pi', semantic)
    expect(terminal.closed).toBe(true)
    expect(conn.sent.filter((frame) => frame.type === 'control' && frame.msg.kind === 'Detach'))
      .toEqual([{ type: 'control', msg: { kind: 'Detach', name: 'pi' } }])
    expect(conn.sent.some((frame) => frame.type === 'control' && frame.msg.kind === 'Attach')).toBe(false)

    const terminalAgain = new FakePort()
    router.attach('pi', terminalAgain)
    expect(semantic.closed).toBe(true)
    expect(router.attachedPiCount()).toBe(0)
  })

  it('routes Pi semantic events on a dedicated port without attaching the PTY', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attachPi('pi', port)

    expect(conn.sent).toEqual([
      { type: 'control', msg: { kind: 'WatchPiEvents', version: 1 } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'pi', command: { kind: 'Snapshot' } } },
    ])
    expect(conn.sent.some((frame) => frame.type === 'control' && frame.msg.kind === 'Attach')).toBe(false)

    const event = { kind: 'PiEvent' as const, name: 'pi', seq: 2, event: { kind: 'agent_start' } }
    conn.emit({ type: 'control', msg: event })
    expect(port.posted).toEqual([{ msg: event }])
  })

  it('forwards Pi commands, resnapshots on reconnect, and releases the semantic port', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attachPi('pi', port)
    conn.sent.length = 0

    port.fromRenderer({ command: { kind: 'Prompt', message: 'hello', delivery: 'now' } })
    expect(conn.sent).toEqual([{
      type: 'control',
      msg: { kind: 'PiBridgeCommand', name: 'pi', command: { kind: 'Prompt', message: 'hello', delivery: 'now' } },
    }])

    conn.sent.length = 0
    conn.emitOpen()
    expect(conn.sent).toEqual([
      { type: 'control', msg: { kind: 'WatchPiEvents', version: 1 } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'pi', command: { kind: 'Snapshot' } } },
    ])

    router.closePi('pi')
    expect(port.closed).toBe(true)
    expect(router.attachedPiCount()).toBe(0)
    conn.sent.length = 0
    conn.emitOpen()
    expect(conn.sent).toEqual([])
  })

  it('a data frame in the awaiting window is treated as an old daemon legacy replay', () => {
    // An old daemon ignores `resume` and never announces; its untagged one-frame
    // replay must still be tagged for the renderer (reset), and no watermark may
    // survive it (nothing on that wire maintains one).
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)

    // No AttachBacklog ever comes...
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([9]) })
    expect(port.posted).toEqual([{ data: new Uint8Array([9]), backlog: true, generation: 1, deliveryId: 1 }])

    // Even acknowledging it establishes no watermark on this wire...
    ack(port, 1, 1)
    // ...so the next reconnect goes out without credentials again.
    conn.sent.length = 0
    router.reattachAll()
    expect(conn.sent).toEqual([{
      type: 'control',
      msg: { kind: 'Attach', name: 's', resume: { epoch: '0', offset: 0 } },
    }])
  })

  it('does not advance the watermark on the announcement alone', () => {
    // Disconnect between AttachBacklog and its Data frame: presenting
    // end_offset would skip bytes the terminal never rendered.
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)

    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '0', offset: 0 })
    expect(port.posted).toEqual([])
  })

  it('treats a posted but unparsed full replay as uncommitted', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(30) })
    expect(port.posted).toEqual([{ data: new Uint8Array(30), backlog: true, generation: 1, deliveryId: 1 }])

    // No ack yet: the uncertain prefix forces a full replay, not a delta.
    conn.sent.length = 0
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '0', offset: 0 })
  })

  it('does not advance on plain postMessage for live output either', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    ack(port, 1, 1)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(30) })

    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '0', offset: 0 })

    // Once that same generation is acknowledged it would have committed —
    // proven on a fresh router so the generation bump above cannot mask it.
    const conn2 = new FakeConn()
    const router2 = new Router(conn2)
    const port2 = new FakePort()
    router2.attach('s', port2)
    announce(conn2, 's', '7', 100, true)
    conn2.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    ack(port2, 1, 1)
    conn2.emit({ type: 'data', session: 's', bytes: new Uint8Array(30) })
    ack(port2, 1, 2)
    router2.reattachAll()
    expect(lastResume(conn2)).toEqual({ epoch: '7', offset: 130 })
  })

  it('commits only the contiguous acknowledged prefix', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) }) // id 1, ends 100
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2, 3]) }) // id 2, ends 102

    ack(port, 1, 2) // live ack arrives first: head-of-line still blocks
    ack(port, 1, 1) // ...now both commit, in order
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '7', offset: 102 })
  })

  it('a later ack alone does not commit while the replay ack is missing', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2]) })
    ack(port, 1, 2)

    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '0', offset: 0 })
  })

  it('commits a valid empty delta without moving the offset', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    ack(port, 1, 1)

    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '7', offset: 100 })
    announce(conn, 's', '7', 100, false)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(0) })
    expect(port.posted).toEqual([
      { data: new Uint8Array([1]), backlog: true, generation: 1, deliveryId: 1 },
      { data: new Uint8Array(0), generation: 2, deliveryId: 2 },
    ])
    ack(port, 2, 2)
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '7', offset: 100 })
  })

  it('commits exactly the four payload bytes of a four-byte gap', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    ack(port, 1, 1)

    router.reattachAll()
    announce(conn, 's', '7', 104, false)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1, 2, 3, 4]) })
    const delta = port.posted[port.posted.length - 1] as { data: Uint8Array }
    expect(delta.data).toHaveLength(4)
    ack(port, 2, 2)
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '7', offset: 104 })
  })

  it('ignores stale-generation, unknown-id and non-parsed acknowledgements', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    port.fromRenderer({ generation: 1, deliveryId: 1, parsed: false })
    port.fromRenderer({ generation: 1, deliveryId: 999, parsed: true })
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '0', offset: 0 })

    // Generation 2 answers; a late gen-1 ack must not commit its bytes.
    announce(conn, 's', '7', 50, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2]) })
    ack(port, 1, 1)
    ack(port, 2, 2)
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '7', offset: 50 })
  })

  it('rejects unsafe offsets and malformed epochs, falling back to a full replay', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 2 ** 53, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    // Still rendered, as a reset — but the unsafe end can never commit.
    expect(port.posted).toEqual([{ data: new Uint8Array([1]), backlog: true, generation: 1, deliveryId: 1 }])
    ack(port, 1, 1)
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '0', offset: 0 })

    announce(conn, 's', 'not-a-decimal', 50, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2]) })
    ack(port, 2, 2)
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '0', offset: 0 })
  })

  it('keeps the old committed epoch until the new epoch replay is acked', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    ack(port, 1, 1)

    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '7', offset: 100 })
    // Daemon moved to epoch 8 and announces a full replay; before its ack a
    // reconnect still presents the old (mismatched) watermark, which the
    // daemon answers with yet another full replay — never a false delta.
    announce(conn, 's', '8', 50, true)
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '7', offset: 100 })

    announce(conn, 's', '8', 50, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([3]) })
    ack(port, 3, 2)
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '8', offset: 50 })
  })

  it('remounting under the same name invalidates the old generation', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const first = new FakePort()
    router.attach('s', first)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })

    const second = new FakePort()
    router.attach('s', second)
    expect(first.closed).toBe(true)
    ack(first, 1, 1) // stale port, stale generation: ignored
    announce(conn, 's', '7', 80, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2]) })
    expect(second.posted).toEqual([{ data: new Uint8Array([2]), backlog: true, generation: 2, deliveryId: 2 }])
    ack(second, 2, 2)
    router.reattachAll()
    expect(lastResume(conn)).toEqual({ epoch: '7', offset: 80 })
  })

  it('detach removes the cursor so a late ack cannot resurrect it', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    ack(port, 1, 1)

    router.detach('s')
    ack(port, 1, 1) // port handler still fires in the fake: must be a no-op
    conn.sent.length = 0
    router.reattachAll()
    expect(conn.sent).toEqual([])
    expect(router.attachedCount()).toBe(0)
  })

  it('stalled reader: posting stops at the byte budget and drains into exactly one full attach', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    const half = MAX_OUTSTANDING_BYTES / 2
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(half) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(half) })
    expect(port.posted).toHaveLength(2)
    expect(router.outstandingBytes('s')).toBe(MAX_OUTSTANDING_BYTES)
    expect(attachCount(conn, 's')).toBe(1)

    // Budget exhausted: further frames are dropped, never posted — and
    // no Attach is issued yet, so a dead renderer cannot spin a
    // disconnect/replay loop.
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([2]) })
    expect(port.posted).toHaveLength(2)
    expect(router.outstandingBytes('s')).toBe(MAX_OUTSTANDING_BYTES)
    expect(attachCount(conn, 's')).toBe(1)

    // A partial drain releases only the acked credits; still no attach.
    ack(port, 1, 1)
    expect(router.outstandingBytes('s')).toBe(half)
    expect(attachCount(conn, 's')).toBe(1)

    // Fully drained (queued_bytes_return_to_zero): exactly one forced
    // full attach resets the stream.
    ack(port, 1, 2)
    expect(router.outstandingBytes('s')).toBe(0)
    expect(attachCount(conn, 's')).toBe(2)
    expect(lastResumeFor(conn, 's')).toEqual({ epoch: '0', offset: 0 })

    // The full replay lands tagged for a terminal reset, and acking it
    // re-establishes a committable watermark.
    announce(conn, 's', '7', 500, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([9]) })
    expect(port.posted[2]).toEqual({ data: new Uint8Array([9]), backlog: true, generation: 2, deliveryId: 3 })
    ack(port, 2, 3)
    router.reattachAll()
    expect(lastResumeFor(conn, 's')).toEqual({ epoch: '7', offset: 500 })
  })

  it('an overflowed pane does not starve a healthy pane', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const stalled = new FakePort()
    const healthy = new FakePort()
    router.attach('stalled', stalled)
    router.attach('healthy', healthy)

    const half = MAX_OUTSTANDING_BYTES / 2
    announce(conn, 'stalled', '7', 100, true)
    conn.emit({ type: 'data', session: 'stalled', bytes: new Uint8Array(half) })
    conn.emit({ type: 'data', session: 'stalled', bytes: new Uint8Array(half) })
    conn.emit({ type: 'data', session: 'stalled', bytes: new Uint8Array([1]) }) // overflow

    announce(conn, 'healthy', '7', 100, true)
    conn.emit({ type: 'data', session: 'healthy', bytes: new Uint8Array([1]) })
    expect(healthy.posted).toEqual([{ data: new Uint8Array([1]), backlog: true, generation: 1, deliveryId: 3 }])
    expect(stalled.posted).toHaveLength(2)

    ack(healthy, 1, 3)
    router.reattachAll()
    // Healthy resumes by delta; the overflowed stream must claim no
    // watermark over its dropped gap.
    expect(lastResumeFor(conn, 'healthy')).toEqual({ epoch: '7', offset: 100 })
    expect(lastResumeFor(conn, 'stalled')).toEqual({ epoch: '0', offset: 0 })
  })

  it('explicit disconnect recovers an overflowed stream without waiting for a drain', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const first = new FakePort()
    router.attach('s', first)
    const half = MAX_OUTSTANDING_BYTES / 2
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(half) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(half) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([1]) }) // overflow, never acked

    router.detach('s')
    expect(router.outstandingBytes('s')).toBe(0)

    const second = new FakePort()
    router.attach('s', second)
    expect(lastResumeFor(conn, 's')).toEqual({ epoch: '0', offset: 0 })
    ack(first, 1, 1) // stale port + stale generation: no-op
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array([3]) })
    expect(second.posted).toEqual([{ data: new Uint8Array([3]), backlog: true, generation: 1, deliveryId: 3 }])
    ack(second, 1, 3)
    router.reattachAll()
    expect(lastResumeFor(conn, 's')).toEqual({ epoch: '7', offset: 100 })
  })

  it('a stale port can inject neither input, resize, acks nor Pi commands after replacement', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const first = new FakePort()
    const second = new FakePort()
    router.attach('s', first)
    router.attach('s', second)
    conn.sent.length = 0

    first.fromRenderer({ data: new Uint8Array([97]) })
    first.fromRenderer({ resize: { cols: 10, rows: 10 } })
    first.fromRenderer({ generation: 1, deliveryId: 1, parsed: true })
    expect(conn.sent).toEqual([])

    second.fromRenderer({ data: new Uint8Array([98]) })
    expect(conn.sent).toEqual([{ type: 'data', session: 's', bytes: new Uint8Array([98]) }])

    const piFirst = new FakePort()
    const piSecond = new FakePort()
    router.attachPi('pi', piFirst)
    router.attachPi('pi', piSecond)
    conn.sent.length = 0
    piFirst.fromRenderer({ command: { kind: 'Prompt', message: 'stale', delivery: 'now' } })
    expect(conn.sent).toEqual([])
    piSecond.fromRenderer({ command: { kind: 'Prompt', message: 'live', delivery: 'now' } })
    expect(conn.sent).toEqual([{
      type: 'control',
      msg: { kind: 'PiBridgeCommand', name: 'pi', command: { kind: 'Prompt', message: 'live', delivery: 'now' } },
    }])
  })

  it('a throwing port releases its stream without killing the connection or peer panes', () => {
    class ThrowingPort extends FakePort {
      override postMessage(): void { throw new Error('port disentangled') }
    }
    const conn = new FakeConn()
    const router = new Router(conn)
    const dead = new ThrowingPort()
    const healthy = new FakePort()
    router.attach('dead', dead)
    router.attach('live', healthy)

    announce(conn, 'dead', '7', 100, true)
    expect(() => conn.emit({ type: 'data', session: 'dead', bytes: new Uint8Array([1]) })).not.toThrow()
    expect(router.attachedCount()).toBe(1)
    expect(router.outstandingBytes('dead')).toBe(0)
    expect(conn.sent.some((f) => f.type === 'control' && f.msg.kind === 'Detach')).toBe(true)

    conn.emit({ type: 'data', session: 'live', bytes: new Uint8Array([2]) })
    expect(healthy.posted).toHaveLength(1)
  })

  it('ack and detach each release outstanding byte credits', () => {
    const conn = new FakeConn()
    const router = new Router(conn)
    const port = new FakePort()
    router.attach('s', port)
    announce(conn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(3) })
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(4) })
    expect(router.outstandingBytes('s')).toBe(7)

    ack(port, 1, 1)
    expect(router.outstandingBytes('s')).toBe(4)
    ack(port, 1, 2)
    expect(router.outstandingBytes('s')).toBe(0)

    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(5) })
    expect(router.outstandingBytes('s')).toBe(5)
    router.detach('s')
    expect(router.outstandingBytes('s')).toBe(0)
  })

  it('a refused Attach reports its origin and resets the connection once per outage', () => {
    // Connection.send returning false used to be ignored: a saturated
    // socket silently ate the Attach and the pane never attached. Now the
    // refusal surfaces per-origin and ONE bounded reset (latched until
    // the next open) recovers it via the existing reattach path.
    const conn = new ConfigurableConn()
    const refused: string[] = []
    const router = new Router(conn, { onSendRefused: (o) => refused.push(o) })
    const port = new FakePort()
    router.attach('s', port)
    expect(refused).toEqual(['s'])
    expect(conn.resets).toBe(1)

    // Further lifecycle refusals in the same outage must not reset again.
    router.detach('s')
    expect(conn.resets).toBe(1)
    expect(router.attachedCount()).toBe(0)

    // The next open unlatches: a fresh refusal may reset again, and the
    // re-Attach issued by reattachAll is the retry (no tight loop).
    conn.emitOpen()
    const port2 = new FakePort()
    router.attach('s', port2)
    expect(conn.resets).toBe(2)
  })

  it('refused keyboard/paste input is reported, never replayed, and does not reset', () => {
    const conn = new ConfigurableConn()
    const refused: string[] = []
    const router = new Router(conn, { onSendRefused: (o) => refused.push(o) })
    const port = new FakePort()
    router.attach('s', port) // Attach refused + reset latched
    refused.length = 0
    conn.sent.length = 0

    port.fromRenderer({ data: new Uint8Array([97]) }) // 'a'
    port.fromRenderer({ data: new Uint8Array([98, 99]) }) // paste chunk
    port.fromRenderer({ resize: { cols: 80, rows: 24 } })
    expect(refused).toEqual(['s', 's', 's'])
    expect(conn.resets).toBe(1) // only the Attach reset; input/resize never reset
    expect(conn.sent.filter((f) => f.type === 'data')).toHaveLength(2)

    // Connection recovers: opening must NOT resend the dropped input.
    conn.mode = 'true'
    conn.emitOpen()
    router.reattachAll()
    expect(conn.sent.filter((f) => f.type === 'data')).toHaveLength(2)
  })

  it('a refused Pi prompt is reported per session and never replayed or reset', () => {
    const conn = new ConfigurableConn()
    const refused: string[] = []
    const router = new Router(conn, { onSendRefused: (o) => refused.push(o) })
    const port = new FakePort()
    router.attachPi('pi', port) // Watch + Snapshot refused (lifecycle)
    refused.length = 0
    const resetsAfterAttach = conn.resets
    conn.sent.length = 0

    port.fromRenderer({ command: { kind: 'Prompt', message: 'hello', delivery: 'now' } })
    expect(refused).toEqual(['pi'])
    expect(conn.resets).toBe(resetsAfterAttach)

    const promptAttempts = conn.sent.filter((f) => f.type === 'control' && f.msg.kind === 'PiBridgeCommand'
      && (f.msg as { command?: { kind?: string } }).command?.kind === 'Prompt').length
    expect(promptAttempts).toBe(1)
    conn.mode = 'true'
    conn.emitOpen()
    // Only the lifecycle re-issue (Watch + Snapshot), never the prompt again.
    expect(conn.sent.filter((f) => f.type === 'control' && f.msg.kind === 'PiBridgeCommand'
      && (f.msg as { command?: { kind?: string } }).command?.kind === 'Prompt')).toHaveLength(promptAttempts)
  })

  it('legacy void and true senders are not treated as refusals', () => {
    for (const mode of ['void', 'true'] as const) {
      const conn = new ConfigurableConn()
      conn.mode = mode
      const refused: string[] = []
      const router = new Router(conn, { onSendRefused: (o) => refused.push(o) })
      const port = new FakePort()
      router.attach('s', port)
      port.fromRenderer({ data: new Uint8Array([97]) })
      router.detach('s')
      expect(refused).toEqual([])
      expect(conn.resets).toBe(0)
    }
  })

  it('a throwing conn is treated as a refusal without escaping the port handler', () => {
    const conn = new ConfigurableConn()
    conn.mode = 'throw'
    const refused: string[] = []
    const router = new Router(conn, { onSendRefused: (o) => refused.push(o) })
    const port = new FakePort()
    expect(() => router.attach('s', port)).not.toThrow()
    expect(() => port.fromRenderer({ data: new Uint8Array([97]) })).not.toThrow()
    expect(() => router.detach('s')).not.toThrow()
    expect(refused).toEqual(['s', 's', 's'])
    expect(conn.resets).toBe(1) // lifecycle latch still bounds the reset
    expect(router.attachedCount()).toBe(0)
  })

  it('a throwing refusal callback never escapes into router handlers', () => {
    const conn = new ConfigurableConn()
    const router = new Router(conn, {
      onSendRefused: () => { throw new Error('control port disentangled') },
    })
    const port = new FakePort()
    expect(() => router.attach('s', port)).not.toThrow()
    expect(() => port.fromRenderer({ data: new Uint8Array([97]) })).not.toThrow()
    expect(() => conn.emitOpen()).not.toThrow()
    expect(() => router.detach('s')).not.toThrow()
    expect(router.attachedCount()).toBe(0)
  })

  it('a refused Detach still completes local detachment and resets once', () => {
    const conn = new ConfigurableConn()
    conn.mode = 'true'
    const refused: string[] = []
    const router = new Router(conn, { onSendRefused: (o) => refused.push(o) })
    const port = new FakePort()
    router.attach('s', port)
    conn.mode = 'false'
    conn.sent.length = 0

    router.detach('s')
    expect(port.closed).toBe(true)
    expect(router.attachedCount()).toBe(0)
    expect(refused).toEqual(['s'])
    expect(conn.resets).toBe(1)
    // The pane is gone locally, so the reconnect reattach cannot resurrect it.
    conn.emitOpen()
    conn.sent.length = 0
    router.reattachAll()
    expect(conn.sent.some((f) => f.type === 'control' && f.msg.kind === 'Attach')).toBe(false)
  })

  it('refusal handling does not disturb ack or byte accounting', () => {
    const conn = new ConfigurableConn()
    conn.mode = 'true'
    const router = new Router(conn, { onSendRefused: () => {} })
    const port = new FakePort()
    router.attach('s', port)
    announce(conn as unknown as FakeConn, 's', '7', 100, true)
    conn.emit({ type: 'data', session: 's', bytes: new Uint8Array(30) })
    // Input now refused; the posted delivery's accounting must be untouched.
    conn.mode = 'false'
    port.fromRenderer({ data: new Uint8Array([97]) })
    expect(router.outstandingBytes('s')).toBe(30)
    ack(port, 1, 1)
    expect(router.outstandingBytes('s')).toBe(0)
    conn.mode = 'true'
    router.reattachAll()
    expect(lastResumeFor(conn as unknown as FakeConn, 's')).toEqual({ epoch: '7', offset: 100 })
  })
})
