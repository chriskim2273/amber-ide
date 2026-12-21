import net from 'node:net'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { encode, Decoder, type Frame } from '../shared/proto'
import { IsolatedDumpClient } from './dumpBacklog'

// Regression suite for the late-dump race: a reply that arrives after its
// request timed out (or was cancelled) must never be forwarded, and a second
// capture reusing the same session name must only ever see its own reply.
// The fake daemon socket below is a real net.Socket whose write/destroy are
// stubbed in memory (no unix listen needed): frames the client writes are
// captured as decoded protocol frames, and the test plays daemon by emitting
// reply frames on exactly the socket each request arrived on — the same
// isolation the real daemon gets from a dedicated connection.

interface FakeDaemonSocket {
  sock: net.Socket
  /** Control frames the client sent on this socket, decoded. */
  sent: Frame[]
  /** Play daemon: deliver a frame to the client on this socket. */
  reply: (f: Frame) => void
  /** Play daemon: drop this socket without replying. */
  drop: () => void
  destroyed: () => boolean
}

function fakeDaemonSocket(): FakeDaemonSocket {
  const sock = new net.Socket()
  const sent: Frame[] = []
  const dec = new Decoder()
  let destroyed = false
  let closedEmitted = false
  sock.write = (data: Uint8Array | string, encodingOrCb?: BufferEncoding | ((err?: Error | null) => void), cb?: (err?: Error | null) => void) => {
    dec.feed(typeof data === 'string' ? new TextEncoder().encode(data) : new Uint8Array(data))
    for (let f = dec.next(); f; f = dec.next()) sent.push(f)
    if (typeof encodingOrCb === 'function') encodingOrCb()
    cb?.()
    return true
  }
  sock.destroy = () => {
    destroyed = true
    if (!closedEmitted) {
      closedEmitted = true
      queueMicrotask(() => sock.emit('close'))
    }
    return sock
  }
  return {
    sock,
    sent,
    reply: (f) => sock.emit('data', Buffer.from(encode(f))),
    drop: () => { if (!closedEmitted) { closedEmitted = true; sock.emit('close') } },
    destroyed: () => destroyed,
  }
}

let fakes: FakeDaemonSocket[] = []
let posts: Array<{ frame: { type: string; msg: Record<string, unknown> } }> = []

function framesOfKind(kind: string) {
  return posts.map((p) => p.frame.msg).filter((m) => m['kind'] === kind)
}

function client(timeoutMs = 1000) {
  return new IsolatedDumpClient('/fake.sock', () => ({ postMessage: (m: unknown) => posts.push(m as typeof posts[number]) }), {
    timeoutMs,
    createSocket: () => {
      const fake = fakeDaemonSocket()
      fakes.push(fake)
      return fake.sock
    },
  })
}

const backlog = (name: string, bytes: number[]): Frame => ({ type: 'backlog', session: name, bytes: new Uint8Array(bytes) })
const daemonError = (msg: string): Frame => ({ type: 'control', msg: { kind: 'Error', msg } })

beforeEach(() => {
  fakes = []
  posts = []
})

afterEach(() => {
  // No leaked sockets: every socket a test created must end destroyed.
  for (const fake of fakes) expect(fake.destroyed(), 'every dump socket destroyed').toBe(true)
})

describe('IsolatedDumpClient', () => {
  it('sends DumpBacklog on its own socket, forwards the reply tagged by request id, then closes the socket', async () => {
    const c = client()
    c.request(7, 'pane-a')
    expect(fakes).toHaveLength(1)
    expect(fakes[0]!.sent).toEqual([{ type: 'control', msg: { kind: 'DumpBacklog', name: 'pane-a' } }])
    fakes[0]!.reply(backlog('pane-a', [1, 2, 3]))
    expect(framesOfKind('Backlog')).toHaveLength(1)
    expect(framesOfKind('Backlog')[0]).toMatchObject({ kind: 'Backlog', name: 'pane-a', requestId: 7 })
    expect([...(framesOfKind('Backlog')[0]!['data'] as Uint8Array)]).toEqual([1, 2, 3])
    expect(fakes[0]!.destroyed()).toBe(true)
    expect(c.activeCount).toBe(0)
  })

  it('a late reply after timeout is never forwarded and cannot complete the next request for the same name', async () => {
    const c = client(50)
    c.request(1, 'pane-a')
    // Client times out with no reply; its socket is destroyed.
    await new Promise((r) => setTimeout(r, 90))
    expect(framesOfKind('Error')).toEqual([{ kind: 'Error', msg: 'dump timed out: pane-a', requestId: 1 }])
    expect(fakes[0]!.destroyed()).toBe(true)
    // The daemon's late reply arrives on the dead socket: undeliverable.
    fakes[0]!.reply(backlog('pane-a', [7, 7, 7]))
    // Second save, same session name (pane closed and recreated): only its
    // own reply may be posted.
    c.request(2, 'pane-a')
    fakes[1]!.reply(backlog('pane-a', [1]))
    await new Promise((r) => setTimeout(r, 30))
    expect(framesOfKind('Backlog')).toHaveLength(1)
    expect(framesOfKind('Backlog')[0]).toMatchObject({ name: 'pane-a', requestId: 2 })
    expect([...(framesOfKind('Backlog')[0]!['data'] as Uint8Array)]).toEqual([1])
    expect(c.activeCount).toBe(0)
  })

  it('overlapping requests stay correlated out of order; a third is refused without opening a socket', async () => {
    const c = client()
    c.request(1, 'pane-a')
    c.request(2, 'pane-b')
    // Cap is two at the client too: refused immediately, no third socket.
    c.request(3, 'pane-c')
    expect(framesOfKind('Error')).toEqual([{ kind: 'Error', msg: 'dump busy: pane-c', requestId: 3 }])
    expect(fakes).toHaveLength(2)
    // Replies land b-then-a; each posts under its own id and name.
    fakes[1]!.reply(backlog('pane-b', [2]))
    fakes[0]!.reply(backlog('pane-a', [1]))
    expect(framesOfKind('Backlog')[0]).toMatchObject({ name: 'pane-b', requestId: 2 })
    expect(framesOfKind('Backlog')[1]).toMatchObject({ name: 'pane-a', requestId: 1 })
    expect(c.activeCount).toBe(0)
  })

  it('cancel destroys the socket, posts nothing, frees the slot, and the id may be reused', async () => {
    const c = client()
    c.request(1, 'pane-a')
    c.cancel(1)
    c.cancel(1) // idempotent
    c.cancel(999) // unknown id: no-op
    expect(fakes[0]!.destroyed()).toBe(true)
    expect(posts).toEqual([])
    expect(c.activeCount).toBe(0)
    // A late reply on the cancelled socket posts nothing.
    fakes[0]!.reply(backlog('pane-a', [5]))
    expect(posts).toEqual([])
    c.request(1, 'pane-a')
    expect(fakes).toHaveLength(2)
    fakes[1]!.reply(backlog('pane-a', [5]))
    expect(framesOfKind('Backlog')).toEqual([expect.objectContaining({ name: 'pane-a', requestId: 1 })])
    expect(c.activeCount).toBe(0)
  })

  it('a daemon Error reply is forwarded verbatim, tagged, and closes the socket', async () => {
    const c = client()
    c.request(4, 'pane-gone')
    fakes[0]!.reply(daemonError('no such session: pane-gone'))
    expect(framesOfKind('Error')).toEqual([{ kind: 'Error', msg: 'no such session: pane-gone', requestId: 4 }])
    expect(fakes[0]!.destroyed()).toBe(true)
    expect(c.activeCount).toBe(0)
  })

  it('daemon closing without a reply settles as one tagged error, never a hang', async () => {
    const c = client(5000)
    c.request(5, 'pane-a')
    fakes[0]!.drop()
    expect(framesOfKind('Error')).toEqual([{ kind: 'Error', msg: 'dump connection closed: pane-a', requestId: 5 }])
    // The client's own destroy (from settling) and any later close are inert.
    fakes[0]!.drop()
    expect(framesOfKind('Error')).toHaveLength(1)
    expect(c.activeCount).toBe(0)
  })

  it('ignores a backlog for a different session on the same socket', async () => {
    const c = client()
    c.request(6, 'pane-a')
    fakes[0]!.reply(backlog('someone-else', [9]))
    expect(framesOfKind('Backlog')).toHaveLength(0)
    expect(c.activeCount).toBe(1)
    fakes[0]!.reply(backlog('pane-a', [3]))
    expect(framesOfKind('Backlog')).toHaveLength(1)
    expect([...(framesOfKind('Backlog')[0]!['data'] as Uint8Array)]).toEqual([3])
  })

  it('reissuing a request id retires the previous socket silently', async () => {
    const c = client()
    c.request(1, 'pane-a')
    c.request(1, 'pane-a')
    expect(fakes).toHaveLength(2)
    expect(fakes[0]!.destroyed()).toBe(true)
    expect(posts).toEqual([])
    // The superseded socket's reply can no longer post; only the live one can.
    fakes[0]!.reply(backlog('pane-a', [7]))
    expect(posts).toEqual([])
    fakes[1]!.reply(backlog('pane-a', [8]))
    expect(framesOfKind('Backlog')).toHaveLength(1)
    expect([...(framesOfKind('Backlog')[0]!['data'] as Uint8Array)]).toEqual([8])
    expect(c.activeCount).toBe(0)
  })

  it('closeAll destroys every pending socket without posting', async () => {
    const c = client()
    c.request(1, 'pane-a')
    c.request(2, 'pane-b')
    c.closeAll()
    expect(posts).toEqual([])
    expect(c.activeCount).toBe(0)
    expect(fakes.every((f) => f.destroyed())).toBe(true)
  })
})
