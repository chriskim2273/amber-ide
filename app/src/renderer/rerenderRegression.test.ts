import { readFileSync } from 'node:fs'
import { describe, expect, it } from 'vitest'
import { fmtMem } from './SplitView'
import { memoryLabel } from './memoryLabel'
import { memoryBannerLabel } from './pressureBannerLatch'
import { initialState, reduce } from './store'
import type { SessionInfo } from '../shared/proto'

describe('amber web re-render regression', () => {
  it('shares one memory label across the header, the banner, and the reducer', () => {
    for (const kb of [0, 512, 512_000, 512_100, 512_512, 22_940_536, 23_005_472, 23_068_672]) {
      expect(fmtMem(kb)).toBe(memoryLabel(kb))
      expect(memoryBannerLabel(kb)).toBe(memoryLabel(kb))
    }
  })

  it('does not mark the visible tab seen on every activity seq', () => {
    const src = readFileSync(new URL('./main.tsx', import.meta.url), 'utf8')
    const marker = 'Deliberately NOT tied to `state.seq`'
    const at = src.indexOf(marker)
    expect(at).toBeGreaterThan(0)
    const effect = src.slice(at, src.indexOf('Place pending splits', at))
    expect(effect).toContain('}, [visibleKey, pocketCommandActive])')
    expect(effect).not.toMatch(/\[visibleKey,[^\]]*seq/)
  })

  it('refreshes session metadata when the Git branch changes', () => {
    const session: SessionInfo = {
      name: 'amber-1-1-0-a', cwd: '/w', kind: 'shell', alive: true, branch: 'main',
    }
    const state = reduce(initialState(), { kind: 'Sessions', sessions: [session] })
    const changed = reduce(state, { kind: 'Sessions', sessions: [{ ...session, branch: 'topic' }] })
    expect(changed.sessions[0]?.branch).toBe('topic')
  })

  it('drops a live telemetry burst that does not change chrome', () => {
    const session: SessionInfo = {
      name: 'amber-1-1-0-a', cwd: '/w', kind: 'shell', alive: true, slot: 4, title: 'Work',
    }
    let state = reduce(initialState(), { kind: 'Sessions', sessions: [session] })
    state = reduce(state, { kind: 'Activity', name: session.name })
    state = reduce(state, { kind: 'Memory', name: session.name, rssKb: 22_940_536, growing: false })
    state = reduce(state, {
      kind: 'MemoryPressure', level: 'warning', currentKb: 22_940_536,
      budgetKb: 29_360_128, blocked: false,
    })
    const settled = state
    state = reduce(state, { kind: 'Sessions', sessions: [{ ...session, updated: 99 }] })
    state = reduce(state, { kind: 'Activity', name: session.name })
    state = reduce(state, { kind: 'Memory', name: session.name, rssKb: 23_005_472, growing: false })
    state = reduce(state, {
      kind: 'MemoryPressure', level: 'warning', currentKb: 23_005_472,
      budgetKb: 29_360_128, blocked: false,
    })
    expect(state).toBe(settled)
  })

  it('replays a 45-pane burst touching only the changed pane', () => {
    const sessions: SessionInfo[] = Array.from({ length: 45 }, (_, i) => ({
      name: `amber-1-1-${i}-s${i}`, cwd: '/w', kind: 'shell', alive: true, slot: i + 1,
    }))
    let state = reduce(initialState(), { kind: 'Sessions', sessions })
    for (const session of sessions) {
      state = reduce(state, { kind: 'Memory', name: session.name, rssKb: 100_000, growing: false })
    }
    const settled = state
    // Same-label jitter for every pane: no new state at all.
    for (const session of sessions) {
      state = reduce(state, { kind: 'Memory', name: session.name, rssKb: 100_100, growing: false })
    }
    expect(state).toBe(settled)
    // One pane crosses its label: only its entry is replaced, so readers
    // memoized per pane keep skipping the other 44.
    const target = sessions[20]!
    const crossed = reduce(settled, { kind: 'Memory', name: target.name, rssKb: 200_000, growing: false })
    expect(crossed).not.toBe(settled)
    expect(crossed.mem[target.name]).toEqual({ rssKb: 200_000, growing: false })
    for (const session of sessions) {
      if (session.name !== target.name) expect(crossed.mem[session.name]).toBe(settled.mem[session.name])
    }
    // Rename + close + reuse inside the same burst.
    const renamed = reduce(crossed, { kind: 'TitleSet', name: target.name, title: 'Hot' })
    expect(renamed.sessions[0]).toBe(crossed.sessions[0])
    expect(renamed.sessions[44]).toBe(crossed.sessions[44])
    expect(renamed.sessions.find((session) => session.name === target.name)?.title).toBe('Hot')
    let reused = reduce(renamed, { kind: 'SessionsChanged', added: [], removed: [target.name] })
    reused = reduce(reused, { kind: 'Memory', name: target.name, rssKb: 900_000, growing: true })
    reused = reduce(reused, { kind: 'SessionsChanged', added: [{ ...target }], removed: [] })
    expect(reused.sessions).toHaveLength(45)
    expect(reused.mem[target.name]).toBeUndefined()
    expect(reused.mem[sessions[0]!.name]).toBe(crossed.mem[sessions[0]!.name])
  })
})
