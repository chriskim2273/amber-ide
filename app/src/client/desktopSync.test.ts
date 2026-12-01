import { afterEach, describe, expect, it, vi } from 'vitest'
import type { Frame } from '../shared/proto'
import { startDesktopSessionSync } from './desktopSync'

describe('desktop session sync', () => {
  afterEach(() => { vi.useRealTimers() })

  it('polls the session list and never subscribes to WatchSessions', () => {
    vi.useFakeTimers()
    const sent: Frame[] = []
    const stop = startDesktopSessionSync({ send: (frame) => { sent.push(frame) } }, 2_000)
    expect(sent.map((frame) => frame.type === 'control' ? frame.msg.kind : '')).toEqual([
      'WatchMemoryPressure',
      'ListSessionsDetailed',
    ])
    vi.advanceTimersByTime(2_000)
    expect(sent.at(-1)).toEqual({ type: 'control', msg: { kind: 'ListSessionsDetailed' } })
    expect(sent.some((frame) => frame.type === 'control' && frame.msg.kind === 'WatchSessions')).toBe(false)
    const count = sent.length
    stop()
    vi.advanceTimersByTime(4_000)
    expect(sent.length).toBe(count)
  })
})
