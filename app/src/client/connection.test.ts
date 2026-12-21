import { describe, it, expect, afterEach } from 'vitest'
import net from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { FakeDaemon } from '../../test/fakeDaemon'
import { Connection, MAX_SOCKET_WRITABLE_BYTES, SendRefusalNotifier, sendRefusalOrigin } from './connection'
import { Decoder, type Frame } from '../shared/proto'

let daemon: FakeDaemon | null = null
afterEach(async () => { await daemon?.close(); daemon = null })

function waitFor<T>(fn: () => T | null, ms = 2000): Promise<T> {
  return new Promise((res, rej) => {
    const started = Date.now()
    const tick = () => {
      const v = fn()
      if (v != null) return res(v)
      if (Date.now() - started > ms) return rej(new Error('timeout'))
      setTimeout(tick, 10)
    }
    tick()
  })
}

describe('Connection', () => {
  it('receives decoded frames and sends encoded frames', async () => {
    daemon = new FakeDaemon()
    daemon.onClient((send) => {
      send({ type: 'control', msg: { kind: 'Sessions', sessions: [] } })
    })
    const path = await daemon.listen()

    const frames: Frame[] = []
    const conn = new Connection(path)
    conn.on('frame', (f) => frames.push(f))
    conn.connect()

    const first = await waitFor(() => frames[0] ?? null)
    expect(first).toEqual({ type: 'control', msg: { kind: 'Sessions', sessions: [] } })

    conn.send({ type: 'control', msg: { kind: 'WatchSessions' } })
    await waitFor(() => daemon!.received.find((f) => f.type === 'control' && f.msg.kind === 'WatchSessions') ?? null)

    conn.close()
  })

  it('fires close when the daemon goes away', async () => {
    daemon = new FakeDaemon()
    const path = await daemon.listen()
    let closed = false
    const conn = new Connection(path)
    conn.on('close', () => { closed = true })
    conn.connect()
    await new Promise((r) => setTimeout(r, 50))
    await daemon.close()
    await waitFor(() => (closed ? true : null))
    expect(closed).toBe(true)
  })

  it('survives a malformed frame: destroys the socket and reconnects', async () => {
    daemon = new FakeDaemon()
    const path = await daemon.listen()
    let opens = 0
    const conn = new Connection(path)
    conn.on('open', () => { opens += 1 })
    conn.connect()
    await waitFor(() => (opens >= 1 ? true : null))
    // A frame with an unknown tag makes Decoder.next() throw. Without the guard
    // this uncaught exception would kill the utilityProcess; with it, the socket
    // is destroyed and the existing close -> reconnect path takes over with a
    // fresh Decoder, so `open` fires a second time.
    // Tag 9 — deliberately NOT 2, which this test used to use: 2 is now
    // TAG_BACKLOG (a real frame), so it no longer throws.
    daemon.pushRaw(new Uint8Array([0, 0, 0, 1, 9])) // len=1, tag=9 (unknown)
    await waitFor(() => (opens >= 2 ? true : null), 5000)
    expect(opens).toBeGreaterThanOrEqual(2)
    conn.close()
  })

  it('reconnects and re-opens after the daemon drops and returns', async () => {
    daemon = new FakeDaemon()
    const path = await daemon.listen()
    let opens = 0
    const conn = new Connection(path)
    conn.on('open', () => { opens += 1 })
    conn.connect()
    await waitFor(() => (opens >= 1 ? true : null))
    await daemon.close()                 // daemon drops
    daemon = new FakeDaemon()
    await daemon.listen(path)             // returns on the same socket path
    await waitFor(() => (opens >= 2 ? true : null), 5000)
    expect(opens).toBeGreaterThanOrEqual(2)
    conn.close()
  })

  it('queued_bytes_return_to_zero: send stops at the writable bound behind a stalled reader and never replays drops', async () => {
    // A raw server that accepts the socket but never reads: the client's
    // kernel buffer fills, then user-space `writableLength` must stop at
    // the bound instead of growing with every send.
    const server = net.createServer()
    const heldRef: { sock: net.Socket | null } = { sock: null }
    server.on('connection', (sock) => { heldRef.sock = sock })
    const path = join(tmpdir(), `amber-stall-${process.pid}-${Date.now()}.sock`)
    await new Promise<void>((res) => server.listen(path, () => res()))

    const conn = new Connection(path)
    try {
      let opens = 0
      conn.on('open', () => { opens += 1 })
      conn.connect()
      await waitFor(() => (opens >= 1 ? true : null))
      await waitFor(() => heldRef.sock)

      let accepted = 0
      let dropped = false
      const payload = new Uint8Array(1024 * 1024)
      for (let i = 0; i < 512 && !dropped; i++) {
        if (conn.send({ type: 'data', session: 's', bytes: payload })) accepted += 1
        else dropped = true
      }
      expect(dropped).toBe(true)
      expect(accepted).toBeGreaterThan(0)
      expect(conn.queuedBytes()).toBeLessThanOrEqual(MAX_SOCKET_WRITABLE_BYTES)
      expect(conn.queuedBytes()).toBeGreaterThan(0)

      // The reader resumes: the accepted backlog drains to zero, and the
      // server sees exactly the accepted frames — dropped ones are not
      // replayed.
      const received: Frame[] = []
      const dec = new Decoder()
      heldRef.sock!.on('data', (chunk: Buffer) => {
        dec.feed(new Uint8Array(chunk))
        for (let f = dec.next(); f; f = dec.next()) received.push(f)
      })
      await waitFor(() => (conn.queuedBytes() === 0 ? true : null), 5000)
      expect(conn.queuedBytes()).toBe(0)
      await waitFor(() => (received.filter((f) => f.type === 'data').length >= accepted ? true : null), 5000)
      expect(received.filter((f) => f.type === 'data')).toHaveLength(accepted)

      conn.close()
      expect(conn.queuedBytes()).toBe(0)
    } finally {
      conn.close()
      heldRef.sock?.destroy()
      await new Promise<void>((res) => server.close(() => res()))
    }
  }, 15000)

  it('reset destroys the live socket and reconnects; without a socket it is a no-op', async () => {
    daemon = new FakeDaemon()
    const path = await daemon.listen()
    let opens = 0
    const conn = new Connection(path)
    // No socket yet: must not throw or connect.
    expect(() => conn.reset()).not.toThrow()
    conn.on('open', () => { opens += 1 })
    conn.connect()
    await waitFor(() => (opens >= 1 ? true : null))
    conn.reset()
    await waitFor(() => (opens >= 2 ? true : null), 5000)
    expect(opens).toBeGreaterThanOrEqual(2)
    conn.close()
    // Closed: still a no-op, and no further reconnect is scheduled.
    expect(() => conn.reset()).not.toThrow()
  })
})

describe('send refusal reporting', () => {
  it('derives the origin from routing fields only', () => {
    expect(sendRefusalOrigin({ type: 'data', session: 's1', bytes: new Uint8Array([97]) })).toBe('s1')
    expect(sendRefusalOrigin({ type: 'control', msg: { kind: 'Attach', name: 's1' } })).toBe('s1')
    expect(sendRefusalOrigin({ type: 'control', msg: { kind: 'Resize', name: 's2', cols: 1, rows: 1 } })).toBe('s2')
    expect(sendRefusalOrigin({ type: 'control', msg: { kind: 'Rename', from: 's3', to: 's4' } })).toBe('s3')
    expect(sendRefusalOrigin({ type: 'control', msg: { kind: 'WatchSessions' } })).toBe('control')
    // Payload bytes never leak into the origin.
    const origin = sendRefusalOrigin({ type: 'data', session: 's1', bytes: new TextEncoder().encode('secret-paste') })
    expect(origin).not.toContain('secret')
  })

  it('posts the first refusal per origin immediately and rate-bounds repeats', () => {
    const posted: string[] = []
    let now = 1000
    const notifier = new SendRefusalNotifier((m) => posted.push(m), { windowMs: 5000, now: () => now })
    notifier.notify('sA')
    notifier.notify('sA')
    notifier.notify('sA')
    expect(posted).toHaveLength(1)
    expect(posted[0]).toContain('sA')
    expect(posted[0]).toContain('not sent')
    expect(posted[0]).toContain('not queued or replayed')
    // Must not end with the session name, or the renderer could swallow it
    // as a name-matched dump error (matchDumpError suffix match).
    expect(posted[0]!.endsWith('sA')).toBe(false)

    // A different origin is not rate-bounded by sA.
    notifier.notify('sB')
    expect(posted).toHaveLength(2)

    // After the window the next sA refusal posts again, folding in the
    // suppressed count.
    now += 5000
    notifier.notify('sA')
    expect(posted).toHaveLength(3)
    expect(posted[2]).toContain('+2 more dropped')
  })

  it('swallows a throwing sink (disentangled control port) without escaping', () => {
    let now = 0
    const notifier = new SendRefusalNotifier(() => { throw new Error('port disentangled') }, { windowMs: 1000, now: () => now })
    expect(() => notifier.notify('sA')).not.toThrow()
    now += 2000
    expect(() => notifier.notify('sA')).not.toThrow()
  })
})
