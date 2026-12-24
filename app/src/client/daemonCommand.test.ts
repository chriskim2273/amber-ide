import { describe, it, expect, vi } from 'vitest'
import type { Frame } from '../shared/proto'

// `commands.ts` holds the mapping precisely so this test needs no live socket:
// importing `index.ts` would boot the utility process's parent port.
import { handleDaemonCommand, type DaemonCommand } from './commands'

function sent(cmd: DaemonCommand): Frame[] {
  const out: Frame[] = []
  handleDaemonCommand({ send: (f: Frame) => out.push(f) }, cmd)
  return out
}

describe('handleDaemonCommand', () => {
  it('maps friendly title updates and optional create titles', () => {
    expect(sent({ cmd: 'setTitle', name: 'amber-1-1-0-a', title: 'Build' })).toEqual([
      { type: 'control', msg: { kind: 'SetTitle', name: 'amber-1-1-0-a', title: 'Build' } },
    ])
    expect(sent({ cmd: 'create', name: 'amber-1-1-0-a', cwd: '/tmp', sessionKind: 'shell', title: 'Build' })).toEqual([
      { type: 'control', msg: { kind: 'Create', name: 'amber-1-1-0-a', cwd: '/tmp', sessionKind: 'shell', title: 'Build' } },
    ])
  })

  it('maps manual refresh to a background refresh request', () => {
    expect(sent({ cmd: 'getUsage', refresh: true })).toEqual([{ type: 'control', msg: { kind: 'RefreshUsage' } }])
  })

  it('maps the getUsage gesture to a GetUsage control message', () => {
    expect(sent({ cmd: 'getUsage' })).toEqual([{ type: 'control', msg: { kind: 'GetUsage' } }])
  })

  it('still maps the gestures it already carried', () => {
    expect(sent({ cmd: 'kill', name: 's' })).toEqual([
      { type: 'control', msg: { kind: 'Kill', name: 's' } },
    ])
    expect(sent({ cmd: 'snapshot' })).toEqual([{ type: 'control', msg: { kind: 'Snapshot' } }])
    expect(sent({ cmd: 'getMemoryBudget' })).toEqual([
      { type: 'control', msg: { kind: 'GetMemoryBudget' } },
    ])
  })

  it('maps capability discovery and detailed-memory requests', () => {
    expect(sent({ cmd: 'getCapabilities' })).toEqual([{ type: 'control', msg: { kind: 'GetCapabilities' } }])
    expect(sent({ cmd: 'getMemoryDetails' })).toEqual([{ type: 'control', msg: { kind: 'GetMemoryDetails' } }])
  })

  it('asks for the tasks and acts on one process', () => {
    expect(sent({ cmd: 'getTasks', requestId: 7, open: ['s'], history: true })).toEqual([
      { type: 'control', msg: { kind: 'GetTasks', request_id: 7, open: ['s'], history: true } },
    ])
    const request = { pane: 's', pid: 41, start_time: 9, whole_tree: true, action: 'end' as const }
    expect(sent({ cmd: 'taskAction', requestId: 8, request })).toEqual([
      { type: 'control', msg: { kind: 'TaskAction', request_id: 8, ...request } },
    ])
  })

  it('sends limits and pause decisions, and asks at once what became of them', () => {
    const list = { type: 'control', msg: { kind: 'ListSessionsDetailed' } }
    expect(sent({ cmd: 'setPaneMemoryLimit', name: 's', mb: 6144 })).toEqual([
      { type: 'control', msg: { kind: 'SetPaneMemoryLimit', name: 's', mb: 6144 } }, list,
    ])
    expect(sent({ cmd: 'setPaneMemoryLimit', name: 's', mb: null })).toEqual([
      { type: 'control', msg: { kind: 'SetPaneMemoryLimit', name: 's', mb: null } }, list,
    ])
    expect(sent({ cmd: 'resolvePause', name: 's', action: 'continue', since: 7 })).toEqual([
      { type: 'control', msg: { kind: 'ResolvePause', name: 's', action: 'continue', since: 7 } }, list,
    ])
  })

  it('maps protection toggles to SetProtected control messages', () => {
    expect(sent({ cmd: 'setProtected', name: 's', protected: true })).toEqual([
      { type: 'control', msg: { kind: 'SetProtected', name: 's', protected: true } },
    ])
    expect(sent({ cmd: 'setProtected', name: 's', protected: false })).toEqual([
      { type: 'control', msg: { kind: 'SetProtected', name: 's', protected: false } },
    ])
  })

  it('routes a requestId dump to the isolated dump client, not the shared connection', () => {
    const out: Frame[] = []
    const dumps = { request: vi.fn(), cancel: vi.fn() }
    handleDaemonCommand({ send: (f: Frame) => out.push(f) }, { cmd: 'dumpBacklog', name: 's', requestId: 7 }, dumps)
    expect(dumps.request).toHaveBeenCalledWith(7, 's')
    expect(out).toEqual([])
  })

  it('keeps a name-only dump on the legacy shared-connection path', () => {
    const out: Frame[] = []
    const dumps = { request: vi.fn(), cancel: vi.fn() }
    handleDaemonCommand({ send: (f: Frame) => out.push(f) }, { cmd: 'dumpBacklog', name: 's' }, dumps)
    expect(dumps.request).not.toHaveBeenCalled()
    expect(out).toEqual([{ type: 'control', msg: { kind: 'DumpBacklog', name: 's' } }])
  })

  it('routes cancelDump to the isolated dump client; harmless without one', () => {
    const dumps = { request: vi.fn(), cancel: vi.fn() }
    handleDaemonCommand({ send: () => {} }, { cmd: 'cancelDump', requestId: 7 }, dumps)
    expect(dumps.cancel).toHaveBeenCalledWith(7)
    expect(() => handleDaemonCommand({ send: () => {} }, { cmd: 'cancelDump', requestId: 7 })).not.toThrow()
    // A requestId dump with no isolated client still goes out legacy-style.
    const out: Frame[] = []
    handleDaemonCommand({ send: (f: Frame) => out.push(f) }, { cmd: 'dumpBacklog', name: 's', requestId: 7 })
    expect(out).toEqual([{ type: 'control', msg: { kind: 'DumpBacklog', name: 's' } }])
  })

  it('maps closed-pane list, reopen, and forget', () => {
    expect(sent({ cmd: 'listClosed' })).toEqual([{ type: 'control', msg: { kind: 'ListClosed' } }])
    expect(sent({ cmd: 'reopenClosed', id: 'ab', name: 'amber-1-1-0-a' })).toEqual([
      { type: 'control', msg: { kind: 'ReopenClosed', id: 'ab', name: 'amber-1-1-0-a' } },
    ])
    expect(sent({ cmd: 'forgetClosed', id: 'ab' })).toEqual([
      { type: 'control', msg: { kind: 'ForgetClosed', id: 'ab' } },
    ])
  })
})
