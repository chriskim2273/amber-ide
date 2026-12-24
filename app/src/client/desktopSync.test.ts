import { afterEach, describe, expect, it, vi } from 'vitest'
import type { Frame, MemoryGuardEvent } from '../shared/proto'
import { changesSessions, startDesktopSessionSync } from './desktopSync'

describe('desktop session sync', () => {
  afterEach(() => { vi.useRealTimers() })

  it('polls the session list and never subscribes to WatchSessions', () => {
    vi.useFakeTimers()
    const sent: Frame[] = []
    const stop = startDesktopSessionSync({ send: (frame) => { sent.push(frame) } }, 2_000)
    expect(sent.map((frame) => frame.type === 'control' ? frame.msg.kind : '')).toEqual([
      'WatchMemoryPressure',
      'WatchMemoryGuard',
      'ListSessionsDetailed',
    ])
    expect(sent[1]).toEqual({ type: 'control', msg: { kind: 'WatchMemoryGuard', version: 1 } })
    vi.advanceTimersByTime(2_000)
    expect(sent.at(-1)).toEqual({ type: 'control', msg: { kind: 'ListSessionsDetailed' } })
    expect(sent.some((frame) => frame.type === 'control' && frame.msg.kind === 'WatchSessions')).toBe(false)
    const count = sent.length
    stop()
    vi.advanceTimersByTime(4_000)
    expect(sent.length).toBe(count)
  })

  it('does not wait for the poll to show that a pane was paused', () => {
    const frame = (kind: MemoryGuardEvent['kind']): Frame => ({
      type: 'control',
      msg: { kind: 'MemoryGuard', event: { kind, name: 's', job: null, limit_kb: 0, suggested_limit_kb: 0, at: 0 } },
    })
    expect((['paused', 'resumed', 'agent-parked'] as const).every((kind) => changesSessions(frame(kind)))).toBe(true)
    expect((['job-killed', 'agent-killed', 'outside-pressure'] as const).some((kind) => changesSessions(frame(kind)))).toBe(false)
    expect(changesSessions({ type: 'control', msg: { kind: 'Activity', name: 's' } })).toBe(false)
  })
})
