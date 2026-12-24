import { describe, it, expect, vi } from 'vitest'
import { encode, Decoder, hasDaemonCapability, FEATURE_MEMORY_DETAILS, type Frame } from './proto'
import { decodeTasksReport } from './tasks'

function roundtrip(f: Frame): Frame {
  const d = new Decoder()
  d.feed(encode(f))
  const out = d.next()
  if (!out) throw new Error('no frame')
  return out
}

describe('proto', () => {
  function decodeControlJson(json: string): Frame {
    const jsonBytes = new TextEncoder().encode(json)
    const wire = new Uint8Array(5 + jsonBytes.length)
    new DataView(wire.buffer).setUint32(0, 1 + jsonBytes.length, false)
    wire[4] = 0
    wire.set(jsonBytes, 5)
    const d = new Decoder()
    d.feed(wire)
    const frame = d.next()
    if (!frame) throw new Error('no frame')
    return frame
  }

  it('roundtrips the TitleSet acknowledgement with the exact Rust JSON shape', () => {
    const titled: Frame = { type: 'control', msg: { kind: 'TitleSet', name: 'amber-1-1-0-a', title: 'Build' } }
    expect(roundtrip(titled)).toEqual(titled)
    const cleared: Frame = { type: 'control', msg: { kind: 'TitleSet', name: 'amber-1-1-0-a', title: null } }
    expect(roundtrip(cleared)).toEqual(cleared)
    const wire = encode(titled)
    const bodyLen = new DataView(wire.buffer).getUint32(0, false)
    expect(new TextDecoder().decode(wire.slice(5, 4 + bodyLen)))
      .toBe('{"TitleSet":{"name":"amber-1-1-0-a","title":"Build"}}')
  })

  it('roundtrips capability discovery and memory-details messages', () => {
    const frames: Frame[] = [
      { type: 'control', msg: { kind: 'GetCapabilities' } },
      { type: 'control', msg: { kind: 'GetMemoryDetails' } },
      { type: 'control', msg: { kind: 'Capabilities', features: ['capabilities', 'memory-details', 'future-thing'] } },
      {
        type: 'control',
        msg: {
          kind: 'MemoryDetails',
          report: {
            source: 'cgroup2',
            sampled_at_ms: 1700000000000,
            partial: true,
            sessions_total: 2,
            charged_kib: 3072,
            anon_kib: 1024,
            file_kib: 2048,
            swap_kib: 0,
            sessions: [{
              name: 'amber-1-1-0-a', slot: 1, incarnation: '9007199254740993',
              source: 'cgroup2', partial: true,
              charged_kib: 3072, anon_kib: 1024, file_kib: 2048, swap_kib: 0,
            }],
          },
        },
      },
    ]
    for (const frame of frames) expect(roundtrip(frame)).toEqual(frame)
    // Golden wire shapes match the Rust serde output.
    expect(new TextDecoder().decode(encode(frames[0]!).slice(5))).toBe('"GetCapabilities"')
    expect(new TextDecoder().decode(encode(frames[1]!).slice(5))).toBe('"GetMemoryDetails"')
    expect(new TextDecoder().decode(encode(frames[2]!).slice(5)))
      .toBe('{"Capabilities":{"features":["capabilities","memory-details","future-thing"]}}')
    // Unknown feature strings are tolerated (ignored by consumers).
    expect(hasDaemonCapability(['future-thing'], FEATURE_MEMORY_DETAILS)).toBe(false)
    expect(hasDaemonCapability(['capabilities', FEATURE_MEMORY_DETAILS], FEATURE_MEMORY_DETAILS)).toBe(true)
    expect(hasDaemonCapability(undefined, FEATURE_MEMORY_DETAILS)).toBe(false)
  })

  it('decodes absent memory counters as undefined, never 0, and keeps measured zeros', () => {
    const frame = decodeControlJson(
      '{"MemoryDetails":{"report":{"source":"process-tree-rss","sampled_at_ms":5,"sessions":['
      + '{"name":"s","source":"process-tree-rss","partial":true,"rss_kib":64},'
      + '{"name":"z","source":"cgroup2","swap_kib":0}]}}}',
    )
    expect(frame).toEqual({
      type: 'control',
      msg: {
        kind: 'MemoryDetails',
        report: {
          source: 'process-tree-rss',
          sampled_at_ms: 5,
          partial: false,
          sessions_total: 0,
          sessions: [
            { name: 's', slot: 0, incarnation: '0', source: 'process-tree-rss', partial: true, rss_kib: 64 },
            { name: 'z', slot: 0, incarnation: '0', source: 'cgroup2', partial: false, swap_kib: 0 },
          ],
        },
      },
    })
    if (frame.type !== 'control' || frame.msg.kind !== 'MemoryDetails') throw new Error('expected MemoryDetails')
    expect(frame.msg.report.sessions[0]!.anon_kib).toBeUndefined()
    expect(frame.msg.report.sessions[1]!.swap_kib).toBe(0)
  })

  it('rejects malformed capabilities and memory-details payloads', () => {
    expect(() => decodeControlJson('{"Capabilities":{"features":"memory-details"}}')).toThrow()
    expect(() => decodeControlJson('{"Capabilities":{"features":[1]}}')).toThrow()
    expect(() => decodeControlJson('{"MemoryDetails":{"report":{"source":7}}}')).toThrow()
    expect(() => decodeControlJson('{"MemoryDetails":{"report":{"source":"cgroup2","charged_kib":-1}}}')).toThrow()
    expect(() => decodeControlJson('{"MemoryDetails":{"report":{"source":"cgroup2","sessions":[{"name":"s"}]}}}')).toThrow()
  })

  it('roundtrips a control frame', () => {
    const f: Frame = { type: 'control', msg: { kind: 'WatchSessions' } }
    expect(roundtrip(f)).toEqual(f)
  })

  it('roundtrips Pi semantic capability, commands, events, and status', () => {
    const frames: Frame[] = [
      { type: 'control', msg: { kind: 'WatchPiEvents', version: 1 } },
      { type: 'control', msg: { kind: 'PiBridgeHello', name: 'amber-1-1-0-pi' } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'Snapshot' } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'Prompt', message: 'review', delivery: 'follow_up' } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'PromptWithAttachments', requestId: 'req-1', message: '', delivery: 'now', attachments: ['att-1'] } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'UploadBegin', requestId: 'req-2', filename: 'notes.bin', mimeType: 'application/octet-stream', size: 3 } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'UploadChunk', requestId: 'req-3', attachmentId: 'att-1', offset: 0, data: 'YWJj' } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'UploadFinish', requestId: 'req-4', attachmentId: 'att-1' } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'UploadCancel', requestId: 'req-5', attachmentId: 'att-1' } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'Abort' } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'SetThinkingLevel', level: 'high' } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'SubagentStatus', requestId: 'status-1' } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'SubagentTranscript', requestId: 'transcript-1', runId: 'run-1', index: 2 } } },
      { type: 'control', msg: { kind: 'PiBridgeCommand', name: 'amber-1-1-0-pi', command: { kind: 'SubagentControl', requestId: 'control-1', action: 'steer', runId: 'run-1', message: 'continue' } } },
      { type: 'control', msg: { kind: 'PiEvent', name: 'amber-1-1-0-pi', seq: 8, event: { kind: 'snapshot', idle: true } } },
      { type: 'control', msg: { kind: 'PiBridgeStatus', name: 'amber-1-1-0-pi', available: true } },
    ]
    for (const frame of frames) expect(roundtrip(frame)).toEqual(frame)
    expect(new TextDecoder().decode(encode(frames[3]!).slice(5))).toBe(
      '{"PiBridgeCommand":{"name":"amber-1-1-0-pi","command":{"Prompt":{"message":"review","delivery":"follow_up"}}}}',
    )
    expect(new TextDecoder().decode(encode(frames[6]!).slice(5))).toBe(
      '{"PiBridgeCommand":{"name":"amber-1-1-0-pi","command":{"UploadChunk":{"requestId":"req-3","attachmentId":"att-1","offset":0,"data":"YWJj"}}}}',
    )
    expect(new TextDecoder().decode(encode(frames[13]!).slice(5))).toBe(
      '{"PiBridgeCommand":{"name":"amber-1-1-0-pi","command":{"SubagentControl":{"requestId":"control-1","action":"steer","runId":"run-1","message":"continue"}}}}',
    )
  })

  it('rejects malformed Pi prompts and thinking levels while accepting full base64 quartets', () => {
    const frame = decodeControlJson(
      '{"PiBridgeCommand":{"name":"pi","command":{"UploadChunk":{"requestId":"r","attachmentId":"a","offset":0,"data":"YWJj"}}}}',
    )
    expect(frame).toEqual({
      type: 'control',
      msg: { kind: 'PiBridgeCommand', name: 'pi', command: { kind: 'UploadChunk', requestId: 'r', attachmentId: 'a', offset: 0, data: 'YWJj' } },
    })
    expect(() => decodeControlJson(
      '{"PiBridgeCommand":{"name":"pi","command":{"Prompt":{"message":" ","delivery":"now"}}}}',
    )).toThrow('no frame')
    expect(() => decodeControlJson(
      '{"PiBridgeCommand":{"name":"pi","command":{"SetThinkingLevel":{"level":"extreme"}}}}',
    )).toThrow('no frame')
    expect(() => decodeControlJson(
      '{"PiBridgeCommand":{"name":"pi","command":{"UploadBegin":{"requestId":"r\\u0080","filename":"x","mimeType":"text/plain","size":0}}}}',
    )).toThrow('no frame')
    expect(() => decodeControlJson(
      '{"PiBridgeCommand":{"name":"pi","command":{"SubagentControl":{"requestId":"r","action":"spawn","runId":"run"}}}}',
    )).toThrow('no frame')
    expect(() => decodeControlJson(
      '{"PiBridgeCommand":{"name":"pi","command":{"SubagentControl":{"requestId":"r","action":"steer","runId":"fleet-1","message":"go","childId":"not-allowed"}}}}',
    )).toThrow('no frame')
  })

  it('encodes the manual snapshot request and confirmation as daemon unit variants', () => {
    const request: Frame = { type: 'control', msg: { kind: 'Snapshot' } }
    const confirmation: Frame = { type: 'control', msg: { kind: 'SnapshotOk' } }
    expect(roundtrip(request)).toEqual(request)
    expect(roundtrip(confirmation)).toEqual(confirmation)
    expect(new TextDecoder().decode(encode(request).slice(5))).toBe('"Snapshot"')
    expect(new TextDecoder().decode(encode(confirmation).slice(5))).toBe('"SnapshotOk"')
  })

  it('roundtrips scrollback search requests and strict result replies', () => {
    const request: Frame = {
      type: 'control',
      msg: { kind: 'SearchScrollback', request_id: 9, query: 'needle', names: ['a'], limit: 25 },
    }
    expect(roundtrip(request)).toEqual(request)
    expect(new TextDecoder().decode(encode(request).slice(5)))
      .toBe('{"SearchScrollback":{"request_id":9,"query":"needle","names":["a"],"limit":25}}')

    const reply = decodeControlJson(
      '{"SearchResults":{"request_id":9,"query":"needle","results":[{"name":"a","line":2,"preview":"a needle"}]}}',
    )
    expect(reply).toEqual({
      type: 'control',
      msg: { kind: 'SearchResults', request_id: 9, query: 'needle', results: [{ name: 'a', line: 2, preview: 'a needle' }] },
    })
    expect(() => decodeControlJson(
      '{"SearchResults":{"request_id":9,"query":"needle","results":[{"name":"a","line":"2","preview":"x"}]}}',
    )).toThrow(/line/)
  })

  it('roundtrips recovery history controls and validates event fields', () => {
    const request: Frame = { type: 'control', msg: { kind: 'ListRecoveryEvents', limit: 200 } }
    expect(roundtrip(request)).toEqual(request)
    expect(roundtrip({ type: 'control', msg: { kind: 'ClearRecoveryEvents' } }))
      .toEqual({ type: 'control', msg: { kind: 'ClearRecoveryEvents' } })
    const reply = decodeControlJson(
      '{"RecoveryEvents":{"events":[{"at":10,"sequence":2,"level":"error","event":"session.exited","session":"s","detail":"exit","code":1}]}}',
    )
    expect(reply).toEqual({
      type: 'control',
      msg: { kind: 'RecoveryEvents', events: [{ at: 10, sequence: 2, level: 'error', event: 'session.exited', session: 's', detail: 'exit', code: 1 }] },
    })
    expect(() => decodeControlJson(
      '{"RecoveryEvents":{"events":[{"at":"now","level":"info","event":"x","detail":"x"}]}}',
    )).toThrow(/at/)
  })

  it('roundtrips closed-pane history and skips a bad row without dropping the socket', () => {
    const list: Frame = { type: 'control', msg: { kind: 'ListClosed' } }
    expect(roundtrip(list)).toEqual(list)
    expect(new TextDecoder().decode(encode(list).slice(5))).toBe('"ListClosed"')
    const reopen: Frame = { type: 'control', msg: { kind: 'ReopenClosed', id: 'ab', name: 'amber-1-1-0-a' } }
    const forget: Frame = { type: 'control', msg: { kind: 'ForgetClosed', id: 'ab' } }
    expect(roundtrip(reopen)).toEqual(reopen)
    expect(roundtrip(forget)).toEqual(forget)
    expect(new TextDecoder().decode(encode(reopen).slice(5)))
      .toBe('{"ReopenClosed":{"id":"ab","name":"amber-1-1-0-a"}}')

    const untitled: Frame = {
      type: 'control',
      msg: {
        kind: 'ClosedSessions',
        sessions: [{ id: 'cd', closed_at: 9, name: 't', cwd: '/home', kind: 'shell', resumable: false }],
      },
    }
    expect(roundtrip(untitled)).toEqual(untitled)
    expect(new TextDecoder().decode(encode(untitled).slice(5))).not.toContain('title')

    const reply = decodeControlJson(JSON.stringify({
      ClosedSessions: {
        sessions: [
          { id: 1, name: 'x', cwd: '/a', kind: 'shell', closed_at: 1 },
          { id: 'ab', name: 's', cwd: '/proj', kind: 'pi', closed_at: 10, resumable: true, title: 'Build' },
          { id: 'bad', name: 's', cwd: '/proj', kind: 'pi', closed_at: 8, resumable: 'yes' },
          { id: 'cd', name: 't', cwd: '/home', kind: 'shell', closed_at: 9 },
        ],
      },
    }))
    expect(reply).toEqual({
      type: 'control',
      msg: {
        kind: 'ClosedSessions',
        sessions: [
          { id: 'ab', closed_at: 10, name: 's', cwd: '/proj', kind: 'pi', title: 'Build', resumable: true },
          { id: 'cd', closed_at: 9, name: 't', cwd: '/home', kind: 'shell', resumable: false },
        ],
      },
    })

    const jsonBytes = new TextEncoder().encode('{"ClosedSessions":{"sessions":{}}}')
    const wire = new Uint8Array(5 + jsonBytes.length)
    new DataView(wire.buffer).setUint32(0, 1 + jsonBytes.length, false)
    wire[4] = 0
    wire.set(jsonBytes, 5)
    const decoder = new Decoder()
    decoder.feed(wire)
    expect(decoder.next()).toBeNull()
  })

  it('decodes additive defaults on a search request', () => {
    expect(decodeControlJson('{"SearchScrollback":{"request_id":1,"query":"x"}}')).toEqual({
      type: 'control',
      msg: { kind: 'SearchScrollback', request_id: 1, query: 'x', names: [], limit: 0 },
    })
  })

  it('roundtrips a data frame preserving raw bytes', () => {
    const bytes = new Uint8Array([0, 1, 255, 0, 27, 91, 50, 74])
    const f: Frame = { type: 'data', session: 's', bytes }
    const out = roundtrip(f)
    expect(out).toEqual({ type: 'data', session: 's', bytes })
  })

  it('encodes control JSON externally-tagged to match serde', () => {
    // Attach{name} -> {"Attach":{"name":"a"}}; body = [tag=0][json]. The app
    // never sets `raw_client` or `preview` (mosaic-tile attach, spec
    // 2026-08-01), so both are omitted and the daemon's `#[serde(default)]`
    // decodes the absence as false for each.
    const f: Frame = { type: 'control', msg: { kind: 'Attach', name: 'a' } }
    const wire = encode(f)
    const bodyLen = new DataView(wire.buffer).getUint32(0, false)
    const body = wire.slice(4, 4 + bodyLen)
    expect(body[0]).toBe(0) // TAG_CONTROL
    const json = new TextDecoder().decode(body.slice(1))
    expect(json).toBe('{"Attach":{"name":"a"}}')
  })

  it('encodes a resume watermark as an opt-in key with a string epoch', () => {
    // Key presence opts the connection into AttachBacklog replies; the epoch
    // exceeds Number's 2^53 precision, so it must ride as a string.
    const f: Frame = {
      type: 'control',
      msg: { kind: 'Attach', name: 'a', resume: { epoch: '1712345678901234567', offset: 42 } },
    }
    const wire = encode(f)
    const bodyLen = new DataView(wire.buffer).getUint32(0, false)
    const json = new TextDecoder().decode(wire.slice(5, 4 + bodyLen))
    expect(json).toBe(
      '{"Attach":{"name":"a","resume":{"epoch":"1712345678901234567","offset":42}}}',
    )
  })

  it('encodes SetProtected with a plain boolean', () => {
    const f: Frame = { type: 'control', msg: { kind: 'SetProtected', name: 'a', protected: true } }
    const wire = encode(f)
    const bodyLen = new DataView(wire.buffer).getUint32(0, false)
    const json = new TextDecoder().decode(wire.slice(5, 4 + bodyLen))
    expect(json).toBe('{"SetProtected":{"name":"a","protected":true}}')
  })

  it('parses an AttachBacklog announcement', () => {
    // Shape-lock against the Rust decoder: epoch is a JSON string (it exceeds
    // Number's 2^53 precision), full is a bool, end_offset a plain number.
    const frame = decodeControlJson(
      '{"AttachBacklog":{"name":"s","epoch":"9007199254740993","end_offset":2048,"full":false}}',
    )
    expect(frame).toEqual({
      type: 'control',
      msg: {
        kind: 'AttachBacklog',
        name: 's',
        epoch: '9007199254740993',
        end_offset: 2048,
        full: false,
      },
    })
  })

  it('parses a Sessions reply', () => {
    const f: Frame = {
      type: 'control',
      msg: { kind: 'Sessions', sessions: [{ name: 'amber-1-1-0-a', cwd: '/tmp', kind: 'shell', alive: true }] },
    }
    expect(roundtrip(f)).toEqual(f)
  })

  it('parses a Pi session fixture from the daemon wire', () => {
    const frame = decodeControlJson('{"Sessions":{"sessions":[{"name":"amber-1-1-0-pi","cwd":"/tmp","kind":"pi","alive":true}]}}')
    expect(frame).toEqual({
      type: 'control',
      msg: { kind: 'Sessions', sessions: [{ name: 'amber-1-1-0-pi', cwd: '/tmp', kind: 'pi', alive: true }] },
    })
  })

  it('skips (never rejects) a session with an unknown daemon kind from the wire', () => {
    // Forward compatibility (2026-09-14 outage): a newer daemon's kind must
    // degrade to a skipped entry, not throw away the whole Sessions list and
    // wedge the client in a connect/decode/drop loop. This deliberately
    // reverses the old reject-on-unknown-kind contract.
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    try {
      const frame = decodeControlJson('{"Sessions":{"sessions":[' +
        '{"name":"amber-1-1-0-a","cwd":"/tmp","kind":"shell","alive":true},' +
        '{"name":"amber-1-1-0-x","cwd":"/tmp","kind":"futurekind","alive":true}]}}')
      expect(frame).toEqual({
        type: 'control',
        msg: { kind: 'Sessions', sessions: [{ name: 'amber-1-1-0-a', cwd: '/tmp', kind: 'shell', alive: true }] },
      })
      expect(warn).toHaveBeenCalledTimes(1)
      expect(warn.mock.calls[0]?.[0]).toContain('futurekind')
      // A repeat frame with the same unknown kind stays silent (once-per-kind).
      const again = decodeControlJson('{"Sessions":{"sessions":[{"name":"amber-1-1-0-x","cwd":"/tmp","kind":"futurekind","alive":true}]}}')
      expect(again).toEqual({ type: 'control', msg: { kind: 'Sessions', sessions: [] } })
      expect(warn).toHaveBeenCalledTimes(1)
    } finally {
      warn.mockRestore()
    }
  })

  it('decodes a kind:muse session from the daemon wire', () => {
    // The exact 2026-09-14 outage payload shape: the daemon serves
    // kind:"muse" sessions and the client must accept them.
    const frame = decodeControlJson('{"Sessions":{"sessions":[{"name":"amber-1-1-33-x","cwd":"/tmp","kind":"muse","alive":true,"slot":6}]}}')
    expect(frame).toEqual({
      type: 'control',
      msg: { kind: 'Sessions', sessions: [{ name: 'amber-1-1-33-x', cwd: '/tmp', kind: 'muse', alive: true, slot: 6 }] },
    })
  })

  it('skips unknown kinds in SessionsChanged.added too', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    try {
      const frame = decodeControlJson('{"SessionsChanged":{"added":[' +
        '{"name":"amber-1-1-0-n","cwd":"/tmp","kind":"nextkind","alive":true}],"removed":[]}}')
      expect(frame).toEqual({ type: 'control', msg: { kind: 'SessionsChanged', added: [], removed: [] } })
      expect(warn).toHaveBeenCalledTimes(1)
    } finally {
      warn.mockRestore()
    }
  })

  it('still rejects malformed session entries', () => {
    expect(() => decodeControlJson('{"Sessions":{"sessions":[null]}}')).toThrow(/session kind/)
    expect(() => decodeControlJson('{"Sessions":{"sessions":[{"name":"amber-1-1-0-x","cwd":"/tmp","alive":true}]}}'))
      .toThrow(/session kind/)
    expect(() => decodeControlJson('{"Sessions":{"sessions":[{"name":"amber-1-1-0-x","cwd":"/tmp","kind":42,"alive":true}]}}'))
      .toThrow(/session kind/)
    expect(() => decodeControlJson('{"Sessions":{"sessions":{"nope":true}}}')).toThrow(/sessions payload/)
  })

  it('roundtrips an Activity control frame (daemon -> app)', () => {
    const f: Frame = { type: 'control', msg: { kind: 'Activity', name: 'amber-1-1-0-a' } }
    expect(roundtrip(f)).toEqual(f)
    // Lock the externally-tagged shape the daemon emits.
    const wire = encode(f)
    const bodyLen = new DataView(wire.buffer).getUint32(0, false)
    const json = new TextDecoder().decode(wire.slice(5, 4 + bodyLen))
    expect(json).toBe('{"Activity":{"name":"amber-1-1-0-a"}}')
  })

  it('roundtrips Focus in the exact Rust serde shape', () => {
    const f: Frame = { type: 'control', msg: { kind: 'Focus', name: 's' } }
    expect(roundtrip(f)).toEqual(f)
    const wire = encode(f)
    const bodyLen = new DataView(wire.buffer).getUint32(0, false)
    expect(new TextDecoder().decode(wire.slice(5, 4 + bodyLen)))
      .toBe('{"Focus":{"name":"s"}}')
  })

  it('decodes MemoryPressure with additive numeric and boolean defaults', () => {
    expect(decodeControlJson('{"MemoryPressure":{"level":"warning"}}')).toEqual({
      type: 'control',
      msg: { kind: 'MemoryPressure', level: 'warning', current_kb: 0, budget_kb: 0, blocked: false },
    })
    const full: Frame = {
      type: 'control',
      msg: { kind: 'MemoryPressure', level: 'critical', current_kb: 7_000_000, budget_kb: 8_000_000, blocked: true },
    }
    expect(roundtrip(full)).toEqual(full)
  })

  it('encodes the memory guard requests as the daemon expects them', () => {
    const json = (frame: Frame): unknown => JSON.parse(new TextDecoder().decode(encode(frame).slice(5)))
    expect(json({ type: 'control', msg: { kind: 'WatchMemoryGuard', version: 1 } }))
      .toEqual({ WatchMemoryGuard: { version: 1 } })
    expect(json({ type: 'control', msg: { kind: 'SetPaneMemoryLimit', name: 's', mb: 6144 } }))
      .toEqual({ SetPaneMemoryLimit: { name: 's', mb: 6144 } })
    expect(json({ type: 'control', msg: { kind: 'SetPaneMemoryLimit', name: 's', mb: null } }))
      .toEqual({ SetPaneMemoryLimit: { name: 's', mb: null } })
    expect(json({ type: 'control', msg: { kind: 'ResolvePause', name: 's', action: 'stop-biggest-job', since: 7 } }))
      .toEqual({ ResolvePause: { name: 's', action: 'stop-biggest-job', since: 7 } })
  })

  it('decodes a memory guard event, with or without its optional fields', () => {
    expect(decodeControlJson('{"MemoryGuard":{"kind":"job-killed","name":"s","job":{"label":"node","rss_kb":5,"certain":true},"limit_kb":8,"suggested_limit_kb":16,"at":1}}')).toEqual({
      type: 'control',
      msg: {
        kind: 'MemoryGuard',
        event: { kind: 'job-killed', name: 's', job: { label: 'node', rss_kb: 5, certain: true }, limit_kb: 8, suggested_limit_kb: 16, at: 1 },
      },
    })
    expect(decodeControlJson('{"MemoryGuard":{"kind":"outside-pressure","name":null,"job":{"label":"x"}}}')).toEqual({
      type: 'control',
      msg: {
        kind: 'MemoryGuard',
        event: { kind: 'outside-pressure', name: null, job: { label: 'x', rss_kb: 0, certain: false }, limit_kb: 0, suggested_limit_kb: 0, at: 0 },
      },
    })
  })

  it('skips a memory guard event of a kind it does not know', () => {
    const decoder = new Decoder()
    const wire = (json: string): Uint8Array => {
      const body = new TextEncoder().encode(json)
      const frame = new Uint8Array(5 + body.length)
      new DataView(frame.buffer).setUint32(0, 1 + body.length, false)
      frame.set(body, 5)
      return frame
    }
    decoder.feed(wire('{"MemoryGuard":{"kind":"from-the-future","name":"s"}}'))
    decoder.feed(wire('{"Activity":{"name":"s"}}'))
    expect(decoder.next()).toEqual({ type: 'control', msg: { kind: 'Activity', name: 's' } })
  })

  it('encodes the task manager requests as the daemon expects them', () => {
    const json = (frame: Frame): string => new TextDecoder().decode(encode(frame).slice(5))
    expect(json({ type: 'control', msg: { kind: 'GetTasks', request_id: 7, open: ['s'], history: true } }))
      .toBe('{"GetTasks":{"request_id":7,"open":["s"],"history":true}}')
    expect(json({
      type: 'control',
      msg: { kind: 'TaskAction', request_id: 8, pane: 's', pid: 5, start_time: 6, whole_tree: false, action: 'force-end' },
    })).toBe('{"TaskAction":{"request_id":8,"pane":"s","pid":5,"start_time":6,"whole_tree":false,"action":"force-end"}}')
  })

  const task = { pid: 5133, parent: 5120, start_time: 9, name: 'node', memory_kb: 100, paused: false, left_behind: false }
  const tasksFrame = (report: unknown): string => JSON.stringify({ Tasks: { request_id: 7, report } })
  const oneProcessReport = (process: unknown): unknown => ({
    sampled_at_ms: 5, source: 'cgroup2', machine: { cores: 16, cpu: 0 },
    panes: [{ name: 's', slot: 3, process_count: 2, paused_count: 0, left_behind_count: 0, not_listed: 0, processes: [process, { ...task, pid: 2 }] }],
    outside: [{ label: 'firefox', memory_kb: 9 }],
  })

  it('decodes a tasks report and keeps unmeasured values apart from zero', () => {
    const frame = decodeControlJson(tasksFrame(oneProcessReport({ ...task, script: 'vite.js', ports: [5173], cpu: 2080 })))
    if (frame.type !== 'control' || frame.msg.kind !== 'Tasks') throw new Error('expected Tasks')
    expect(frame.msg.request_id).toBe(7)
    const report = frame.msg.report!
    expect(report.machine.cpu).toBe(0)
    expect(report.machine.total_kb).toBeUndefined()
    expect(report.outside).toEqual([{ label: 'firefox', memory_kb: 9 }])
    const pane = report.panes[0]!
    expect(pane.cpu).toBeUndefined()
    expect(pane.main).toBeUndefined()
    expect(pane.processes![0]).toEqual({ ...task, script: 'vite.js', ports: [5173], cpu: 2080 })
    expect(pane.processes![1]).toEqual({ ...task, pid: 2, ports: [] })
  })

  it('drops a broken process and keeps the rest of the report', () => {
    const { pid: _pid, ...withoutPid } = task
    for (const broken of [withoutPid, { ...task, cpu: '1' }, null, 5]) {
      const frame = decodeControlJson(tasksFrame(oneProcessReport(broken)))
      if (frame.type !== 'control' || frame.msg.kind !== 'Tasks') throw new Error('expected Tasks')
      expect(frame.msg.report!.panes[0]!.processes!.map((p) => p.pid)).toEqual([2])
    }
  })

  it('answers null for a tasks report that is not a report', () => {
    for (const report of [null, 5, 'x', []]) expect(decodeTasksReport(report)).toBeNull()
    expect(decodeControlJson('{"Tasks":{"request_id":7,"report":5}}'))
      .toEqual({ type: 'control', msg: { kind: 'Tasks', request_id: 7, report: null } })
  })

  it('decodes the result of a task action, with and without an error', () => {
    expect(decodeControlJson('{"TaskActionDone":{"request_id":8,"reached":3}}'))
      .toEqual({ type: 'control', msg: { kind: 'TaskActionDone', request_id: 8, reached: 3, error: null } })
    expect(decodeControlJson('{"TaskActionDone":{"request_id":8,"reached":0,"error":"no"}}'))
      .toEqual({ type: 'control', msg: { kind: 'TaskActionDone', request_id: 8, reached: 0, error: 'no' } })
  })

  it('rejects an unknown MemoryPressure level', () => {
    expect(() => decodeControlJson('{"MemoryPressure":{"level":"severe"}}'))
      .toThrow(/pressure level/)
  })

  it('decodes ResourcePressure with a default blocked flag and rejects unknown variants', () => {
    expect(decodeControlJson('{"ResourcePressure":{"level":"critical","causes":["cpu","io"]}}')).toEqual({
      type: 'control',
      msg: { kind: 'ResourcePressure', level: 'critical', causes: ['cpu', 'io'], blocked: false },
    })
    expect(() => decodeControlJson('{"ResourcePressure":{"level":"warning","causes":["cpu"]}}'))
      .toThrow(/resource pressure level/)
    expect(() => decodeControlJson('{"ResourcePressure":{"level":"critical","causes":["network"]}}'))
      .toThrow(/resource pressure cause/)
  })

  it('roundtrips the version 2 resource-pressure subscription', () => {
    const frame: Frame = { type: 'control', msg: { kind: 'WatchMemoryPressure', version: 2 } }
    expect(roundtrip(frame)).toEqual(frame)
  })

  it('skips a well-framed unknown control and decodes the following frame', () => {
    const unknownJson = new TextEncoder().encode('{"FutureControl":{"version":2}}')
    const unknown = new Uint8Array(5 + unknownJson.length)
    new DataView(unknown.buffer).setUint32(0, 1 + unknownJson.length, false)
    unknown[4] = 0
    unknown.set(unknownJson, 5)
    const known = encode({ type: 'control', msg: { kind: 'Activity', name: 'still-connected' } })
    const wire = new Uint8Array(unknown.length + known.length)
    wire.set(unknown)
    wire.set(known, unknown.length)

    const d = new Decoder()
    d.feed(wire)
    expect(d.next()).toEqual({ type: 'control', msg: { kind: 'Activity', name: 'still-connected' } })
  })

  it('encodes DumpBacklog externally-tagged to match serde', () => {
    const f: Frame = { type: 'control', msg: { kind: 'DumpBacklog', name: 's' } }
    const wire = encode(f)
    const bodyLen = new DataView(wire.buffer).getUint32(0, false)
    const json = new TextDecoder().decode(wire.slice(5, 4 + bodyLen))
    expect(json).toBe('{"DumpBacklog":{"name":"s"}}')
  })

  it('decodes a Backlog reply (Vec<u8> as numeric array) into a Uint8Array', () => {
    // Mirror serde's exact JSON: {"Backlog":{"name":"s","data":[0,65,255]}}.
    const json = '{"Backlog":{"name":"s","data":[0,65,255]}}'
    const jsonBytes = new TextEncoder().encode(json)
    const body = new Uint8Array(1 + jsonBytes.length)
    body[0] = 0 // TAG_CONTROL
    body.set(jsonBytes, 1)
    const wire = new Uint8Array(4 + body.length)
    new DataView(wire.buffer).setUint32(0, body.length, false)
    wire.set(body, 4)

    const d = new Decoder()
    d.feed(wire)
    const out = d.next()
    expect(out).toEqual({
      type: 'control',
      msg: { kind: 'Backlog', name: 's', data: new Uint8Array([0, 65, 255]) },
    })
  })

  it('roundtrips a Backlog frame preserving raw bytes', () => {
    const f: Frame = {
      type: 'control',
      msg: { kind: 'Backlog', name: 's', data: new Uint8Array([0, 1, 255, 27, 91, 50, 74]) },
    }
    expect(roundtrip(f)).toEqual(f)
  })

  it('decodes byte-at-a-time and across chunk splits', () => {
    const f: Frame = { type: 'data', session: 's', bytes: new Uint8Array([10, 13, 0, 255]) }
    const wire = encode(f)
    const d = new Decoder()
    for (const b of wire) {
      expect(d.next()).toBeNull()
      d.feed(new Uint8Array([b]))
    }
    expect(d.next()).toEqual(f)
  })

  it('rejects invalid UTF-8 in control and session-name ingress', () => {
    const control = new Uint8Array([0, 0, 0, 2, 0, 0xc3])
    const controlDecoder = new Decoder(); controlDecoder.feed(control)
    expect(() => controlDecoder.next()).toThrow()

    const data = new Uint8Array([0, 0, 0, 4, 1, 0, 1, 0xff])
    const dataDecoder = new Decoder(); dataDecoder.feed(data)
    expect(() => dataDecoder.next()).toThrow()
  })

  it('rejects an oversized length prefix', () => {
    const d = new Decoder()
    const bad = new Uint8Array(5)
    new DataView(bad.buffer).setUint32(0, 64 * 1024 * 1024 + 1, false)
    d.feed(bad)
    expect(() => d.next()).toThrow()
  })

  it('does not re-copy the pending buffer on every feed', () => {
    // feed() used to allocate a whole new Uint8Array of (buffered + chunk) per
    // socket chunk, so accumulating one big frame was O(n^2): a 2 MiB Attach
    // backlog arriving in 64 KiB chunks copied ~32 MB through the allocator to
    // receive 2 MB. That is the utilityProcess's single largest garbage source.
    //
    // Asserted by counting bytes copied, which is the property that matters and
    // is stable across implementations: total copying to assemble one frame must
    // stay within a small constant multiple of the frame, not scale with the
    // square of the chunk count.
    const CHUNK = 64 * 1024
    const CHUNKS = 32
    const payload = new Uint8Array(CHUNK * CHUNKS)
    const wire = encode({ type: 'data', session: 's', bytes: payload })

    let copied = 0
    const realSet = Uint8Array.prototype.set
    // Count every bulk copy the decoder performs while assembling the frame.
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    ;(Uint8Array.prototype as any).set = function (this: Uint8Array, src: ArrayLike<number>, off?: number) {
      copied += (src as ArrayLike<number>).length ?? 0
      return realSet.call(this, src as never, off as never)
    }
    try {
      const d = new Decoder()
      for (let i = 0; i < wire.length; i += CHUNK) d.feed(wire.subarray(i, i + CHUNK))
      const out = d.next()
      expect(out?.type).toBe('data')
    } finally {
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      ;(Uint8Array.prototype as any).set = realSet
    }
    // Quadratic assembly copies ~CHUNKS/2 x the payload (~32 MB here). Linear
    // assembly copies it a small number of times. 4x is generous headroom that
    // still fails hard on the old behaviour.
    expect(copied).toBeLessThan(wire.length * 4)
  })

  it('releases buffered memory once frames are consumed', () => {
    // A read cursor alone would leak: the underlying buffer would keep every
    // frame ever received. Consumed bytes must actually be reclaimed, or a
    // long-lived pane connection grows without bound.
    const d = new Decoder()
    const f: Frame = { type: 'data', session: 's', bytes: new Uint8Array(64 * 1024) }
    for (let i = 0; i < 50; i++) {
      d.feed(encode(f))
      expect(d.next()).not.toBeNull()
      expect(d.next()).toBeNull()
    }
    expect(d.buffered()).toBe(0)
  })

  it('roundtrips a backlog frame on its own binary tag', () => {
    // A scrollback dump no longer rides ControlMsg.Backlog, whose serde form is
    // a JSON numeric array: a 2 MiB ring arrived as ~8 MB of decimal text and
    // was parsed into a 2-million-element Array before Uint8Array.from.
    const f: Frame = { type: 'backlog', session: 'amber-1-1-0-a', bytes: new Uint8Array([0, 27, 91, 255, 10]) }
    expect(roundtrip(f)).toEqual(f)
    expect(encode(f)[4]).toBe(2) // TAG_BACKLOG
  })

  it('keeps backlog and data frames distinct with identical payloads', () => {
    // Same body layout, so a decode that ignored the tag would write a
    // scrollback dump straight into the pane's terminal.
    const bytes = new Uint8Array([1, 2, 3])
    const d: Frame = { type: 'data', session: 's', bytes }
    const b: Frame = { type: 'backlog', session: 's', bytes }
    expect(encode(d)).not.toEqual(encode(b))
    expect(roundtrip(d)).toEqual(d)
    expect(roundtrip(b)).toEqual(b)
  })

  it('still decodes a legacy JSON Backlog control message', () => {
    // Back-compat: a NEW app talking to an OLDER daemon must still understand
    // the numeric-array form.
    const f: Frame = { type: 'control', msg: { kind: 'Backlog', name: 's', data: new Uint8Array([7, 8]) } }
    expect(roundtrip(f)).toEqual(f)
  })

  it('rejects a truncated data/backlog frame instead of reading past it', () => {
    // The read buffer is intentionally over-sized for reuse, so a corrupt length
    // prefix must be caught explicitly — otherwise the name header is read from
    // whatever bytes happen to follow, and the frame decodes to a garbage
    // session name rather than an error.
    for (const tag of [1, 2]) {
      const d = new Decoder()
      d.feed(new Uint8Array([0, 0, 0, 1, tag])) // len=1: tag only, no name header
      expect(() => d.next()).toThrow(/truncated/)
    }
    // Name length that runs past the frame's own end.
    const d = new Decoder()
    d.feed(new Uint8Array([0, 0, 0, 3, 1, 0, 200])) // len=3, nameLen=200
    expect(() => d.next()).toThrow(/truncated/)
  })

  it('decodes several frames from one chunk', () => {
    // The cursor must advance frame-to-frame within a single fed chunk.
    const a: Frame = { type: 'data', session: 'a', bytes: new Uint8Array([1, 2]) }
    const b: Frame = { type: 'control', msg: { kind: 'Activity', name: 'x' } }
    const wa = encode(a), wb = encode(b)
    const both = new Uint8Array(wa.length + wb.length)
    both.set(wa, 0); both.set(wb, wa.length)
    const d = new Decoder()
    d.feed(both)
    expect(d.next()).toEqual(a)
    expect(d.next()).toEqual(b)
    expect(d.next()).toBeNull()
  })

  it('encodes GetUsage as a bare string, matching serde unit variants', () => {
    const request: Frame = { type: 'control', msg: { kind: 'GetUsage' } }
    expect(roundtrip(request)).toEqual(request)
    expect(new TextDecoder().decode(encode(request).slice(5))).toBe('"GetUsage"')
  })

  it('roundtrips the additive RefreshUsage request', () => {
    const request: Frame = { type: 'control', msg: { kind: 'RefreshUsage' } }
    expect(roundtrip(request)).toEqual(request)
    expect(new TextDecoder().decode(encode(request).slice(5))).toBe('"RefreshUsage"')
  })

  it('decodes a Usage reply with all fields', () => {
    expect(
      decodeControlJson(
        JSON.stringify({
          Usage: {
            providers: [
              {
                provider: 'claude',
                plan: 'pro',
                gauges: [
                  { kind: 'session', label: '5h window', percent: 15, resets_at: 1788328800, stale: false },
                ],
                updated: 1788300000,
                state: 'ok',
                detail: null,
              },
            ],
          },
        }),
      ),
    ).toEqual({
      type: 'control',
      msg: {
        kind: 'Usage',
        providers: [
          {
            provider: 'claude',
            plan: 'pro',
            gauges: [
              { kind: 'session', label: '5h window', percent: 15, resets_at: 1788328800, stale: false },
            ],
            updated: 1788300000,
            state: 'ok',
            detail: null,
          },
        ],
      },
    })
  })

  it('tolerates a Usage row that omits every optional field', () => {
    expect(
      decodeControlJson(JSON.stringify({ Usage: { providers: [{ provider: 'grok', state: 'unavailable' }] } })),
    ).toEqual({
      type: 'control',
      msg: {
        kind: 'Usage',
        providers: [
          { provider: 'grok', plan: null, gauges: [], updated: 0, state: 'unavailable', detail: null },
        ],
      },
    })
  })
})
