import { describe, it, expect, vi, afterEach } from 'vitest'
import {
  parseServerMsg, toDaemonEvent, ControlLink, PaneLink, PiPaneLink, createAmber,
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
    expect(socket.sent).toEqual([JSON.stringify({ t: 'open', name: 's1' })])

    socket.emit(JSON.stringify({ t: 'backlog', name: 's1' }))
    socket.emit(new Uint8Array([1, 2, 3]))
    socket.emit(new Uint8Array([4, 5]))
    expect(port.posted).toEqual([
      { data: new Uint8Array([1, 2, 3]), backlog: true },
      { data: new Uint8Array([4, 5]) },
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
    expect(sockets[1]!.sent).toEqual([JSON.stringify({ t: 'open', name: 's1' })])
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
    expect(sockets[1]!.sent).toEqual([JSON.stringify({ t: 'open', name: 'a' })])
    expect(sockets[2]!.sent).toEqual([JSON.stringify({ t: 'open', name: 'b' })])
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
    amber.dumpBacklog('n')

    expect(socket.sent).toEqual([
      JSON.stringify({ t: 'create', name: 'n', cwd: '/cwd', kind: 'shell' }),
      JSON.stringify({ t: 'kill', name: 'n' }),
      JSON.stringify({ t: 'move', from: 'n', to: 'm' }),
      JSON.stringify({ t: 'suspend', name: 'n' }),
      JSON.stringify({ t: 'resume', name: 'n' }),
      JSON.stringify({ t: 'set-protected', name: 'n', protected: true }),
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
