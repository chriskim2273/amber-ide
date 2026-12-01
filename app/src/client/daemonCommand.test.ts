import { describe, it, expect } from 'vitest'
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

  it('maps protection toggles to SetProtected control messages', () => {
    expect(sent({ cmd: 'setProtected', name: 's', protected: true })).toEqual([
      { type: 'control', msg: { kind: 'SetProtected', name: 's', protected: true } },
    ])
    expect(sent({ cmd: 'setProtected', name: 's', protected: false })).toEqual([
      { type: 'control', msg: { kind: 'SetProtected', name: 's', protected: false } },
    ])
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
