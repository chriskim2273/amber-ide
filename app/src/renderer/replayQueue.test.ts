import { beforeAll, describe, expect, it } from 'vitest'
import { ReplayQueue, REPLAY_SLICE_BYTES, type ReplayQueueHost } from './replayQueue'
import { Router, type PortLike } from '../client/router'
import { settleReplayForRunState } from './terminalModes'
import type { Frame } from '../shared/proto'
import type { Terminal } from '@xterm/xterm'

/** xterm's browser bundle references `self` while loading (see terminalModes.test.ts). */
beforeAll(() => {
  Object.assign(globalThis, { self: globalThis })
})

const enc = (s: string): Uint8Array => new TextEncoder().encode(s)

function joined(chunks: Uint8Array[]): Uint8Array {
  const out = new Uint8Array(chunks.reduce((n, c) => n + c.length, 0))
  let at = 0
  for (const c of chunks) { out.set(c, at); at += c.length }
  return out
}

class FakeHost implements ReplayQueueHost {
  writes: Uint8Array[] = []
  fed: Uint8Array[] = []
  events: string[] = []
  resets = 0
  settles = 0
  /** 'sync' completes each write inline; 'manual' holds the callback. */
  mode: 'sync' | 'manual' = 'sync'
  nowStepMs = 0
  private pendingCb: (() => void) | null = null

  write(data: Uint8Array, done: () => void): void {
    this.writes.push(Uint8Array.from(data))
    this.events.push('write')
    if (this.mode === 'sync') done()
    else this.pendingCb = done
  }

  /** Complete the currently outstanding write, if any. */
  flush(): void {
    const cb = this.pendingCb
    this.pendingCb = null
    cb?.()
  }

  get hasPendingWrite(): boolean {
    return this.pendingCb !== null
  }

  feedKeys(data: Uint8Array): void {
    this.fed.push(Uint8Array.from(data))
    this.events.push('feed')
  }

  resetTerminal(): void {
    this.resets += 1
    this.events.push('reset')
  }

  settle(): void {
    this.settles += 1
    this.events.push('settle')
  }
}

function makeQueue(host: FakeHost, opts: { sliceBytes?: number; budgetMs?: number; now?: () => number; schedule?: (cb: () => void) => void; trimLeadingGraphics?: (d: Uint8Array) => Uint8Array } = {}) {
  const acks: Array<{ generation: number; deliveryId: number }> = []
  const queue = new ReplayQueue(host, {
    ...opts,
    onParsed: (generation, deliveryId) => { acks.push({ generation, deliveryId }); host.events.push('ack') },
  })
  return { queue, acks }
}

interface TermRig {
  term: Terminal
  queue: ReplayQueue
  held: Array<() => void>
  runState: string | undefined
}

/**
 * A real xterm wired the way Pane wires it (host settle and the
 * transition barrier both call settleReplayForRunState with the latest
 * run state), except each slice's queue callback is HELD until the test
 * releases it — so run-state changes can land between slices of one
 * logical write, exactly the mid-replay window Pane must survive.
 */
async function makeTermRig(): Promise<TermRig> {
  const { Terminal: Term } = await import('@xterm/xterm')
  const term = new Term({ cols: 40, rows: 6, allowProposedApi: true })
  const rig: TermRig = { term, queue: null as unknown as ReplayQueue, held: [], runState: 'claude' }
  const host: ReplayQueueHost = {
    write: (data, done) => { term.write(data, () => { rig.held.push(done) }) },
    feedKeys: () => {},
    resetTerminal: () => term.reset(),
    settle: () => settleReplayForRunState(term, rig.runState),
  }
  rig.queue = new ReplayQueue(host, { sliceBytes: 4 })
  return rig
}

async function waitForHeldWrite(rig: TermRig): Promise<void> {
  for (let guard = 0; guard < 1000 && rig.held.length === 0; guard++) {
    await new Promise((r) => setTimeout(r, 0))
  }
  expect(rig.held.length).toBe(1)
}

async function releaseHeldWrites(rig: TermRig): Promise<void> {
  for (let guard = 0; guard < 2000 && (rig.held.length > 0 || rig.queue.busy); guard++) {
    const cb = rig.held.shift()
    if (cb) cb()
    else await new Promise((r) => setTimeout(r, 0))
  }
  // Let xterm parse any settle escapes written synchronously at the end.
  await new Promise<void>((resolve) => { rig.term.write('', () => resolve()) })
}

describe('ReplayQueue', () => {
  it('slices at 32 KiB by default and preserves byte order', () => {
    const host = new FakeHost()
    const { queue, acks } = makeQueue(host)
    const payload = new Uint8Array(REPLAY_SLICE_BYTES + 1234)
    for (let i = 0; i < payload.length; i++) payload[i] = 97 + (i % 26)

    queue.enqueue({ data: payload, backlog: true, reset: true, generation: 1, deliveryId: 7 })

    expect(host.writes.map((w) => w.length)).toEqual([REPLAY_SLICE_BYTES, 1234])
    expect(joined(host.writes)).toEqual(payload)
    expect(host.resets).toBe(1)
    expect(host.settles).toBe(1)
    expect(acks).toEqual([{ generation: 1, deliveryId: 7 }])
    // Settle happens after the last parse, the ack after the settle.
    expect(host.events.slice(-2)).toEqual(['settle', 'ack'])
  })

  it('produces identical bytes and key feeds at every slice size', () => {
    // UTF-8, CSI, OSC and Kitty sequences that slice boundaries can cut.
    const payload = joined([
      enc('héllo '),
      enc('\x1b[1;31mRED\x1b[0m '),
      enc('\x1b]8;;https://example.com\x07link\x1b]8;;\x07 '),
      enc('\x1b_Ga=T,f=100,QUJD\x1b\\'),
      enc(' tail'),
    ])
    for (const sliceBytes of [1, 2, 3, 5, 7, 16, 1024, REPLAY_SLICE_BYTES]) {
      const host = new FakeHost()
      const { queue } = makeQueue(host, { sliceBytes })
      queue.enqueue({ data: payload, backlog: true, reset: true, generation: 1, deliveryId: 1 })
      expect(joined(host.writes)).toEqual(payload)
      expect(joined(host.fed)).toEqual(payload)
      expect(host.resets).toBe(1)
      expect(host.settles).toBe(1)
    }
  })

  it('trims a leading partial graphic once, however many slices follow', () => {
    const host = new FakeHost()
    let trimCalls = 0
    const { queue } = makeQueue(host, {
      sliceBytes: 2,
      trimLeadingGraphics: (d) => { trimCalls += 1; return d.subarray(6) },
    })
    const payload = enc('QUJD\x1b\\hello world')
    queue.enqueue({ data: payload, backlog: true, reset: true, generation: 1, deliveryId: 1 })

    expect(trimCalls).toBe(1)
    expect(host.resets).toBe(1)
    expect(host.events[0]).toBe('reset')
    expect(joined(host.writes)).toEqual(payload.subarray(6))
  })

  it('keeps exactly one write outstanding and live data behind a replay', () => {
    const host = new FakeHost()
    host.mode = 'manual'
    const { queue, acks } = makeQueue(host, { sliceBytes: 3 })
    queue.enqueue({ data: enc('AAAAAA'), backlog: true, reset: true, generation: 1, deliveryId: 1 })
    queue.enqueue({ data: enc('bb'), generation: 1, deliveryId: 2 })

    expect(host.writes).toHaveLength(1)
    while (host.hasPendingWrite) host.flush()

    expect(joined(host.writes)).toEqual(enc('AAAAAAbb'))
    expect(host.settles).toBe(1) // backlog only, not the live frame
    expect(acks).toEqual([
      { generation: 1, deliveryId: 1 },
      { generation: 1, deliveryId: 2 },
    ])
    expect(queue.busy).toBe(false)
    expect(queue.pendingCount).toBe(0)
  })

  it('yields when a synchronous turn exceeds the budget', () => {
    const host = new FakeHost()
    let nowMs = 0
    const scheduled: Array<() => void> = []
    const { queue } = makeQueue(host, {
      sliceBytes: 4,
      budgetMs: 4,
      now: () => nowMs,
      schedule: (cb) => { scheduled.push(cb) },
    })
    const inner = host.write.bind(host)
    host.write = (data, done) => { nowMs += 3; inner(data, done) }
    const payload = enc('0123456789abcdef0123456789')

    queue.enqueue({ data: payload, generation: 1, deliveryId: 1 })

    // The turn stopped at the budget instead of parsing everything inline.
    expect(scheduled.length).toBeGreaterThan(0)
    expect(joined(host.writes).length).toBeLessThan(payload.length)
    while (scheduled.length > 0) scheduled.shift()!()
    expect(joined(host.writes)).toEqual(payload)
  })

  it('acknowledges empty deltas and empty backlogs without touching the terminal', () => {
    const host = new FakeHost()
    const { queue, acks } = makeQueue(host)
    queue.enqueue({ data: new Uint8Array(0), generation: 1, deliveryId: 1 })
    queue.enqueue({ data: new Uint8Array(0), backlog: true, reset: true, generation: 1, deliveryId: 2 })

    expect(host.writes).toEqual([])
    expect(host.resets).toBe(0)
    expect(host.settles).toBe(0)
    expect(acks).toEqual([
      { generation: 1, deliveryId: 1 },
      { generation: 1, deliveryId: 2 },
    ])
  })

  it('never acknowledges a legacy untagged delivery', () => {
    const host = new FakeHost()
    const { queue, acks } = makeQueue(host, { sliceBytes: 2 })
    queue.enqueue({ data: enc('legacy!'), backlog: true, reset: true })

    expect(joined(host.writes)).toEqual(enc('legacy!'))
    expect(host.resets).toBe(1)
    expect(host.settles).toBe(1)
    expect(acks).toEqual([])
  })

  it('passes malformed graphics through byte-for-byte, then the typing behind it', () => {
    const host = new FakeHost()
    const { queue } = makeQueue(host, { sliceBytes: 3 })
    const payload = joined([enc('\x1b_Ga=T;i=99999999999999999999;;;;\x1b\\'), enc('still typing')])
    queue.enqueue({ data: payload, generation: 1, deliveryId: 1 })

    expect(joined(host.writes)).toEqual(payload)
    expect(host.settles).toBe(0)
  })

  it('drops stale generations silently', () => {
    const host = new FakeHost()
    const { queue, acks } = makeQueue(host)
    queue.enqueue({ data: enc('new'), generation: 2, deliveryId: 1 })
    queue.enqueue({ data: enc('old-bytes'), generation: 1, deliveryId: 9 })
    queue.enqueue({ data: enc('!'), generation: 2, deliveryId: 2 })

    expect(joined(host.writes)).toEqual(enc('new!'))
    expect(acks).toEqual([
      { generation: 2, deliveryId: 1 },
      { generation: 2, deliveryId: 2 },
    ])
  })

  it('supersedes an in-flight generation: its prefix is never acked or settled', () => {
    const host = new FakeHost()
    host.mode = 'manual'
    const { queue, acks } = makeQueue(host, { sliceBytes: 2 })
    queue.enqueue({ data: enc('AAAAAA'), backlog: true, reset: true, generation: 1, deliveryId: 1 })
    expect(host.writes).toHaveLength(1) // first slice issued, parse outstanding
    queue.enqueue({ data: enc('ZZ'), backlog: true, reset: true, generation: 2, deliveryId: 2 })

    while (host.hasPendingWrite) host.flush()

    // First slice of gen 1 was already issued and cannot be recalled; the
    // rest of it was dropped. Gen 2 reset after that barrier, then wrote.
    expect(joined(host.writes)).toEqual(enc('AAZZ'))
    expect(host.resets).toBe(2)
    expect(host.settles).toBe(1)
    expect(acks).toEqual([{ generation: 2, deliveryId: 2 }])
    const secondReset = host.events.indexOf('reset', 1)
    expect(host.events.indexOf('write')).toBeLessThan(secondReset)
  })

  it('invalidatePending forgets the generation lineage (port re-acquire)', () => {
    const host = new FakeHost()
    host.mode = 'manual'
    const { queue, acks } = makeQueue(host, { sliceBytes: 2 })
    queue.enqueue({ data: enc('AAAAAA'), backlog: true, reset: true, generation: 5, deliveryId: 50 })
    queue.invalidatePending()
    queue.enqueue({ data: enc('BB'), backlog: true, reset: true, generation: 1, deliveryId: 1 })

    while (host.hasPendingWrite) host.flush()

    expect(joined(host.writes)).toEqual(enc('AABB'))
    expect(acks).toEqual([{ generation: 1, deliveryId: 1 }])
    expect(host.settles).toBe(1)
  })

  it('mounted flow: router deliveries parse through the queue and ack only then', () => {
    // Wire the real Router to the queue the way Pane does: router-tagged
    // deliveries in, `{generation, deliveryId, parsed: true}` acks back out
    // of the queue's parse completion.
    const sent: Frame[] = []
    let frameCb: ((f: Frame) => void) | null = null
    const conn = {
      send: (f: Frame): void => { sent.push(f) },
      on: (e: 'frame' | 'open', cb: never) => { if (e === 'frame') frameCb = cb as (f: Frame) => void },
    }
    const host = new FakeHost()
    host.mode = 'manual'
    let ackToRouter: ((m: unknown) => void) | null = null
    let attachedOnce = false
    const queue = new ReplayQueue(host, {
      sliceBytes: 2,
      onParsed: (generation, deliveryId) => ackToRouter?.({ generation, deliveryId, parsed: true }),
    })
    const port: PortLike = {
      postMessage: (m) => {
        const msg = m as { data: Uint8Array; backlog?: boolean; generation?: number; deliveryId?: number }
        const reset = msg.backlog === true && msg.data.length > 0 && attachedOnce
        if (msg.backlog === true) attachedOnce = true
        queue.enqueue({ data: msg.data, backlog: msg.backlog === true, reset, generation: msg.generation, deliveryId: msg.deliveryId })
      },
      on: (_e, cb) => { ackToRouter = (m) => cb({ data: m }) },
      start: (): void => {},
      close: (): void => {},
    }
    const router = new Router(conn)
    router.attach('s', port)
    const lastResume = (): unknown => {
      for (let i = sent.length - 1; i >= 0; i--) {
        const f = sent[i] as { type: string; msg?: { kind: string; resume?: unknown } }
        if (f.type === 'control' && f.msg?.kind === 'Attach') return f.msg.resume
      }
      return undefined
    }
    const announce = (epoch: string, end: number, full: boolean): void =>
      frameCb?.({ type: 'control', msg: { kind: 'AttachBacklog', name: 's', epoch, end_offset: end, full } })
    const data = (s: string): void => frameCb?.({ type: 'data', session: 's', bytes: enc(s) })
    const drain = (): void => { while (host.hasPendingWrite) host.flush() }

    // Full replay: nothing is committable until the queue finishes parsing.
    announce('7', 100, true)
    data('hello')
    drain()
    expect(joined(host.writes)).toEqual(enc('hello'))
    expect(host.settles).toBe(1)
    router.reattachAll()
    expect(lastResume()).toEqual({ epoch: '7', offset: 100 })

    // Delta on the surviving terminal: appended, never reset, then acked.
    announce('7', 105, false)
    data('world')
    drain()
    expect(joined(host.writes)).toEqual(enc('helloworld'))
    expect(host.resets).toBe(0)
    expect(host.settles).toBe(1)
    router.reattachAll()
    expect(lastResume()).toEqual({ epoch: '7', offset: 105 })

    // A replay arriving behind a still-parsing delta stays behind it.
    announce('7', 108, false)
    data('!')
    data('??')
    drain()
    expect(joined(host.writes)).toEqual(enc('helloworld!??'))
  })

  it('runs a barrier after every slice of the in-flight write, before later deliveries', () => {
    const host = new FakeHost()
    host.mode = 'manual'
    const { queue, acks } = makeQueue(host, { sliceBytes: 2 })
    queue.enqueue({ data: enc('AAAAAA'), backlog: true, reset: true, generation: 1, deliveryId: 1 })
    expect(host.writes).toHaveLength(1) // first slice issued, parse held

    let barrierRuns = 0
    let barrierSaw: string | undefined
    queue.enqueueBarrier(() => {
      barrierRuns += 1
      barrierSaw = new TextDecoder().decode(joined(host.writes))
    })
    queue.enqueue({ data: enc('bb'), generation: 1, deliveryId: 2 })

    expect(barrierRuns).toBe(0)
    expect(queue.busy).toBe(true)
    host.flush() // first slice parsed; second issued and held
    expect(barrierRuns).toBe(0)

    while (host.hasPendingWrite) host.flush()

    expect(barrierRuns).toBe(1)
    // The barrier saw the whole logical write — and not the delivery behind it.
    expect(barrierSaw).toBe('AAAAAA')
    expect(joined(host.writes)).toEqual(enc('AAAAAAbb'))
    expect(host.settles).toBe(1)
    expect(acks).toEqual([
      { generation: 1, deliveryId: 1 },
      { generation: 1, deliveryId: 2 },
    ])
    expect(queue.busy).toBe(false)
    expect(queue.pendingCount).toBe(0)
  })

  it('runs a barrier immediately when the queue is idle', () => {
    const host = new FakeHost()
    const { queue } = makeQueue(host)
    let runs = 0
    queue.enqueueBarrier(() => { runs += 1 })
    expect(runs).toBe(1)
    expect(queue.busy).toBe(false)
  })

  it('drops a barrier superseded by a newer generation (no stale settle after the reset replay)', () => {
    const host = new FakeHost()
    host.mode = 'manual'
    const { queue, acks } = makeQueue(host, { sliceBytes: 2 })
    queue.enqueue({ data: enc('AAAAAA'), backlog: true, reset: true, generation: 1, deliveryId: 1 })
    let runs = 0
    queue.enqueueBarrier(() => { runs += 1 })
    queue.enqueue({ data: enc('ZZ'), backlog: true, reset: true, generation: 2, deliveryId: 2 })

    while (host.hasPendingWrite) host.flush()

    expect(runs).toBe(0)
    expect(joined(host.writes)).toEqual(enc('AAZZ'))
    expect(host.resets).toBe(2)
    expect(host.settles).toBe(1) // only the superseding replay settles
    expect(acks).toEqual([{ generation: 2, deliveryId: 2 }])
  })

  it('drops a barrier on invalidatePending (port replacement)', () => {
    const host = new FakeHost()
    host.mode = 'manual'
    const { queue, acks } = makeQueue(host, { sliceBytes: 2 })
    queue.enqueue({ data: enc('AAAAAA'), backlog: true, reset: true, generation: 5, deliveryId: 50 })
    let runs = 0
    queue.enqueueBarrier(() => { runs += 1 })
    queue.invalidatePending()
    queue.enqueue({ data: enc('BB'), backlog: true, reset: true, generation: 1, deliveryId: 1 })

    while (host.hasPendingWrite) host.flush()

    expect(runs).toBe(0)
    expect(joined(host.writes)).toEqual(enc('AABB'))
    expect(host.settles).toBe(1)
    expect(acks).toEqual([{ generation: 1, deliveryId: 1 }])
  })

  it('drops a barrier on dispose and refuses barriers afterwards', () => {
    const host = new FakeHost()
    host.mode = 'manual'
    const { queue, acks } = makeQueue(host, { sliceBytes: 2 })
    queue.enqueue({ data: enc('AAAAAA'), backlog: true, reset: true, generation: 1, deliveryId: 1 })
    let runs = 0
    queue.enqueueBarrier(() => { runs += 1 })
    queue.dispose()

    host.flush() // late parse callback for the already-issued slice
    queue.enqueueBarrier(() => { runs += 1 })
    queue.enqueue({ data: enc('more'), generation: 1, deliveryId: 2 })

    expect(runs).toBe(0)
    expect(host.writes).toHaveLength(1)
    expect(host.settles).toBe(0)
    expect(acks).toEqual([])
  })

  it('orders a run-state transition settle behind a sliced write on a real xterm (held callbacks)', async () => {
    // A live delta (not a backlog, so no backlog settle can mask the
    // barrier) whose later slices enter the alt screen and enable mouse
    // tracking. A settle fired synchronously when the TUI died — mid-
    // write — would be overwritten by those later slices.
    const rig = await makeTermRig()
    try {
      const payload = enc('\x1b[?1049h\x1b[?1003h\x1b[?1006hhello')
      rig.queue.enqueue({ data: payload, generation: 1, deliveryId: 1 })
      await waitForHeldWrite(rig) // first slice parsed by xterm, queue callback held

      // The TUI dies between slices: Pane queues its settle as a barrier,
      // the callback evaluating the latest run state and buffer.
      rig.runState = 'shell-fallback'
      let bufferAtBarrier: string | undefined
      rig.queue.enqueueBarrier(() => {
        bufferAtBarrier = rig.term.buffer.active.type
        settleReplayForRunState(rig.term, rig.runState)
      })
      expect(bufferAtBarrier).toBeUndefined()

      await releaseHeldWrites(rig)

      // At execution every slice had parsed (alt screen was up), then the
      // settle cleared it — later slices did not re-enable anything.
      expect(bufferAtBarrier).toBe('alternate')
      expect(rig.term.buffer.active.type).toBe('normal')
      expect(rig.term.modes.mouseTrackingMode).toBe('none')
    } finally {
      rig.term.dispose()
    }
  })

  it('preserves a live TUI when run state flips back to live before the barrier executes', async () => {
    const rig = await makeTermRig()
    try {
      const payload = enc('\x1b[?1049h\x1b[?1003h\x1b[?1006hhello')
      rig.queue.enqueue({ data: payload, generation: 1, deliveryId: 1 })
      await waitForHeldWrite(rig)

      // Death observed mid-write queues the settle...
      rig.runState = 'shell-fallback'
      rig.queue.enqueueBarrier(() => settleReplayForRunState(rig.term, rig.runState))
      // ...one slice parses...
      rig.held.shift()!()
      await waitForHeldWrite(rig)
      // ...then a relaunch flips back to live before the barrier runs.
      rig.runState = 'claude'

      await releaseHeldWrites(rig)

      // The barrier evaluated the LATEST state: the live TUI keeps its screen.
      expect(rig.term.buffer.active.type).toBe('alternate')
      expect(rig.term.modes.mouseTrackingMode).toBe('any')
    } finally {
      rig.term.dispose()
    }
  })

  it('preserves an unknown-state alternate screen when the barrier executes into it', async () => {
    const rig = await makeTermRig()
    try {
      const payload = enc('\x1b[?1049h\x1b[?1003h\x1b[?1006hhello')
      rig.queue.enqueue({ data: payload, generation: 1, deliveryId: 1 })
      await waitForHeldWrite(rig)

      rig.runState = 'shell-fallback'
      rig.queue.enqueueBarrier(() => settleReplayForRunState(rig.term, rig.runState))
      rig.held.shift()!()
      await waitForHeldWrite(rig)
      // Supervision goes unreported before the barrier runs: the actual
      // (alternate) buffer at execution must be preserved, not the
      // half-parsed buffer from when the transition was observed.
      rig.runState = undefined

      await releaseHeldWrites(rig)

      expect(rig.term.buffer.active.type).toBe('alternate')
      expect(rig.term.modes.mouseTrackingMode).toBe('any')
    } finally {
      rig.term.dispose()
    }
  })

  it('never acknowledges or settles after disposal', () => {
    const host = new FakeHost()
    host.mode = 'manual'
    const { queue, acks } = makeQueue(host, { sliceBytes: 2 })
    queue.enqueue({ data: enc('AAAA'), backlog: true, reset: true, generation: 1, deliveryId: 1 })
    queue.dispose()

    host.flush() // late parse callback for the already-issued slice
    queue.enqueue({ data: enc('more'), generation: 1, deliveryId: 2 })

    expect(host.writes).toHaveLength(1)
    expect(host.settles).toBe(0)
    expect(acks).toEqual([])
  })
})
