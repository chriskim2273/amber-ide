import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest'
import {
  parseServerMsg, toDaemonEvent, ControlLink, PaneLink, PiPaneLink, createAmber,
  reconnectDelayMs, MAX_PENDING_PANE_DELIVERIES,
  type SocketLike, type PortLike, type AmberDeps, type RouterApi, type BrowserApi,
} from './amber'

class FakeSocket implements SocketLike {
  sent: (string | Uint8Array)[] = []
  closed = false
  readyState = 0 // CONNECTING, mirrors WebSocket.CONNECTING
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onerror: (() => void) | null = null
  onmessage: ((e: { data: unknown }) => void) | null = null
  send(data: string | Uint8Array): void { this.sent.push(data) }
  close(): void { this.closed = true; this.readyState = 3; this.onclose?.() }
  open(): void { this.readyState = 1; this.onopen?.() }
  emit(data: unknown): void { this.onmessage?.({ data }) }
}

class FakePort implements PortLike {
  posted: unknown[] = []
  closed = false
  onmessage: ((e: { data: unknown }) => void) | null = null
  postMessage(m: unknown): void { this.posted.push(m) }
  start(): void {}
  close(): void { this.closed = true }
  fromRenderer(data: unknown): void { this.onmessage?.({ data }) }
}

afterEach(() => vi.useRealTimers())

describe('parseServerMsg', () => {
  it('parses every known t', () => {
    expect(parseServerMsg('{"t":"sessions","sessions":[1]}')).toEqual({ t: 'sessions', sessions: [1] })
    expect(parseServerMsg('{"t":"exit","name":"s","code":7}')).toEqual({ t: 'exit', name: 's', code: 7 })
    expect(parseServerMsg('{"t":"error","msg":"boom"}')).toEqual({ t: 'error', msg: 'boom' })
    expect(parseServerMsg('{"t":"backlog","name":"s"}')).toEqual({ t: 'backlog', name: 's' })
    expect(parseServerMsg('{"t":"backlogReply","name":"s"}')).toEqual({ t: 'backlogReply', name: 's' })
    expect(parseServerMsg('{"t":"activity","name":"s"}')).toEqual({ t: 'activity', name: 's' })
    expect(parseServerMsg('{"t":"memory","name":"s","rss_kb":12,"growing":true}'))
      .toEqual({ t: 'memory', name: 's', rss_kb: 12, growing: true })
    expect(parseServerMsg('{"t":"memoryPressure","level":"critical","current_kb":7000000,"budget_kb":8000000,"blocked":false}'))
      .toEqual({ t: 'memoryPressure', level: 'critical', current_kb: 7000000, budget_kb: 8000000, blocked: false })
    expect(parseServerMsg('{"t":"resourcePressure","level":"critical","causes":["cpu","io"]}'))
      .toEqual({ t: 'resourcePressure', level: 'critical', causes: ['cpu', 'io'], blocked: false })
    expect(parseServerMsg('{"t":"titleSet","name":"s","title":"Build"}'))
      .toEqual({ t: 'titleSet', name: 's', title: 'Build' })
    expect(parseServerMsg('{"t":"titleSet","name":"s","title":null}'))
      .toEqual({ t: 'titleSet', name: 's', title: null })
    expect(parseServerMsg('{"t":"created","name":"s"}'))
      .toEqual({ t: 'created', name: 's' })
    expect(parseServerMsg('{"t":"piEvent","name":"pi","seq":2,"event":{"kind":"agent_start"}}'))
      .toEqual({ t: 'piEvent', name: 'pi', seq: 2, event: { kind: 'agent_start' } })
    expect(parseServerMsg('{"t":"piStatus","name":"pi","available":true}'))
      .toEqual({ t: 'piStatus', name: 'pi', available: true })
    expect(parseServerMsg('{"t":"browserEvent","event":{"type":"runtime","id":"browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}'))
      .toEqual({ t: 'browserEvent', event: { type: 'runtime', id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' } })
    expect(parseServerMsg('{"t":"browserAssociation","ws":1,"tab":2,"browser":{"id":"browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","width":420,"collapsed":false}}'))
      .toEqual({ t: 'browserAssociation', ws: 1, tab: 2, browser: { id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', width: 420, collapsed: false } })
  })

  it('returns null for an unknown t or malformed JSON', () => {
    expect(parseServerMsg('{"t":"resize","name":"s","cols":1,"rows":1}')).toBeNull()
    expect(parseServerMsg('not json')).toBeNull()
    expect(parseServerMsg('{}')).toBeNull()
  })
})

describe('the task manager messages', () => {
  const report = { sampled_at_ms: 1, source: 'cgroup2', machine: { cores: 8 }, panes: [], outside: [] }

  it('reads a list, the lack of one, and what an action reached', () => {
    expect(parseServerMsg(JSON.stringify({ t: 'tasks', id: 7, report }))).toMatchObject({ t: 'tasks', id: 7, report: { source: 'cgroup2' } })
    expect(parseServerMsg('{"t":"tasks","id":7,"unavailable":true}')).toEqual({ t: 'tasks', id: 7, report: null })
    expect(parseServerMsg('{"t":"task-action-done","id":8,"reached":3,"error":null}'))
      .toEqual({ t: 'task-action-done', id: 8, reached: 3, error: null })
    expect(parseServerMsg('{"t":"task-action-done","id":8,"reached":0,"error":"no"}'))
      .toEqual({ t: 'task-action-done', id: 8, reached: 0, error: 'no' })
  })

  it('drops one without a number to match it to', () => {
    for (const text of ['{"t":"tasks","unavailable":true}', '{"t":"tasks","id":"7"}', '{"t":"task-action-done","reached":1}']) {
      expect(parseServerMsg(text)).toBeNull()
    }
  })

  it('become the events the desktop gets', () => {
    expect(toDaemonEvent({ t: 'tasks', id: 7, report: null }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'Tasks', request_id: 7, report: null } } })
    expect(toDaemonEvent({ t: 'task-action-done', id: 8, reached: 0, error: 'no' }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'TaskActionDone', request_id: 8, reached: 0, error: 'no' } } })
  })
})

describe('toDaemonEvent', () => {
  it('maps title acknowledgements and creates to the frame shape main.tsx expects', () => {
    expect(toDaemonEvent({ t: 'titleSet', name: 's', title: 'Build' }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'TitleSet', name: 's', title: 'Build' } } })
    expect(toDaemonEvent({ t: 'created', name: 's' }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'Created', name: 's' } } })
  })

  it('maps sessions/error/activity/memory to the frame shape main.tsx expects', () => {
    expect(toDaemonEvent({ t: 'sessions', sessions: [] }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'Sessions', sessions: [] } } })
    expect(toDaemonEvent({ t: 'error', msg: 'x' }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'Error', msg: 'x' } } })
    expect(toDaemonEvent({ t: 'activity', name: 's' }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'Activity', name: 's' } } })
    expect(toDaemonEvent({ t: 'memory', name: 's', rss_kb: 5, growing: false }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'MemoryStat', name: 's', rss_kb: 5, growing: false } } })
    expect(toDaemonEvent({ t: 'memoryPressure', level: 'warning', current_kb: 7, budget_kb: 10, blocked: true }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'MemoryPressure', level: 'warning', current_kb: 7, budget_kb: 10, blocked: true } } })
    expect(toDaemonEvent({ t: 'resourcePressure', level: 'critical', causes: ['memory'], blocked: false }))
      .toEqual({ frame: { type: 'control', msg: { kind: 'ResourcePressure', level: 'critical', causes: ['memory'], blocked: false } } })
  })

  it('hands a memory guard event over in the same shape as the desktop', () => {
    const event = {
      kind: 'job-killed', name: 's', job: { label: 'node', rss_kb: 5, certain: true },
      limit_kb: 8, suggested_limit_kb: 16, at: 1,
    }
    const parsed = parseServerMsg(JSON.stringify({ t: 'memoryGuard', ...event }))
    expect(parsed).toEqual({ t: 'memoryGuard', event })
    expect(parsed?.t === 'memoryGuard' && toDaemonEvent(parsed))
      .toEqual({ frame: { type: 'control', msg: { kind: 'MemoryGuard', event } } })
    expect(parseServerMsg(JSON.stringify({ t: 'memoryGuard', ...event, kind: 'from-the-future' }))).toBeNull()
  })

  it('maps closedSessions onto the desktop ClosedSessions frame', () => {
    const parsed = parseServerMsg(JSON.stringify({
      t: 'closedSessions',
      sessions: [
        { id: 'ab', closedAt: 10, name: 's', cwd: '/proj', kind: 'pi', title: 'Build', resumable: true },
        { nope: true },
        { id: 'cd', closedAt: 9, name: 't', cwd: '/home', kind: 'shell' },
      ],
    }))
    expect(parsed).toEqual({
      t: 'closedSessions',
      sessions: [
        { id: 'ab', closedAt: 10, name: 's', cwd: '/proj', kind: 'pi', title: 'Build', resumable: true },
        { id: 'cd', closedAt: 9, name: 't', cwd: '/home', kind: 'shell', resumable: false },
      ],
    })
    expect(parsed && parsed.t === 'closedSessions' ? toDaemonEvent(parsed) : null).toEqual({
      frame: {
        type: 'control',
        msg: {
          kind: 'ClosedSessions',
          sessions: [
            { id: 'ab', closed_at: 10, name: 's', cwd: '/proj', kind: 'pi', title: 'Build', resumable: true },
            { id: 'cd', closed_at: 9, name: 't', cwd: '/home', kind: 'shell', resumable: false },
          ],
        },
      },
    })
    expect(parseServerMsg('{"t":"closedSessions","sessions":{}}')).toBeNull()
  })
})

describe('PaneLink', () => {
  it('sends {t:"open"} on connect and tags only the first Data frame after a backlog marker', () => {
    const socket = new FakeSocket()
    const port = new FakePort()
    new PaneLink('s1', () => socket, port, () => {})
    socket.open()
    // A fresh PaneLink is a new terminal: the epoch-0 cursor opts into
    // the negotiated announcement but presents no watermark.
    expect(socket.sent).toEqual([JSON.stringify({ t: 'open', name: 's1', cursor: { epoch: '0', offset: 0 } })])

    socket.emit(JSON.stringify({ t: 'backlog', name: 's1' }))
    socket.emit(new Uint8Array([1, 2, 3]))
    socket.emit(new Uint8Array([4, 5]))
    expect(port.posted).toEqual([
      { data: new Uint8Array([1, 2, 3]), backlog: true, generation: 1, deliveryId: 1 },
      { data: new Uint8Array([4, 5]), generation: 1, deliveryId: 2 },
    ])
  })

  it('routes a keystroke from the port to a binary send on THIS pane\'s own socket only', () => {
    const socket = new FakeSocket()
    socket.open()
    const port = new FakePort()
    new PaneLink('s1', () => socket, port, () => {})
    socket.sent.length = 0

    port.fromRenderer({ data: new Uint8Array([97, 98]) })
    expect(socket.sent).toEqual([new Uint8Array([97, 98])])
  })

  it('forwards a resize from the port as {t:"resize"} on this pane\'s own socket, debounced', () => {
    vi.useFakeTimers()
    const socket = new FakeSocket()
    socket.open()
    const port = new FakePort()
    new PaneLink('s1', () => socket, port, () => {})
    socket.sent.length = 0

    port.fromRenderer({ resize: { cols: 100, rows: 40 } })
    expect(socket.sent).toEqual([]) // not yet — debounced
    vi.advanceTimersByTime(300)
    expect(socket.sent).toEqual([JSON.stringify({ t: 'resize', name: 's1', cols: 100, rows: 40 })])
  })

  it('collapses a burst of resizes (a divider drag) into one send of the SETTLED size', () => {
    vi.useFakeTimers()
    const socket = new FakeSocket()
    socket.open()
    const port = new FakePort()
    new PaneLink('s1', () => socket, port, () => {})
    socket.sent.length = 0

    port.fromRenderer({ resize: { cols: 90, rows: 30 } })
    vi.advanceTimersByTime(100)
    port.fromRenderer({ resize: { cols: 95, rows: 32 } })
    vi.advanceTimersByTime(100)
    port.fromRenderer({ resize: { cols: 100, rows: 40 } })
    vi.advanceTimersByTime(300)
    expect(socket.sent).toEqual([JSON.stringify({ t: 'resize', name: 's1', cols: 100, rows: 40 })])
  })

  it('release cancels a pending resize before handing the borrowed grid back', () => {
    vi.useFakeTimers()
    const socket = new FakeSocket()
    socket.open()
    const port = new FakePort()
    const link = new PaneLink('s1', () => socket, port, () => {})
    socket.sent.length = 0

    port.fromRenderer({ resize: { cols: 100, rows: 40 } })
    link.release()
    vi.advanceTimersByTime(300)
    expect(socket.sent).toEqual([JSON.stringify({ t: 'release' })])
  })

  it('a pending debounced resize is dropped, not sent late, once close() tears the pane down', () => {
    vi.useFakeTimers()
    const socket = new FakeSocket()
    socket.open()
    const port = new FakePort()
    const link = new PaneLink('s1', () => socket, port, () => {})
    socket.sent.length = 0

    port.fromRenderer({ resize: { cols: 100, rows: 40 } })
    link.close()
    vi.advanceTimersByTime(300)
    expect(socket.sent).toEqual([])
  })

  it('delivers exit to the onExit callback', () => {
    const socket = new FakeSocket()
    socket.open()
    const exits: [string, number][] = []
    new PaneLink('s1', () => socket, new FakePort(), (n, c) => exits.push([n, c]))

    socket.emit(JSON.stringify({ t: 'exit', name: 's1', code: 7 }))
    expect(exits).toEqual([['s1', 7]])
  })

  it('ignores broadcast-class messages — those are ControlLink\'s job, not a pane\'s', () => {
    const socket = new FakeSocket()
    socket.open()
    const port = new FakePort()
    new PaneLink('s1', () => socket, port, () => {})

    socket.emit(JSON.stringify({ t: 'sessions', sessions: [] }))
    socket.emit(JSON.stringify({ t: 'error', msg: 'x' }))
    socket.emit(JSON.stringify({ t: 'activity', name: 's1' }))
    expect(port.posted).toEqual([])
  })

  it('close() closes the port and socket and sends no control message', () => {
    const socket = new FakeSocket()
    socket.open()
    const port = new FakePort()
    const link = new PaneLink('s1', () => socket, port, () => {})
    socket.sent.length = 0

    link.close()
    expect(port.closed).toBe(true)
    expect(socket.closed).toBe(true)
    expect(socket.sent).toEqual([])
  })

  it('a deliberate close() does not reconnect (no leaked socket)', () => {
    vi.useFakeTimers()
    let calls = 0
    const sockets = [new FakeSocket(), new FakeSocket()]
    const link = new PaneLink('s1', () => sockets[calls++] as FakeSocket, new FakePort(), () => {})
    sockets[0]!.open()

    link.close()
    vi.advanceTimersByTime(5000)
    expect(calls).toBe(1) // the factory was never called a second time
  })

  it('reconnects after an unexpected drop and re-opens on the fresh socket', () => {
    vi.useFakeTimers()
    let calls = 0
    const sockets = [new FakeSocket(), new FakeSocket()]
    new PaneLink('s1', () => sockets[calls++] as FakeSocket, new FakePort(), () => {})
    sockets[0]!.open()
    sockets[0]!.sent.length = 0

    sockets[0]!.close() // simulate the connection dropping, NOT a deliberate close()
    vi.advanceTimersByTime(5000)
    expect(calls).toBe(2)
    sockets[1]!.open()
    expect(sockets[1]!.sent).toEqual([JSON.stringify({ t: 'open', name: 's1', cursor: { epoch: '0', offset: 0 } })])
  })

  it('reports semantic transport loss immediately and drops commands until the replacement socket opens', () => {
    vi.useFakeTimers()
    let calls = 0
    const sockets = [new FakeSocket(), new FakeSocket()]
    const port = new FakePort()
    new PiPaneLink('pi', () => sockets[calls++] as FakeSocket, port)
    sockets[0]!.open()
    port.posted.length = 0

    sockets[0]!.close()
    expect(port.posted).toEqual([{ msg: { kind: 'PiBridgeStatus', name: 'pi', available: false } }])
    port.fromRenderer({ command: { kind: 'Prompt', message: 'must not queue', delivery: 'now' } })
    expect(sockets[0]!.sent).toEqual([JSON.stringify({ t: 'piOpen', name: 'pi' })])

    vi.advanceTimersByTime(1000)
    sockets[1]!.open()
    expect(sockets[1]!.sent).toEqual([JSON.stringify({ t: 'piOpen', name: 'pi' })])
    sockets[1]!.emit(JSON.stringify({ t: 'piStatus', name: 'pi', available: true }))
    sockets[0]!.emit(JSON.stringify({ t: 'piEvent', name: 'pi', seq: 99, event: { kind: 'stale' } }))
    expect(port.posted).toEqual([
      { msg: { kind: 'PiBridgeStatus', name: 'pi', available: false } },
      { msg: { kind: 'PiBridgeStatus', name: 'pi', available: true } },
    ])
  })

  it('re-opening a session closes the socket+port it supersedes (via createAmber\'s openPane guard)', () => {
    // index 0 is consumed by createAmber's own ControlLink construction.
    const sockets = [new FakeSocket(), new FakeSocket(), new FakeSocket()]
    let calls = 0
    const posted: { session: string; port2: unknown }[] = []
    const deps: AmberDeps = {
      connectSocket: () => sockets[calls++] as FakeSocket,
      newChannel: () => ({ port1: new FakePort(), port2: {} }),
      postPanePort: (session, port2) => posted.push({ session, port2 }),
      clipboard: { writeText: () => Promise.resolve(), readText: () => Promise.resolve('') },
      pasteImage: () => Promise.resolve('/tmp/x.png'),
      home: '/home/x',
      machineName: 'teapot-dev',
      softwareGl: false,
      layoutGet: () => Promise.resolve({ text: null, version: null }),
      layoutSave: () => Promise.resolve({ ok: true, version: null }),
      usageApi: () => Promise.resolve({ providers: [] }),
      routerApi: {
        status: async () => '{}',
        action: async () => ({ ok: false }),
        slots: async () => ({ ok: true, slots: [] }),
        saveSlots: async () => ({ ok: true }),
        revealKey: async () => '',
        logTail: async () => '',
      },
      browserApi: {
        context: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
        command: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
        recovery: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
        snapshot: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
        importWorkspace: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
        frame: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
      },
    }
    const amber = createAmber(deps)
    amber.openPane('s1')
    const firstPaneSocket = sockets[1]!
    amber.openPane('s1') // remount before the first close() lands
    expect(firstPaneSocket.closed).toBe(true)
    expect(calls).toBe(3)
  })
})

describe('PaneLink cursor (W2/W3)', () => {
  // Deterministic jitter: with rand()=0 every reconnect delay is exactly
  // half its exponential base, so timer advances below are exact.
  beforeEach(() => { vi.spyOn(Math, 'random').mockReturnValue(0) })
  afterEach(() => { vi.restoreAllMocks() })

  function backlogMarker(name: string, epoch: string, endOffset: number, full: boolean): string {
    return JSON.stringify({ t: 'backlog', name, epoch, endOffset, full })
  }

  function ack(port: FakePort, generation: number, deliveryId: number): void {
    port.fromRenderer({ generation, deliveryId, parsed: true })
  }

  function lastOpen(socket: FakeSocket): { t: string; name: string; cursor?: { epoch: string; offset: number } } {
    const raw = socket.sent[socket.sent.length - 1]
    return JSON.parse(String(raw))
  }

  interface PaneCtx { sockets: FakeSocket[]; port: FakePort; link: PaneLink }

  function paneCtx(name = 's1'): PaneCtx {
    const sockets: FakeSocket[] = []
    const port = new FakePort()
    const link = new PaneLink(name, () => { const s = new FakeSocket(); sockets.push(s); return s }, port, () => {})
    return { sockets, port, link }
  }

  function current(ctx: PaneCtx): FakeSocket {
    const s = ctx.sockets[ctx.sockets.length - 1]!
    s.open()
    return s
  }

  /** Drop the current socket, run the reconnect timer out, open its replacement. */
  function dropAndReopen(ctx: PaneCtx): FakeSocket {
    ctx.sockets[ctx.sockets.length - 1]!.close()
    vi.advanceTimersByTime(30_000)
    return current(ctx)
  }

  /** Drive a fresh link to a committed cursor of `{epoch, end}` (gen 1 acked). */
  function committedCtx(epoch = '7', end = 100): PaneCtx {
    vi.useFakeTimers()
    const ctx = paneCtx()
    const s = current(ctx)
    s.emit(backlogMarker('s1', epoch, end, true))
    s.emit(new Uint8Array([9, 9, 9])) // frame length never commits; the ack does
    ack(ctx.port, 1, 1)
    return ctx
  }

  it('parses negotiated backlog fields additively and drops mistyped ones', () => {
    expect(parseServerMsg('{"t":"backlog","name":"s","epoch":"1712345678901234567","endOffset":42,"full":false}'))
      .toEqual({ t: 'backlog', name: 's', epoch: '1712345678901234567', endOffset: 42, full: false })
    expect(parseServerMsg('{"t":"backlog","name":"s","epoch":7,"endOffset":"42","full":"yes"}'))
      .toEqual({ t: 'backlog', name: 's' })
    expect(parseServerMsg('{"t":"backlog","name":"s","epoch":"7"}'))
      .toEqual({ t: 'backlog', name: 's', epoch: '7' })
  })

  it('reconnectDelayMs doubles from 250ms to a 10s cap with equal jitter', () => {
    const zero = () => 0
    const one = () => 1
    expect(reconnectDelayMs(0, zero)).toBe(125)
    expect(reconnectDelayMs(0, one)).toBe(250)
    expect(reconnectDelayMs(1, zero)).toBe(250)
    expect(reconnectDelayMs(1, one)).toBe(500)
    expect(reconnectDelayMs(2, () => 0.5)).toBe(750)
    expect(reconnectDelayMs(5, one)).toBe(8000)
    expect(reconnectDelayMs(6, zero)).toBe(5000)
    expect(reconnectDelayMs(6, one)).toBe(10_000)
    expect(reconnectDelayMs(1000, one)).toBe(10_000)
    expect(reconnectDelayMs(-1, one)).toBe(250)
    expect(reconnectDelayMs(Number.NaN, one)).toBe(250)
    for (let attempt = 0; attempt <= 8; attempt++) {
      const base = Math.min(10_000, 250 * 2 ** attempt)
      for (const r of [0, 0.25, 0.5, 0.75, 1]) {
        const delay = reconnectDelayMs(attempt, () => r)
        expect(delay).toBeGreaterThanOrEqual(base / 2)
        expect(delay).toBeLessThanOrEqual(base)
      }
    }
  })

  it('commits only acked contiguous bytes, with the epoch kept as an exact string', () => {
    const epoch = '1712345678901234567' // > 2^53: any numeric round-trip corrupts it
    const ctx = committedCtx(epoch, 100)
    const first = ctx.sockets[0]!
    expect(lastOpen(first)).toEqual({ t: 'open', name: 's1', cursor: { epoch: '0', offset: 0 } })
    expect(ctx.port.posted).toEqual([
      { data: new Uint8Array([9, 9, 9]), backlog: true, generation: 1, deliveryId: 1 },
    ])

    // Live frame acked in order advances the watermark past the replay end.
    first.emit(new Uint8Array([1, 2, 3, 4]))
    expect(ctx.port.posted[1]).toEqual({ data: new Uint8Array([1, 2, 3, 4]), generation: 1, deliveryId: 2 })
    ack(ctx.port, 1, 2)

    const second = dropAndReopen(ctx)
    expect(lastOpen(second)).toEqual({ t: 'open', name: 's1', cursor: { epoch, offset: 104 } })

    // A delta appends without a reset and can itself be committed by ack.
    second.emit(backlogMarker('s1', epoch, 109, false))
    second.emit(new Uint8Array([5, 6, 7, 8, 9]))
    expect(ctx.port.posted[2]).toEqual({ data: new Uint8Array([5, 6, 7, 8, 9]), generation: 2, deliveryId: 3 })
    ack(ctx.port, 2, 3)
    const third = dropAndReopen(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch, offset: 109 })
  })

  it('does not present a cursor for an announced-but-unacked replay', () => {
    vi.useFakeTimers()
    const ctx = paneCtx()
    const first = current(ctx)
    first.emit(backlogMarker('s1', '7', 100, true))
    first.emit(new Uint8Array([1, 2, 3]))
    // No ack: the pane may be mid-parse, so the applied prefix is uncertain
    // and the reconnect must force a full reset, not resume at 100.
    const second = dropAndReopen(ctx)
    expect(lastOpen(second).cursor).toEqual({ epoch: '0', offset: 0 })
  })

  it('empty delta posts an untagged empty frame and commits in place', () => {
    const ctx = committedCtx('7', 50)
    const second = dropAndReopen(ctx)
    expect(lastOpen(second).cursor).toEqual({ epoch: '7', offset: 50 })

    second.emit(backlogMarker('s1', '7', 50, false))
    second.emit(new Uint8Array(0))
    // No `backlog` flag: an empty delta must not reset the surviving pane.
    expect(ctx.port.posted[1]).toEqual({ data: new Uint8Array(0), generation: 2, deliveryId: 2 })
    ack(ctx.port, 2, 2)

    const third = dropAndReopen(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '7', offset: 50 })
  })

  it('applies exactly the four gap bytes for a four-byte delta', () => {
    const ctx = committedCtx('7', 100)
    const second = dropAndReopen(ctx)
    second.emit(backlogMarker('s1', '7', 104, false))
    second.emit(new Uint8Array([10, 11, 12, 13]))
    expect(ctx.port.posted[1]).toEqual({
      data: new Uint8Array([10, 11, 12, 13]), generation: 2, deliveryId: 2,
    })
  })

  it('a stale-epoch full answer resets and re-commits under the new epoch', () => {
    const ctx = committedCtx('7', 100)
    const second = dropAndReopen(ctx)
    expect(lastOpen(second).cursor).toEqual({ epoch: '7', offset: 100 })

    second.emit(backlogMarker('s1', '9', 10, true))
    second.emit(new Uint8Array([1]))
    expect(ctx.port.posted[1]).toEqual({
      data: new Uint8Array([1]), backlog: true, generation: 2, deliveryId: 2,
    })
    ack(ctx.port, 2, 2)
    const third = dropAndReopen(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '9', offset: 10 })
  })

  it('never applies an unsolicited overlapping delta re-announced on the same socket', () => {
    const ctx = committedCtx('7', 100)
    const second = dropAndReopen(ctx) // presents {7,100}; gen 2
    second.emit(backlogMarker('s1', '7', 104, false))
    second.emit(new Uint8Array([1, 2, 3, 4]))
    ack(ctx.port, 2, 2) // committed 104
    second.emit(new Uint8Array([5, 6, 7, 8])) // live, streamEnd 108
    ack(ctx.port, 2, 3) // committed 108 — well past the sent cursor {7,100}
    const postedBefore = ctx.port.posted.length

    // The server-side viewer drops its daemon link and reconnects
    // internally, re-announcing from the ORIGINALLY sent cursor {7,100}
    // on this same socket. The following 8 bytes are already applied.
    second.emit(backlogMarker('s1', '7', 108, false))
    second.emit(new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]))
    expect(ctx.port.posted.length).toBe(postedBefore) // overlap never applied
    expect(second.closed).toBe(true) // socket recycled, pane kept mounted

    // Reconnect resumes from the safe committed cursor; the missed tail
    // then arrives exactly once, as a delta.
    vi.advanceTimersByTime(30_000)
    const third = current(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '7', offset: 108 })
    third.emit(backlogMarker('s1', '7', 112, false))
    third.emit(new Uint8Array([20, 21, 22, 23]))
    expect(ctx.port.posted[ctx.port.posted.length - 1]).toEqual({
      data: new Uint8Array([20, 21, 22, 23]), generation: 3, deliveryId: 4,
    })
  })

  it('does not apply an unsolicited delta while live bytes are still unacked', () => {
    const ctx = committedCtx('7', 100)
    const second = dropAndReopen(ctx)
    second.emit(backlogMarker('s1', '7', 104, false))
    second.emit(new Uint8Array([1, 2, 3, 4]))
    ack(ctx.port, 2, 2) // committed 104
    second.emit(new Uint8Array([5, 6, 7, 8])) // live id 3, NOT acked: streamEnd 108, committed 104
    const postedBefore = ctx.port.posted.length

    second.emit(backlogMarker('s1', '7', 108, false))
    second.emit(new Uint8Array(8))
    expect(ctx.port.posted.length).toBe(postedBefore)
    expect(second.closed).toBe(true)

    // Reconnecting before the in-flight delivery drains makes the prefix
    // uncertain, so the next open must force a full reset.
    vi.advanceTimersByTime(30_000)
    const third = current(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '0', offset: 0 })
  })

  it('applies an unsolicited delta that starts exactly at the applied position', () => {
    const ctx = committedCtx('7', 100)
    const second = dropAndReopen(ctx) // sentCursor {7,100}, gen 2
    second.emit(backlogMarker('s1', '7', 100, false))
    second.emit(new Uint8Array(0))
    ack(ctx.port, 2, 2) // committed stays 100; nothing applied past the sent cursor

    // Backend flap with no new output applied yet: the re-announced
    // delta is precisely the missing tail, safe to append in-generation.
    second.emit(backlogMarker('s1', '7', 106, false))
    second.emit(new Uint8Array([1, 2, 3, 4, 5, 6]))
    expect(ctx.port.posted[ctx.port.posted.length - 1]).toEqual({
      data: new Uint8Array([1, 2, 3, 4, 5, 6]), generation: 2, deliveryId: 3,
    })
    ack(ctx.port, 2, 3)
    const third = dropAndReopen(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '7', offset: 106 })
  })

  it('an unsolicited full replay resets under a new generation; stale acks cannot commit it', () => {
    const ctx = committedCtx('7', 100)
    const first = ctx.sockets[0]!
    first.emit(new Uint8Array([1, 2, 3, 4]))
    ack(ctx.port, 1, 2) // committed 104, gen 1

    // Same socket, live stream: a full re-announce must reset (never
    // append a whole scrollback onto the surviving screen).
    first.emit(backlogMarker('s1', '7', 200, true))
    first.emit(new Uint8Array(20))
    expect(ctx.port.posted[2]).toEqual({
      data: new Uint8Array(20), backlog: true, generation: 2, deliveryId: 3,
    })

    // A stale-generation ack arriving now must not commit the new end.
    ack(ctx.port, 1, 2)
    ack(ctx.port, 2, 99999)
    const second = dropAndReopen(ctx)
    expect(lastOpen(second).cursor).toEqual({ epoch: '0', offset: 0 })

    // Acking the full replay in its own generation commits normally.
    second.emit(backlogMarker('s1', '7', 200, true))
    second.emit(new Uint8Array(20))
    ack(ctx.port, 3, 4)
    const third = dropAndReopen(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '7', offset: 200 })
  })

  it('legacy bare markers and pre-announcement frames render full but never commit a cursor', () => {
    vi.useFakeTimers()
    const ctx = paneCtx()
    const first = current(ctx)
    first.emit(JSON.stringify({ t: 'backlog', name: 's1' }))
    first.emit(new Uint8Array([1, 2, 3]))
    first.emit(new Uint8Array([4, 5]))
    expect(ctx.port.posted).toEqual([
      { data: new Uint8Array([1, 2, 3]), backlog: true, generation: 1, deliveryId: 1 },
      { data: new Uint8Array([4, 5]), generation: 1, deliveryId: 2 },
    ])
    ack(ctx.port, 1, 1)
    ack(ctx.port, 1, 2)

    const second = dropAndReopen(ctx)
    expect(lastOpen(second).cursor).toEqual({ epoch: '0', offset: 0 })

    // A binary frame with no marker at all is the same legacy replay.
    second.emit(new Uint8Array([7]))
    expect(ctx.port.posted[2]).toEqual({
      data: new Uint8Array([7]), backlog: true, generation: 2, deliveryId: 3,
    })
    ack(ctx.port, 2, 3)
    const third = dropAndReopen(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '0', offset: 0 })
  })

  it('malformed negotiated markers render full but commit nothing', () => {
    vi.useFakeTimers()
    const ctx = paneCtx()
    const first = current(ctx)
    // 2^53+1 as raw wire text: JSON.parse yields an unsafe integer.
    first.emit('{"t":"backlog","name":"s1","epoch":"7","endOffset":9007199254740993,"full":true}')
    first.emit(new Uint8Array([1, 2, 3]))
    expect(ctx.port.posted[0]).toEqual({
      data: new Uint8Array([1, 2, 3]), backlog: true, generation: 1, deliveryId: 1,
    })
    ack(ctx.port, 1, 1)
    const second = dropAndReopen(ctx)
    expect(lastOpen(second).cursor).toEqual({ epoch: '0', offset: 0 })

    // Partial fields are malformed too, never a half-trusted cursor.
    second.emit(JSON.stringify({ t: 'backlog', name: 's1', epoch: '7' }))
    second.emit(new Uint8Array([4]))
    expect(ctx.port.posted[1]).toEqual({
      data: new Uint8Array([4]), backlog: true, generation: 2, deliveryId: 2,
    })
    ack(ctx.port, 2, 2)
    const third = dropAndReopen(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '0', offset: 0 })
  })

  it('swallows a delta whose frame length contradicts the announcement and forces full', () => {
    const ctx = committedCtx('7', 100)
    const second = dropAndReopen(ctx)
    second.emit(backlogMarker('s1', '7', 104, false))
    second.emit(new Uint8Array([1, 2, 3])) // announced 4 gap bytes, sent 3
    expect(ctx.port.posted.length).toBe(1) // only the gen-1 full frame
    expect(second.closed).toBe(true)

    vi.advanceTimersByTime(30_000)
    const third = current(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '0', offset: 0 })
    third.emit(backlogMarker('s1', '7', 104, true))
    third.emit(new Uint8Array([1, 2, 3, 4]))
    expect(ctx.port.posted[1]).toEqual({
      data: new Uint8Array([1, 2, 3, 4]), backlog: true, generation: 3, deliveryId: 2,
    })
  })

  it('late callbacks from a replaced socket cannot inject frames, close its replacement, or commit', () => {
    const ctx = committedCtx('7', 100)
    const first = ctx.sockets[0]!
    const second = dropAndReopen(ctx) // gen 2, presents {7,100}
    second.emit(backlogMarker('s1', '7', 104, false))
    second.emit(new Uint8Array([1, 2, 3, 4]))
    ack(ctx.port, 2, 2) // committed 104
    const postedBefore = ctx.port.posted.length

    // Everything the replaced socket still delivers is ignored.
    first.emit(backlogMarker('s1', '7', 999, true))
    first.emit(new Uint8Array([8, 8, 8]))
    first.close()
    expect(ctx.port.posted.length).toBe(postedBefore)
    expect(second.closed).toBe(false)

    // The replacement socket is unaffected and keeps streaming.
    second.emit(new Uint8Array([5]))
    expect(ctx.port.posted[postedBefore]).toEqual({
      data: new Uint8Array([5]), generation: 2, deliveryId: 3,
    })

    // Stale-generation and unknown-id acks cannot commit delivery 3;
    // dropping now must therefore force a full reset, not resume at 105.
    ack(ctx.port, 1, 3)
    ctx.port.fromRenderer({ generation: 2, deliveryId: 99999, parsed: true })
    ctx.port.fromRenderer({ generation: 2, deliveryId: 3, parsed: false })
    const third = dropAndReopen(ctx)
    expect(lastOpen(third).cursor).toEqual({ epoch: '0', offset: 0 })
  })

  it('bounds unacked deliveries: a non-acking renderer recycles the socket to a full replay', () => {
    const ctx = committedCtx('7', 10)
    const first = ctx.sockets[0]!
    for (let i = 0; i < MAX_PENDING_PANE_DELIVERIES; i++) first.emit(new Uint8Array([1]))
    expect(ctx.port.posted.length).toBe(1 + MAX_PENDING_PANE_DELIVERIES)
    expect(first.closed).toBe(false)

    first.emit(new Uint8Array([1])) // exceeds the bound: dropped, socket recycled
    expect(ctx.port.posted.length).toBe(1 + MAX_PENDING_PANE_DELIVERIES)
    expect(first.closed).toBe(true)
    first.emit(new Uint8Array([1])) // poisoned socket: still nothing posted
    expect(ctx.port.posted.length).toBe(1 + MAX_PENDING_PANE_DELIVERIES)

    vi.advanceTimersByTime(30_000)
    const second = current(ctx)
    expect(lastOpen(second).cursor).toEqual({ epoch: '0', offset: 0 })
  })

  it('drops input while disconnected and never replays it after reconnect', () => {
    const ctx = committedCtx('7', 10)
    const first = ctx.sockets[0]!
    first.sent.length = 0
    first.close()
    ctx.port.fromRenderer({ data: new Uint8Array([97]) }) // 'a' into a dead socket
    expect(first.sent).toEqual([])

    vi.advanceTimersByTime(30_000)
    const second = ctx.sockets[ctx.sockets.length - 1]!
    ctx.port.fromRenderer({ data: new Uint8Array([98]) }) // 'b' while CONNECTING
    second.open()
    // Only the open went out — neither dropped keystroke is replayed.
    expect(second.sent).toEqual([
      JSON.stringify({ t: 'open', name: 's1', cursor: { epoch: '7', offset: 10 } }),
    ])
    ctx.port.fromRenderer({ data: new Uint8Array([99]) }) // 'c' on the healthy socket
    expect(second.sent[1]).toEqual(new Uint8Array([99]))
  })

  it('forwards the host grid again on the replacement socket after a drop', () => {
    const ctx = committedCtx('7', 10)
    const grid = JSON.stringify({ t: 'sessions', sessions: [{ name: 's1', cols: 100, rows: 40 }] })
    ctx.sockets[0]!.emit(grid)
    expect(ctx.port.posted[ctx.port.posted.length - 1]).toEqual({ hostGrid: { cols: 100, rows: 40 } })

    const second = dropAndReopen(ctx)
    second.emit(grid)
    expect(ctx.port.posted[ctx.port.posted.length - 1]).toEqual({ hostGrid: { cols: 100, rows: 40 } })
  })

  it('reconnects with jittered exponential backoff and resets after a healthy marker', () => {
    vi.useFakeTimers() // rand()===0 (beforeEach): delays are 125, 250, 500, ...
    const ctx = paneCtx()
    const s0 = current(ctx)
    expect(ctx.sockets.length).toBe(1)

    s0.close()
    vi.advanceTimersByTime(124)
    expect(ctx.sockets.length).toBe(1)
    vi.advanceTimersByTime(1)
    expect(ctx.sockets.length).toBe(2)

    // Second consecutive failure (never opened, no marker): doubled delay.
    ctx.sockets[1]!.close()
    vi.advanceTimersByTime(249)
    expect(ctx.sockets.length).toBe(2)
    vi.advanceTimersByTime(1)
    expect(ctx.sockets.length).toBe(3)

    // A consumed backlog marker proves the upstream healthy again.
    const s2 = ctx.sockets[2]!
    s2.open()
    s2.emit(JSON.stringify({ t: 'backlog', name: 's1' }))
    s2.emit(new Uint8Array([1]))
    s2.close()
    vi.advanceTimersByTime(124)
    expect(ctx.sockets.length).toBe(3)
    vi.advanceTimersByTime(1)
    expect(ctx.sockets.length).toBe(4)
  })
})

describe('PiPaneLink', () => {
  it('opens an event-only Pi stream, routes semantic events, and sends commands as JSON', () => {
    const socket = new FakeSocket()
    const port = new FakePort()
    const link = new PiPaneLink('pi', () => socket, port)
    socket.open()
    expect(socket.sent).toEqual([JSON.stringify({ t: 'piOpen', name: 'pi' })])

    socket.emit(JSON.stringify({ t: 'piEvent', name: 'pi', seq: 4, event: { kind: 'agent_start' } }))
    expect(port.posted).toEqual([{
      msg: { kind: 'PiEvent', name: 'pi', seq: 4, event: { kind: 'agent_start' } },
    }])

    port.fromRenderer({ command: { kind: 'Prompt', message: 'hello', delivery: 'steer' } })
    port.fromRenderer({ command: { kind: 'PromptWithAttachments', requestId: 'prompt-1', message: '', delivery: 'now', attachments: ['att-1'] } })
    port.fromRenderer({ command: { kind: 'UploadBegin', requestId: 'begin-1', filename: 'notes.bin', mimeType: 'application/octet-stream', size: 3 } })
    port.fromRenderer({ command: { kind: 'UploadChunk', requestId: 'chunk-1', attachmentId: 'att-1', offset: 0, data: 'YWJj' } })
    port.fromRenderer({ command: { kind: 'UploadFinish', requestId: 'finish-1', attachmentId: 'att-1' } })
    port.fromRenderer({ command: { kind: 'UploadCancel', requestId: 'cancel-1', attachmentId: 'att-1' } })
    port.fromRenderer({ command: { kind: 'SubagentStatus', requestId: 'status-1' } })
    port.fromRenderer({ command: { kind: 'SubagentTranscript', requestId: 'transcript-1', runId: 'run-1', index: 2 } })
    port.fromRenderer({ command: { kind: 'SubagentControl', requestId: 'control-1', action: 'steer', runId: 'run-1', message: 'continue' } })
    port.fromRenderer({ command: { kind: 'Abort' } })
    expect(socket.sent.slice(1)).toEqual([
      JSON.stringify({ t: 'piPrompt', name: 'pi', message: 'hello', delivery: 'steer' }),
      JSON.stringify({ t: 'piPromptWithAttachments', name: 'pi', requestId: 'prompt-1', message: '', delivery: 'now', attachments: ['att-1'] }),
      JSON.stringify({ t: 'piUploadBegin', name: 'pi', requestId: 'begin-1', filename: 'notes.bin', mimeType: 'application/octet-stream', size: 3 }),
      JSON.stringify({ t: 'piUploadChunk', name: 'pi', requestId: 'chunk-1', attachmentId: 'att-1', offset: 0, data: 'YWJj' }),
      JSON.stringify({ t: 'piUploadFinish', name: 'pi', requestId: 'finish-1', attachmentId: 'att-1' }),
      JSON.stringify({ t: 'piUploadCancel', name: 'pi', requestId: 'cancel-1', attachmentId: 'att-1' }),
      JSON.stringify({ t: 'piSubagentStatus', name: 'pi', requestId: 'status-1' }),
      JSON.stringify({ t: 'piSubagentTranscript', name: 'pi', requestId: 'transcript-1', runId: 'run-1', index: 2 }),
      JSON.stringify({ t: 'piSubagentControl', name: 'pi', requestId: 'control-1', action: 'steer', runId: 'run-1', message: 'continue' }),
      JSON.stringify({ t: 'piAbort', name: 'pi' }),
    ])

    link.close()
    expect(port.closed).toBe(true)
    expect(socket.sent.at(-1)).toBe(JSON.stringify({ t: 'piClose', name: 'pi' }))
  })

  it('ignores PTY bytes and semantic events for a different Pi session', () => {
    const socket = new FakeSocket()
    const port = new FakePort()
    new PiPaneLink('pi', () => socket, port)
    socket.open()
    socket.emit(new Uint8Array([1, 2]))
    socket.emit(JSON.stringify({ t: 'piEvent', name: 'other', seq: 1, event: { kind: 'agent_start' } }))
    expect(port.posted).toEqual([])
  })
})

describe('ControlLink', () => {
  it('shows a cached snapshot without granting writes and requires a full fresh list to resume', () => {
    const socket = new FakeSocket()
    const events: unknown[] = []
    const link = new ControlLink(() => socket, (ev) => events.push(ev))
    socket.open()
    const sessions = [{ name: 's' }]
    const snapshot = (upstreamFresh: unknown): void =>
      socket.emit(JSON.stringify({ t: 'sessions', sessions, upstreamFresh }))
    snapshot(false)
    expect(link.ready).toBe(false)
    expect(events).toContainEqual({ status: 'upstream-lost' })
    expect(events).toContainEqual({ frame: { type: 'control', msg: { kind: 'Sessions', sessions } } })
    expect(events).not.toContainEqual({ status: 'connected' })
    link.send({ t: 'create', name: 'offline' })
    snapshot(true)
    expect(link.hasTarget('s')).toBe(true)
    socket.emit('{"t":"upstream","fresh":false}')
    expect(link.hasTarget('s')).toBe(false)
    socket.emit('{"t":"upstream","fresh":true}')
    snapshot('invalid')
    snapshot(undefined)
    link.send({ t: 'kill', name: 's' })
    expect(socket.sent).toEqual([])
    snapshot(true)
    link.send({ t: 'kill', name: 's' })
    expect(socket.sent.map(m => JSON.parse(String(m)))).toEqual([{ t: 'kill', name: 's' }])
  })


  it('rejects vanished targets and stale notifications across socket generations', () => {
    vi.useFakeTimers()
    const first = new FakeSocket(), second = new FakeSocket()
    const sockets = [first, second]
    const link = new ControlLink(() => sockets.shift()!, () => {})
    const list = JSON.stringify({ t: 'sessions', sessions: [{ name: 's' }] })
    first.open()
    first.emit(list)
    first.close()
    link.send({ t: 'create', name: 'dropped' })
    vi.advanceTimersByTime(2000)
    second.open()
    first.emit(list)
    link.send({ t: 'kill', name: 's' })
    second.emit(JSON.stringify({ t: 'sessions', sessions: [] }))
    link.send({ t: 'kill', name: 's' })
    second.emit(list)
    second.emit(JSON.stringify({ t: 'error', msg: 'daemon unreachable' }))
    link.send({ t: 'kill', name: 's' })
    expect(second.sent).toEqual([])
    second.emit(list)
    link.send({ t: 'kill', name: 's' })
    expect(second.sent).toEqual([JSON.stringify({ t: 'kill', name: 's' })])
  })

  it('does not reconnect a pane disposed during the retry delay', () => {
    vi.useFakeTimers()
    const socket = new FakeSocket()
    const connect = vi.fn(() => socket)
    const link = new PaneLink('s', connect, new FakePort(), () => {})
    socket.open()
    socket.close()
    link.close()
    vi.advanceTimersByTime(2000)
    expect(connect).toHaveBeenCalledTimes(1)
  })

  it('rejects offline mutations and sends only explicit actions after the list arrives', () => {
    const socket = new FakeSocket()
    const link = new ControlLink(() => socket, () => {})
    link.send({ t: 'kill', name: 's' })
    link.send({ t: 'suspend', name: 's' })
    expect(socket.sent).toEqual([])

    socket.open()
    expect(socket.sent).toEqual([])
    link.send({ t: 'kill', name: 's' })
    expect(socket.sent).toEqual([])
    socket.emit(JSON.stringify({ t: 'sessions', sessions: [{ name: 's' }] }))
    expect(socket.sent).toEqual([])
    link.send({ t: 'kill', name: 's' })
    link.send({ t: 'suspend', name: 's' })
    expect(socket.sent).toEqual([
      JSON.stringify({ t: 'kill', name: 's' }),
      JSON.stringify({ t: 'suspend', name: 's' }),
    ])
  })

  it('dispatches title acknowledgements and create acks as onDaemonEvent frames', () => {
    const events: unknown[] = []
    const socket = new FakeSocket()
    new ControlLink(() => socket, (ev) => events.push(ev))
    socket.open()
    events.length = 0
    socket.emit(JSON.stringify({ t: 'created', name: 's' }))
    socket.emit(JSON.stringify({ t: 'titleSet', name: 's', title: 'Build' }))
    expect(events).toEqual([
      { frame: { type: 'control', msg: { kind: 'Created', name: 's' } } },
      { frame: { type: 'control', msg: { kind: 'TitleSet', name: 's', title: 'Build' } } },
    ])
  })

  it('dispatches sessions/error/activity/memory/pressure as onDaemonEvent frames', () => {
    const events: unknown[] = []
    const socket = new FakeSocket()
    new ControlLink(() => socket, (ev) => events.push(ev))
    socket.open()
    events.length = 0 // drop the 'connected' status event

    socket.emit(JSON.stringify({ t: 'sessions', sessions: [{ name: 's' }] }))
    socket.emit(JSON.stringify({ t: 'error', msg: 'oops' }))
    socket.emit(JSON.stringify({ t: 'activity', name: 's' }))
    socket.emit(JSON.stringify({ t: 'memory', name: 's', rss_kb: 9, growing: true }))
    socket.emit(JSON.stringify({ t: 'memoryPressure', level: 'critical', current_kb: 7, budget_kb: 8, blocked: false }))

    expect(events).toEqual([
      { frame: { type: 'control', msg: { kind: 'Sessions', sessions: [{ name: 's' }] } } },
      { status: 'connected' },
      { frame: { type: 'control', msg: { kind: 'Error', msg: 'oops' } } },
      { frame: { type: 'control', msg: { kind: 'Activity', name: 's' } } },
      { frame: { type: 'control', msg: { kind: 'MemoryStat', name: 's', rss_kb: 9, growing: true } } },
      { frame: { type: 'control', msg: { kind: 'MemoryPressure', level: 'critical', current_kb: 7, budget_kb: 8, blocked: false } } },
    ])
  })

  it('never dispatches on exit or backlog (pane-only, never delivered here anyway)', () => {
    const events: unknown[] = []
    const socket = new FakeSocket()
    new ControlLink(() => socket, (ev) => events.push(ev))
    socket.open()
    events.length = 0

    socket.emit(JSON.stringify({ t: 'exit', name: 's', code: 0 }))
    socket.emit(JSON.stringify({ t: 'backlog', name: 's' }))
    expect(events).toEqual([])
  })

  it('pairs a dumpBacklog reply\'s marker + binary into a Backlog event, FIFO across concurrent dumps', () => {
    const events: unknown[] = []
    const socket = new FakeSocket()
    const link = new ControlLink(() => socket, (ev) => events.push(ev))
    socket.open()
    events.length = 0

    socket.emit(JSON.stringify({ t: 'sessions', sessions: [{ name: 'a' }, { name: 'b' }] }))
    events.length = 0
    link.send({ t: 'dumpBacklog', name: 'a' })
    link.send({ t: 'dumpBacklog', name: 'b' })
    socket.emit(JSON.stringify({ t: 'backlogReply', name: 'a' }))
    socket.emit(new Uint8Array([1]))
    socket.emit(JSON.stringify({ t: 'backlogReply', name: 'b' }))
    socket.emit(new Uint8Array([2]))

    expect(events).toEqual([
      { frame: { type: 'control', msg: { kind: 'Backlog', name: 'a', data: new Uint8Array([1]) } } },
      { frame: { type: 'control', msg: { kind: 'Backlog', name: 'b', data: new Uint8Array([2]) } } },
    ])
  })
})

describe('createAmber', () => {
  function deps(overrides: Partial<AmberDeps> = {}): AmberDeps {
    return {
      connectSocket: () => new FakeSocket(),
      newChannel: () => ({ port1: new FakePort(), port2: {} }),
      postPanePort: () => {},
      clipboard: { writeText: () => Promise.resolve(), readText: () => Promise.resolve('clip') },
      pasteImage: () => Promise.resolve('/tmp/x.png'),
      home: '/home/x',
      machineName: 'teapot-dev',
      softwareGl: false,
      layoutGet: () => Promise.resolve({ text: null, version: null }),
      layoutSave: () => Promise.resolve({ ok: true, version: null }),
      usageApi: () => Promise.resolve({ providers: [] }),
      routerApi: silentRouterApi(),
      browserApi: silentBrowserApi(),
      ...overrides,
    }
  }

  function silentBrowserApi(): BrowserApi {
    return {
      context: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
      command: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
      recovery: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
      snapshot: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
      importWorkspace: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
      frame: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
    }
  }

  function silentRouterApi(): RouterApi {
    return {
      status: async () => JSON.stringify({ managed: true, unit: 'inactive', port: 7719, error: 'router unreachable' }),
      action: async () => ({ ok: false, error: 'router unreachable' }),
      slots: async () => ({ ok: false, error: 'router unreachable', slots: [] }),
      saveSlots: async () => ({ ok: false, error: 'router unreachable' }),
      revealKey: async () => '',
      logTail: async () => '',
    }
  }

  it('exposes homeDir, machineName and softwareGl straight from deps', () => {
    const amber = createAmber(deps({ home: '/home/y', machineName: 'amber-host', softwareGl: true }))
    expect(amber.homeDir).toBe('/home/y')
    expect(amber.machineName).toBe('amber-host')
    expect(amber.softwareGl).toBe(true)
  })

  it('exposes the semantic Pi chat entrypoint to the mobile web renderer', () => {
    const sockets: FakeSocket[] = []
    const posted: Array<{ session: string; mode?: 'terminal' | 'pi' }> = []
    const amber = createAmber(deps({
      connectSocket: () => { const socket = new FakeSocket(); sockets.push(socket); return socket },
      postPanePort: (session, _port, mode) => posted.push({ session, ...(mode === undefined ? {} : { mode }) }),
    }))
    amber.openPiPane('amber-1-1-0-pi')
    expect(posted).toEqual([{ session: 'amber-1-1-0-pi', mode: 'pi' }])
    sockets[1]!.open()
    expect(sockets[1]!.sent).toEqual([JSON.stringify({ t: 'piOpen', name: 'amber-1-1-0-pi' })])
  })

  it('openPane wires a real port through postPanePort and routes each pane to its own socket', () => {
    const sockets: FakeSocket[] = []
    const posted: { session: string; port2: unknown }[] = []
    const amber = createAmber(deps({
      connectSocket: () => { const s = new FakeSocket(); sockets.push(s); return s },
      postPanePort: (session, port2) => posted.push({ session, port2 }),
    }))
    amber.openPane('a')
    amber.openPane('b')
    expect(posted.map((p) => p.session)).toEqual(['a', 'b'])
    // index 0 is createAmber's own ControlLink socket, not a pane's.
    sockets[1]!.open()
    sockets[2]!.open()
    expect(sockets[1]!.sent).toEqual([JSON.stringify({ t: 'open', name: 'a', cursor: { epoch: '0', offset: 0 } })])
    expect(sockets[2]!.sent).toEqual([JSON.stringify({ t: 'open', name: 'b', cursor: { epoch: '0', offset: 0 } })])
  })

  it('a remounted pane presents a fresh epoch-0 cursor, never the dead terminal\'s watermark', () => {
    const sockets: FakeSocket[] = []
    const panePorts: FakePort[] = []
    const amber = createAmber(deps({
      connectSocket: () => { const s = new FakeSocket(); sockets.push(s); return s },
      newChannel: () => { const port1 = new FakePort(); panePorts.push(port1); return { port1, port2: {} } },
      postPanePort: () => {},
    }))
    amber.openPane('s1')
    const firstPane = sockets[1]!
    firstPane.open()
    firstPane.emit(JSON.stringify({ t: 'backlog', name: 's1', epoch: '7', endOffset: 10, full: true }))
    firstPane.emit(new Uint8Array([1]))
    panePorts[0]!.fromRenderer({ generation: 1, deliveryId: 1, parsed: true }) // committed {7,10}

    // Remount (unmount + fresh Pane): the new PaneLink must not inherit
    // the old terminal's cursor — its xterm is empty and needs the full
    // replay a delta would skip.
    amber.openPane('s1')
    const remounted = sockets[2]!
    remounted.open()
    expect(JSON.parse(String(remounted.sent[0]))).toEqual({
      t: 'open', name: 's1', cursor: { epoch: '0', offset: 0 },
    })
  })

  it('focusSession emits the explicit focus shape exactly once', () => {
    const socket = new FakeSocket()
    const amber = createAmber(deps({ connectSocket: () => socket }))
    socket.open()
    socket.emit(JSON.stringify({ t: 'sessions', sessions: [{ name: 'n' }, { name: 'live' }] }))
    socket.sent.length = 0
    amber.focusSession('live')
    expect(socket.sent).toEqual([JSON.stringify({ t: 'focus', name: 'live' })])
  })

  it('asks for tasks and passes an action on, or says why it did not', () => {
    const socket = new FakeSocket()
    const amber = createAmber(deps({ connectSocket: () => socket }))
    const events: unknown[] = []
    amber.onDaemonEvent((event) => events.push(event))
    const act = (pane: string): void => amber.taskAction!(8, { pane, pid: 12, start_time: 120, whole_tree: true, action: 'end' })
    const failed = (error: string): unknown =>
      ({ frame: { type: 'control', msg: { kind: 'TaskActionDone', request_id: 8, reached: 0, error } } })
    socket.open()
    amber.getTasks!(6, [], false)
    act('n')
    expect(socket.sent).toEqual([])
    expect(events).toEqual([failed("Amber isn't connected right now. Nothing was done.")])

    socket.emit(JSON.stringify({ t: 'sessions', sessions: [{ name: 'n' }] }))
    events.length = 0
    amber.getTasks!(7, ['n'], true)
    act('n')
    expect(socket.sent.map((text) => JSON.parse(String(text)))).toEqual([
      { t: 'tasks', id: 7, open: ['n'], history: true },
      { t: 'task-action', id: 8, name: 'n', pid: 12, startTime: 120, wholeTree: true, action: 'end' },
    ])
    expect(events).toEqual([])
    act('gone')
    expect(socket.sent).toHaveLength(2)
    expect(events).toEqual([failed('That pane is closed.')])
  })

  it('createSession/killSession/renameSession/suspendSession/resumeSession/dumpBacklog send the whitelist shapes', () => {
    const socket = new FakeSocket()
    const amber = createAmber(deps({ connectSocket: () => socket }))
    socket.open()
    socket.emit(JSON.stringify({ t: 'sessions', sessions: [{ name: 'n' }, { name: 'live' }] }))
    socket.sent.length = 0

    amber.createSession('n', '/cwd', 'shell')
    amber.killSession('n')
    amber.renameSession('n', 'm')
    amber.suspendSession('n')
    amber.resumeSession('n')
    amber.setSessionProtected('n', true)
    amber.resolvePause('n', 'stop-biggest-job', 7)
    amber.setPaneMemoryLimit('n', 6144)
    amber.setPaneMemoryLimit('n', null)
    amber.dumpBacklog('n')

    expect(socket.sent).toEqual([
      JSON.stringify({ t: 'create', name: 'n', cwd: '/cwd', kind: 'shell' }),
      JSON.stringify({ t: 'kill', name: 'n' }),
      JSON.stringify({ t: 'move', from: 'n', to: 'm' }),
      JSON.stringify({ t: 'suspend', name: 'n' }),
      JSON.stringify({ t: 'resume', name: 'n' }),
      JSON.stringify({ t: 'set-protected', name: 'n', protected: true }),
      JSON.stringify({ t: 'resolve-pause', name: 'n', action: 'stop-biggest-job', since: 7 }),
      JSON.stringify({ t: 'set-memory-limit', name: 'n', mb: 6144 }),
      JSON.stringify({ t: 'set-memory-limit', name: 'n', mb: null }),
      JSON.stringify({ t: 'dumpBacklog', name: 'n' }),
    ])
    // None of the whitelist ever includes a resize — the daemon-facing gate
    // (`map_browser_msg`) is Rust-side tested; this locks the shim never even
    // tries.
    for (const raw of socket.sent) {
      expect(JSON.parse(raw as string).t).not.toBe('resize')
    }
  })

  it('listClosedSessions/reopenClosedSession/forgetClosedSession send the closed-history shapes', () => {
    const socket = new FakeSocket()
    const amber = createAmber(deps({ connectSocket: () => socket }))
    socket.open()
    socket.emit(JSON.stringify({ t: 'sessions', sessions: [{ name: 'n' }, { name: 'live' }] }))
    socket.sent.length = 0
    amber.listClosedSessions?.()
    amber.reopenClosedSession?.('ab'.repeat(16), 'amber-1-1-0-a')
    amber.forgetClosedSession?.('ab'.repeat(16))
    expect(socket.sent).toEqual([
      JSON.stringify({ t: 'listClosed' }),
      JSON.stringify({ t: 'reopenClosed', id: 'ab'.repeat(16), name: 'amber-1-1-0-a' }),
      JSON.stringify({ t: 'forgetClosed', id: 'ab'.repeat(16) }),
    ])
    for (const raw of socket.sent) {
      expect(JSON.parse(raw as string).t).not.toBe('resize')
    }
  })

  it('setSessionTitle sends a title and supports clearing', () => {
    const socket = new FakeSocket()
    const amber = createAmber(deps({ connectSocket: () => socket }))
    socket.open()
    socket.emit(JSON.stringify({ t: 'sessions', sessions: [{ name: 'n' }, { name: 'live' }] }))
    socket.sent.length = 0
    amber.setSessionTitle('n', 'Build monitor')
    amber.setSessionTitle('n', null)
    expect(socket.sent).toEqual([
      JSON.stringify({ t: 'set-title', name: 'n', title: 'Build monitor' }),
      JSON.stringify({ t: 'set-title', name: 'n', title: null }),
    ])
  })

  it('clipboardWrite/clipboardRead delegate to the injected clipboard, no server round trip', async () => {
    const writes: string[] = []
    const amber = createAmber(deps({
      clipboard: { writeText: (t) => { writes.push(t); return Promise.resolve() }, readText: () => Promise.resolve('hi') },
    }))
    amber.clipboardWrite('hello')
    await Promise.resolve()
    expect(writes).toEqual(['hello'])
    await expect(amber.clipboardRead()).resolves.toBe('hi')
  })

  it('pasteImage delegates to the injected upload with session and file', async () => {
    const upload = vi.fn(async () => '/tmp/amber-clip-remote.png')
    const amber = createAmber(deps({ pasteImage: upload }))
    const file = new File([new Uint8Array(10)], 'paste.png', { type: 'image/png' })
    await expect(amber.pasteImage!('amber-1-1-0-aa', file)).resolves.toBe('/tmp/amber-clip-remote.png')
    expect(upload).toHaveBeenCalledWith('amber-1-1-0-aa', file)
  })

  it('loadLayout/saveLayout are a thin passthrough to the injected HTTP hooks', async () => {
    const layoutGet = vi.fn(() => Promise.resolve({ text: '{"a":1}', version: 'v1' }))
    const layoutSave = vi.fn((text: string, version: string | null) =>
      Promise.resolve({ ok: true as const, version: text + version }))
    const amber = createAmber(deps({ layoutGet, layoutSave }))

    await expect(amber.loadLayout()).resolves.toEqual({ text: '{"a":1}', version: 'v1' })
    await expect(amber.saveLayout('{"b":2}', 'v1')).resolves.toEqual({ ok: true, version: '{"b":2}v1' })
    expect(layoutSave).toHaveBeenCalledWith('{"b":2}', 'v1')
  })

  it('surfaces a saveLayout conflict verbatim (the caller merges, not this file)', async () => {
    const layoutSave = vi.fn(() =>
      Promise.resolve({ conflict: true as const, text: 'on-disk', version: 'v2' }))
    const amber = createAmber(deps({ layoutSave }))
    await expect(amber.saveLayout('mine', 'v1')).resolves.toEqual({ conflict: true, text: 'on-disk', version: 'v2' })
  })

  it('every §7/native-dialog stub rejects visibly instead of silently resolving', () => {
    const amber = createAmber(deps())
    const stubs: Array<() => unknown> = [
      () => amber.saveWorkspaceFile('{}', 'x.amberws'),
      () => amber.openWorkspaceFile(),
      () => amber.pickFolder(),
      () => amber.revealPath('/x'),
      () => amber.editorOpenDialog(),
      () => amber.editorRead('/x'),
      () => amber.editorSave('/x', 't', null),
      () => amber.editorSaveDialog('x', 't'),
      () => amber.editorDraftWrite('p', 't'),
      () => amber.editorDraftRead('p'),
      () => amber.editorDraftClear('p'),
      () => amber.editorInlineImages('/x', '<p></p>'),
      () => amber.claudeNames([]),
    ]
    for (const call of stubs) {
      expect(call, `${call.toString()} did not throw`).toThrow('not available in the web build')
    }
  })

  it('resolvePath declines to null instead of throwing (hot path: every mouse selection)', async () => {
    const amber = createAmber(deps())
    await expect(amber.resolvePath('/', 'x')).resolves.toBeNull()
  })

  it('routerStatus is managed so the hosted desktop view shows the pill', async () => {
    const amber = createAmber(deps({
      usageApi: () => Promise.resolve({ providers: [] }),
      routerApi: {
        status: async () => JSON.stringify({
          managed: true,
          unit: 'active',
          port: 7719,
          url: 'http://127.0.0.1:7719/v1',
          has_token: true,
          pi: 'installed',
          alias: 'auto',
          slots: [{ id: 'a', name: 'alpha', base_url: 'http://x', model: 'm', enabled: true, has_key: true, key_hint: '••••1111' }],
          keys: [],
        }),
        action: async () => ({ ok: true }),
        slots: async () => ({ ok: true, slots: [] }),
        saveSlots: async () => ({ ok: true }),
        revealKey: async () => '',
        logTail: async () => '',
      },
    }))
    const s = await amber.routerStatus()
    expect(s.managed).toBe(true)
    expect(s.unit).toBe('active')
    expect(s.hasToken).toBe(true)
    expect(s.slots[0]?.hasKey).toBe(true)
    expect(JSON.stringify(s).toLowerCase()).not.toContain('api_key')
  })

  it('routerAction and saveSlots go through the injected API', async () => {
    const calls: unknown[] = []
    const amber = createAmber(deps({
      usageApi: () => Promise.resolve({ providers: [] }),
      routerApi: {
        status: async () => '{}',
        action: async (action) => { calls.push(['action', action]); return { ok: true } },
        slots: async () => ({ ok: true, slots: [] }),
        saveSlots: async (slots) => { calls.push(['save', slots]); return { ok: true } },
        revealKey: async (name) => { calls.push(['key', name]); return 'sk-secret' },
        logTail: async () => 'log',
      },
    }))
    await expect(amber.routerAction('start')).resolves.toEqual({ ok: true })
    await expect(amber.routerSaveSlots([{ id: 'a' } as never])).resolves.toEqual({ ok: true })
    await expect(amber.routerRevealKey('alpha')).resolves.toBe('sk-secret')
    await expect(amber.routerLogTail()).resolves.toBe('log')
    expect(calls).toEqual([
      ['action', 'start'],
      ['save', [{ id: 'a' }]],
      ['key', 'alpha'],
    ])
  })

  it('browserCommand uses the injected host proxy and fans association to listeners', async () => {
    const calls: unknown[] = []
    const associations: unknown[] = []
    const events: unknown[] = []
    const amber = createAmber(deps({
      browserApi: {
        context: async (value) => { calls.push(['context', value]); return { ok: true, workspace: 1, tab: 2, browserId: null } },
        command: async (value, context) => {
          calls.push(['command', value, context])
          return {
            ok: true,
            result: { id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', presentation: 'remote' },
            association: { kind: 'association', ws: 1, tab: 2, browser: { id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', width: 420, collapsed: false } },
            events: [{ kind: 'event', event: { type: 'runtime', id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' } }],
          }
        },
        recovery: async () => ({ ok: true, result: [] }),
        snapshot: async () => ({ ok: true, result: {} }),
        importWorkspace: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
        frame: async () => ({ ok: false, error: 'BROWSER_HOST_UNAVAILABLE' }),
      },
    }))
    const onAssociation = amber.onBrowserAssociation
    const onEvent = amber.onTabBrowserEvent
    if (onAssociation) onAssociation((value) => { associations.push(value) })
    if (onEvent) onEvent((value) => { events.push(value) })
    const setContext = amber.setBrowserContext
    expect(setContext).toBeTypeOf('function')
    await expect(setContext!({ workspace: 1, tab: 2, collapsed: false })).resolves.toMatchObject({ ok: true })
    await expect(amber.browserCommand({ type: 'open' })).resolves.toMatchObject({
      ok: true,
      result: { id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', presentation: 'remote' },
    })
    expect(calls).toEqual([
      ['context', { workspace: 1, tab: 2, collapsed: false }],
      ['command', { type: 'open' }, { workspace: 1, tab: 2, collapsed: false }],
    ])
    expect(associations).toEqual([{ ws: 1, tab: 2, browser: { id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', width: 420, collapsed: false } }])
    expect(events).toEqual([{ type: 'runtime', id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' }])
  })
})
