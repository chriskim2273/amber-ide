import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import {
  collectDumps, matchDumpError, recentCeilingBytes, fullWithinBudget,
  fullProjectionBytes, tailBytes, RECENT_TAIL_MAX_BYTES, type DumpResolver,
} from './dumps'

// A fake resolver registry mirroring the renderer's dumpResolvers map.
function harness() {
  const cbs = new Map<string, DumpResolver>()
  const requested: string[] = []
  const unregistered: Array<[string, DumpResolver]> = []
  return {
    request: (name: string) => { requested.push(name) },
    register: (name: string, cb: DumpResolver) => { cbs.set(name, cb) },
    // Identity-guarded like the renderer wiring: only the registered cb is removed.
    unregister: (name: string, cb: DumpResolver) => {
      unregistered.push([name, cb])
      if (cbs.get(name) === cb) cbs.delete(name)
    },
    // Simulate a daemon Backlog reply arriving for `name`.
    reply: (name: string, data: Uint8Array) => cbs.get(name)?.(data),
    // Simulate the daemon Error path for a pane that died mid-capture.
    fail: (name: string) => cbs.get(name)?.(null),
    cbs,
    requested,
    unregistered,
  }
}

describe('collectDumps', () => {
  beforeEach(() => vi.useFakeTimers())
  afterEach(() => vi.useRealTimers())

  it('empty names resolves immediately, empty result', async () => {
    const h = harness()
    await expect(collectDumps([], h.request, h.register, h.unregister)).resolves.toEqual({ dumps: {}, stragglers: [] })
    expect(h.requested).toEqual([])
  })

  it('resolves as soon as every reply lands (before timeout)', async () => {
    const h = harness()
    const p = collectDumps(['a', 'b'], h.request, h.register, h.unregister, 5000)
    expect(h.requested).toEqual(['a', 'b'])
    h.reply('a', new Uint8Array([1]))
    h.reply('b', new Uint8Array([2, 3]))
    const r = await p
    expect(r.stragglers).toEqual([])
    expect([...r.dumps['a']!]).toEqual([1])
    expect([...r.dumps['b']!]).toEqual([2, 3])
  })

  it('times out with stragglers; late reply ignored, resolver cleaned up', async () => {
    const h = harness()
    const p = collectDumps(['a', 'b'], h.request, h.register, h.unregister, 5000)
    h.reply('a', new Uint8Array([9]))
    vi.advanceTimersByTime(5000)
    const r = await p
    expect(r.stragglers).toEqual(['b'])
    expect([...r.dumps['a']!]).toEqual([9])
    // Straggler resolver was unregistered on timeout.
    expect(h.cbs.has('b')).toBe(false)
    // A late reply for 'b' is a no-op (does not mutate the already-resolved result).
    h.reply('b', new Uint8Array([7]))
    expect(r.dumps['b']).toBeUndefined()
  })

  it('captureWindowNeverExceedsTwo: 45 histories, at most two outstanding', async () => {
    const h = harness()
    const names = Array.from({ length: 45 }, (_, i) => `pane-${i}`)
    let outstanding = 0
    let maxOutstanding = 0
    const request = (name: string) => { h.request(name); outstanding += 1; maxOutstanding = Math.max(maxOutstanding, outstanding) }
    const p = collectDumps(names, request, h.register, h.unregister, 5000)
    // Only the window is requested up front — no all-at-once fan-out.
    expect(h.requested).toEqual(['pane-0', 'pane-1'])
    const reply = (name: string, size: number) => { outstanding -= 1; h.reply(name, new Uint8Array(size)) }
    for (let i = 0; i < 45; i++) {
      reply(`pane-${i}`, i % 3)
      expect(outstanding).toBeLessThanOrEqual(2)
    }
    const r = await p
    expect(maxOutstanding).toBeLessThanOrEqual(2)
    expect(h.requested).toEqual(names)
    expect(r.stragglers).toEqual([])
    expect(Object.keys(r.dumps)).toHaveLength(45)
    // Empty-ring panes are present with zero bytes, never reported missing.
    expect(r.dumps['pane-0']!.length).toBe(0)
    expect(r.dumps['pane-1']!.length).toBe(1)
  })

  it('100 short histories complete through the bounded window', async () => {
    const h = harness()
    const names = Array.from({ length: 100 }, (_, i) => `s${i}`)
    const p = collectDumps(names, h.request, h.register, h.unregister, 5000)
    for (const name of names) h.reply(name, new Uint8Array([1]))
    const r = await p
    expect(r.stragglers).toEqual([])
    expect(Object.keys(r.dumps)).toHaveLength(100)
  })

  it('lateDumpCannotCompleteNextSave: a settled operation cannot answer the next save for a reused name', async () => {
    const h = harness()
    // First save times out waiting for pane "a" (closed mid-save) and settles.
    const p1 = collectDumps(['a'], h.request, h.register, h.unregister, 1000)
    const staleCb = h.cbs.get('a')!
    vi.advanceTimersByTime(1000)
    const r1 = await p1
    expect(r1.stragglers).toEqual(['a'])
    // A second save for a new pane reusing the name registers fresh.
    const p2 = collectDumps(['a'], h.request, h.register, h.unregister, 1000)
    expect(h.cbs.get('a')).not.toBe(staleCb)
    // The first operation's late reply must not complete the second save.
    staleCb(new Uint8Array([7, 7, 7]))
    h.reply('a', new Uint8Array([1]))
    const r2 = await p2
    expect(r2.stragglers).toEqual([])
    expect([...r2.dumps['a']!]).toEqual([1])
  })

  it('a concurrent second capture is blocked, issues no requests, and cannot disturb the first', async () => {
    const h = harness()
    const p1 = collectDumps(['a', 'b'], h.request, h.register, h.unregister, 5000)
    const blockedReq: string[] = []
    const r2 = await collectDumps(['a'], (n) => blockedReq.push(n), h.register, h.unregister, 5000)
    expect(r2.blocked).toBe(true)
    expect(r2.stragglers).toEqual(['a'])
    expect(blockedReq).toEqual([])
    h.reply('a', new Uint8Array([1]))
    h.reply('b', new Uint8Array([2]))
    const r1 = await p1
    expect(r1.stragglers).toEqual([])
    expect([...r1.dumps['a']!]).toEqual([1])
  })

  it('duplicate names after close are requested once', async () => {
    const h = harness()
    const p = collectDumps(['a', 'a', 'b', 'a'], h.request, h.register, h.unregister, 5000)
    expect(h.requested).toEqual(['a', 'b'])
    h.reply('a', new Uint8Array([1]))
    h.reply('b', new Uint8Array([2]))
    const r = await p
    expect(Object.keys(r.dumps).sort()).toEqual(['a', 'b'])
    expect(r.stragglers).toEqual([])
  })

  it('stragglerBlocksProtectiveCheckpoint: a missing reply is not an empty ring', async () => {
    const h = harness()
    const p = collectDumps(['empty', 'died', 'slow'], h.request, h.register, h.unregister, 1000)
    h.reply('empty', new Uint8Array()) // live pane, empty ring
    h.fail('died') // daemon Error: pane died mid-capture
    vi.advanceTimersByTime(1000) // 'slow' never replies
    const r = await p
    // The empty ring arrived (length 0, not missing); the other two are missing,
    // so a protective checkpoint assembling this result must refuse to write.
    expect(r.dumps['empty']).toEqual(new Uint8Array())
    expect(r.dumps['died']).toBeUndefined()
    expect(r.dumps['slow']).toBeUndefined()
    expect(r.stragglers).toEqual(['died', 'slow'])
  })

  it('per-request timeout straggles one pane while others proceed; operation timeout settles the rest', async () => {
    const h = harness()
    const p = collectDumps(['a', 'b', 'c', 'd'], h.request, h.register, h.unregister, 1000,
      { operationTimeoutMs: 2500 })
    // a and b outstanding; a replies, c starts. b's own 5s-style wait is 1s here.
    h.reply('a', new Uint8Array([1]))
    vi.advanceTimersByTime(1000) // b times out (requested at t=0); d starts
    expect(h.requested).toEqual(['a', 'b', 'c', 'd'])
    vi.advanceTimersByTime(1500) // operation deadline at 2500ms settles c and d
    const r = await p
    expect([...r.dumps['a']!]).toEqual([1])
    expect(r.stragglers).toEqual(['b', 'c', 'd'])
  })

  it('abort settles promptly as cancelled, stops issuing requests, and ignores late replies', async () => {
    const h = harness()
    const ctrl = new AbortController()
    const p = collectDumps(['a', 'b', 'c'], h.request, h.register, h.unregister, 5000, { signal: ctrl.signal })
    h.reply('a', new Uint8Array([1]))
    expect(h.requested).toEqual(['a', 'b', 'c'])
    ctrl.abort()
    const r = await p
    expect(r.cancelled).toBe(true)
    expect([...r.dumps['a']!]).toEqual([1])
    expect(r.stragglers).toEqual(['b', 'c'])
    expect(h.cbs.size).toBe(0)
    // No further requests, and late replies/timers are inert.
    h.reply('b', new Uint8Array([2]))
    vi.advanceTimersByTime(120_000)
    expect(h.requested).toEqual(['a', 'b', 'c'])
    expect(r.dumps['b']).toBeUndefined()
  })

  it('already-aborted signal settles cancelled without requesting', async () => {
    const h = harness()
    const ctrl = new AbortController()
    ctrl.abort()
    const r = await collectDumps(['a'], h.request, h.register, h.unregister, 5000, { signal: ctrl.signal })
    expect(r.cancelled).toBe(true)
    expect(r.stragglers).toEqual(['a'])
    expect(h.requested).toEqual([])
  })

  it('a throwing request straggles only that pane and the window keeps moving', async () => {
    const h = harness()
    const request = (name: string) => { if (name === 'b') throw new Error('ipc down'); h.request(name) }
    const p = collectDumps(['a', 'b', 'c'], request, h.register, h.unregister, 5000)
    h.reply('a', new Uint8Array([1]))
    h.reply('c', new Uint8Array([3]))
    const r = await p
    expect(r.stragglers).toEqual(['b'])
    expect([...r.dumps['c']!]).toEqual([3])
  })

  it('transform consumes each reply promptly (reduced export stores only the kept tail)', async () => {
    const h = harness()
    const seen: string[] = []
    const p = collectDumps(['a', 'b'], h.request, h.register, h.unregister, 5000, {
      transform: (name, data) => { seen.push(name); return tailBytes(data, 2) },
    })
    h.reply('a', new Uint8Array([1, 2, 3, 4]))
    h.reply('b', new Uint8Array([9]))
    const r = await p
    expect(seen).toEqual(['a', 'b'])
    expect([...r.dumps['a']!]).toEqual([3, 4])
    expect([...r.dumps['b']!]).toEqual([9])
  })

  it('progress reports each settled pane', async () => {
    const h = harness()
    const seen: Array<[number, number, string]> = []
    const p = collectDumps(['a', 'b', 'c'], h.request, h.register, h.unregister, 5000, {
      onProgress: (done, total, name) => seen.push([done, total, name]),
    })
    h.reply('a', new Uint8Array([1]))
    h.fail('b')
    h.reply('c', new Uint8Array([3]))
    await p
    expect(seen).toEqual([[1, 3, 'a'], [2, 3, 'b'], [3, 3, 'c']])
  })

  it('concurrency option can never raise the window above two', async () => {
    const h = harness()
    const p = collectDumps(['a', 'b', 'c'], h.request, h.register, h.unregister, 5000, { concurrency: 99 })
    expect(h.requested).toEqual(['a', 'b'])
    h.reply('a', new Uint8Array([1]))
    expect(h.requested).toEqual(['a', 'b', 'c'])
    h.reply('b', new Uint8Array([2]))
    h.reply('c', new Uint8Array([3]))
    await p
  })

  it('over-budget full capture stops at ingress by request 10 and prunes everything retained', async () => {
    const h = harness()
    const names = Array.from({ length: 45 }, (_, i) => `pane-${i}`)
    // One shared 2 MiB ring buffer stands in for every full history: the
    // cumulative accounting is by length, so this proves the stop point
    // without allocating 90 MiB of replies.
    const full = new Uint8Array(2 * 1024 * 1024)
    const p = collectDumps(names, h.request, h.register, h.unregister, 5000)
    for (const name of names) h.reply(name, full)
    const r = await p
    // Eight full rings fit the 16 MiB budget exactly; the ninth reply is the
    // first byte over, and with the two-wide window exactly ten requests
    // have gone out by then — never the whole 45-pane fan-out.
    expect(h.requested).toEqual(names.slice(0, 10))
    expect(r.overBudget).toBe(true)
    expect(r.budgetBytes).toBe(16 * 1024 * 1024)
    // Retained references pruned: nothing partial survives to assemble.
    expect(r.dumps).toEqual({})
    // The triggering pane, the other in-flight pane, and every unrequested
    // pane are reported missing, in request order.
    expect(r.stragglers).toEqual(names.slice(8))
    // In-flight resolvers were unregistered; a late reply is inert.
    expect(h.cbs.size).toBe(0)
    h.reply('pane-9', full)
    expect(r.dumps).toEqual({})
  })

  it('exactly at the cumulative budget still succeeds, as do more than eight tiny panes', async () => {
    const h = harness()
    const full = new Uint8Array(2 * 1024 * 1024)
    const eight = Array.from({ length: 8 }, (_, i) => `full-${i}`)
    const p1 = collectDumps(eight, h.request, h.register, h.unregister, 5000)
    for (const name of eight) h.reply(name, full)
    const r1 = await p1
    expect(r1.overBudget).toBeUndefined()
    expect(Object.keys(r1.dumps)).toHaveLength(8)
    expect(r1.stragglers).toEqual([])

    // Pane count alone never trips the budget — actual bytes do.
    const tiny = Array.from({ length: 45 }, (_, i) => `tiny-${i}`)
    const p2 = collectDumps(tiny, h.request, h.register, h.unregister, 5000)
    for (const name of tiny) h.reply(name, new Uint8Array(100))
    const r2 = await p2
    expect(r2.overBudget).toBeUndefined()
    expect(Object.keys(r2.dumps)).toHaveLength(45)
    expect(r2.stragglers).toEqual([])
  })

  it('the budget counts transformed bytes, not raw reply size', async () => {
    const h = harness()
    // Raw replies are 100 bytes each; the transform keeps 4. Two panes fit a
    // 10-byte budget transformed (8) even though raw would be 200.
    const opts = { maxTotalBytes: 10, transform: (_n: string, d: Uint8Array) => tailBytes(d, 4) }
    const ok = collectDumps(['a', 'b'], h.request, h.register, h.unregister, 5000, opts)
    h.reply('a', new Uint8Array(100))
    h.reply('b', new Uint8Array(100))
    const rok = await ok
    expect(rok.overBudget).toBeUndefined()
    expect(Object.keys(rok.dumps)).toHaveLength(2)

    // A third pane pushes the transformed total to 12 > 10: stop there.
    const over = collectDumps(['c', 'd', 'e'], h.request, h.register, h.unregister, 5000, opts)
    h.reply('c', new Uint8Array(100))
    h.reply('d', new Uint8Array(100))
    h.reply('e', new Uint8Array(100))
    const rover = await over
    expect(rover.overBudget).toBe(true)
    expect(rover.budgetBytes).toBe(10)
    expect(rover.dumps).toEqual({})
    expect(rover.stragglers).toEqual(['e'])
  })

  it('over-budget unregisters the other in-flight pane and releases the single-flight slot', async () => {
    const h = harness()
    const p = collectDumps(['a', 'b', 'c', 'd'], h.request, h.register, h.unregister, 5000, { maxTotalBytes: 10 })
    h.reply('a', new Uint8Array(6)) // retained 6; c goes out
    expect(h.cbs.has('c')).toBe(true)
    h.reply('b', new Uint8Array(6)) // 12 > 10: stop, prune, unregister c
    const r = await p
    expect(r.overBudget).toBe(true)
    expect(r.dumps).toEqual({})
    expect(r.stragglers).toEqual(['b', 'c', 'd'])
    expect(h.cbs.size).toBe(0)
    expect(h.requested).toEqual(['a', 'b', 'c'])
    // Late replies and the passage of time change nothing.
    h.reply('c', new Uint8Array(1))
    vi.advanceTimersByTime(120_000)
    expect(r.dumps).toEqual({})
    // The next capture starts cleanly — nothing retained or blocked.
    const p2 = collectDumps(['a'], h.request, h.register, h.unregister, 5000)
    h.reply('a', new Uint8Array([1]))
    const r2 = await p2
    expect(r2.blocked).toBeUndefined()
    expect([...r2.dumps['a']!]).toEqual([1])
  })

  it('a stored tail does not pin the full reply buffer', async () => {
    const h = harness()
    const p = collectDumps(['a'], h.request, h.register, h.unregister, 5000, {
      transform: (_n: string, d: Uint8Array) => tailBytes(d, 2),
    })
    h.reply('a', new Uint8Array(100))
    const r = await p
    expect(r.dumps['a']!.length).toBe(2)
    // slice copy, not subarray: the retained bytes own a 2-byte buffer, so
    // the 100-byte reply buffer can be released.
    expect(r.dumps['a']!.buffer.byteLength).toBe(2)
  })
})

describe('export budgets', () => {
  it('45 full histories project past the portable budget; recent tails fit', () => {
    expect(fullWithinBudget(8)).toBe(true)
    expect(fullWithinBudget(9)).toBe(false)
    expect(fullProjectionBytes(45)).toBe(45 * 2 * 1024 * 1024)
    expect(recentCeilingBytes(45)).toBe(RECENT_TAIL_MAX_BYTES)
    expect(45 * recentCeilingBytes(45)).toBeLessThanOrEqual(16 * 1024 * 1024)
  })

  it('more than 64 large panes shrink the equal ceiling to fit the budget', () => {
    expect(recentCeilingBytes(64)).toBe(RECENT_TAIL_MAX_BYTES)
    expect(recentCeilingBytes(100)).toBe(Math.floor((16 * 1024 * 1024) / 100))
    expect(recentCeilingBytes(1000)).toBe(Math.floor((16 * 1024 * 1024) / 1000))
    expect(recentCeilingBytes(0)).toBe(RECENT_TAIL_MAX_BYTES)
    for (const n of [65, 100, 500, 4096]) {
      expect(n * recentCeilingBytes(n)).toBeLessThanOrEqual(16 * 1024 * 1024)
    }
  })

  it('tailBytes copies the kept tail so the full reply can be released', () => {
    const data = new Uint8Array([1, 2, 3, 4])
    const tail = tailBytes(data, 2)
    expect([...tail]).toEqual([3, 4])
    expect(tail.buffer).not.toBe(data.buffer)
    expect(tailBytes(data, 4)).toBe(data)
    expect(tailBytes(data, 99)).toBe(data)
  })
})

describe('matchDumpError', () => {
  it('matches a daemon no-such-session error to an awaiting dump name', () => {
    const msg = 'no such session: amber-1-1-0-abc'
    expect(matchDumpError(msg, ['amber-1-1-0-abc', 'amber-1-1-1-def'])).toBe('amber-1-1-0-abc')
  })

  it('returns null when no awaiting name is referenced', () => {
    expect(matchDumpError('snapshot failed: disk full', ['amber-1-1-0-abc'])).toBeNull()
  })

  it('returns null with no pending dumps', () => {
    expect(matchDumpError('no such session: amber-1-1-0-abc', [])).toBeNull()
  })

  it('does not match a name that is only a mid-string substring of another', () => {
    // endsWith (not includes) so "abc" can't be matched by an error naming
    // "abcd" — the daemon suffixes the exact name.
    expect(matchDumpError('no such session: amber-1-1-0-abcd', ['amber-1-1-0-abc'])).toBeNull()
  })
})
