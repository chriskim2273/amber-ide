import { act, createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import type { MemoryDetailsReport } from '../shared/proto'
import { TaskManager, type TaskManagerProps } from './TaskManager'
import { MEMORY_HEAVY_THRESHOLD_KIB, applyMemoryDetails, hasBoundIncarnation, indexResourceRows, isRepeatActivationKey, isUserFrozenRow, matchMemoryDetails, memoryDetailBreakdown, memoryDetailPrimaryKb, memoryFigure, memorySampleAgeLabel, planReviewFreeze, resourceGroupLabel, resourceRows, resourceStateLabel, reviewMemoryHeavy, reviewSelectionKey, sortResourceRows, tabPeerNames, type ResourceRow } from './resourceManager'
import { withFakeDom } from './mountedTestDom'

/** What a daemon without the task manager leaves to show. */
const legacy: Pick<TaskManagerProps, 'report' | 'missing' | 'onOpen' | 'onAct' | 'onShow'> = {
  report: null, missing: true, onOpen: () => {}, onAct: async () => ({ reached: 0, error: null }), onShow: () => {},
}

/** The actions in the menu of one pane. */
async function menuOf(props: TaskManagerProps, title: string): Promise<string[]> {
  return withFakeDom(async ({ container }) => {
    const { createRoot } = await import('react-dom/client')
    const root = createRoot(container as unknown as Element)
    try {
      await act(async () => { root.render(createElement(TaskManager, props)) })
      await act(async () => { container.querySelector(`[aria-label="Actions for ${title}"]`)!.click() })
      return container.querySelectorAll('[role="menuitem"]').map((item) => item.textContent)
    } finally {
      await act(async () => { root.unmount() })
    }
  })
}

describe('resourceRows', () => {
  it('sorts by measured memory and labels user freezes apart from pressure parks', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/proj/a', kind: 'pi', alive: true, slot: 2, run_state: 'claude' },
        { name: 'amber-1-1-1-b', cwd: '/proj/b', kind: 'claude', alive: true, slot: 1, run_state: 'suspended', title: 'Notes' },
        { name: 'amber-1-2-0-c', cwd: '/proj/c', kind: 'shell', alive: true, slot: 4, run_state: null },
        { name: 'amber-1-2-1-d', cwd: '/proj/d', kind: 'codex', alive: true, slot: 3, run_state: 'resource-suspended' },
      ],
      { 'amber-1-1-0-a': { rssKb: 100 * 1024 }, 'amber-1-2-1-d': { rssKb: 800 * 1024 } },
      new Set(['amber-1-1-1-b', 'amber-1-2-0-c']),
      {},
    )
    expect(rows.map((row) => row.name)).toEqual([
      'amber-1-2-1-d',
      'amber-1-1-0-a',
      'amber-1-1-1-b',
      'amber-1-2-0-c',
    ])
    expect(rows[0]?.stateLabel).toBe('Parked for resources')
    expect(rows[2]?.stateLabel).toBe('Frozen by you')
    expect(rows[2]?.title).toBe('Notes')
    expect(rows[3]?.stateLabel).toBe('Frozen by you')
    expect(resourceStateLabel({ alive: false, frozen: false, kind: 'pi', runState: 'claude' })).toBe('Exited')
  })

  it('shows a pause first, and a missing limit only where limits exist', () => {
    const paused = { since: 1, grew_kb: 1, over_ms: 1, current_kb: 1, biggest: null, can_freeze: false, auto_resume: true }
    const sessions = [
      { name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', alive: true, slot: 1, paused, memory_limit_kb: 8 },
      { name: 'amber-1-1-1-b', cwd: '/b', kind: 'shell', alive: true, slot: 2, memory_limit_kb: 0 },
      { name: 'amber-1-1-2-c', cwd: '/c', kind: 'shell', alive: false, slot: 3, memory_limit_kb: 0 },
    ]
    const rows = resourceRows(sessions, {}, new Set(), {}, true)
    expect(rows.map((row) => row.stateLabel)).toEqual(['Paused: low memory', 'Running', 'Exited'])
    expect(rows.map((row) => row.limitUnavailable)).toEqual([false, true, false])
    const old = resourceRows(sessions, {}, new Set(), {})
    expect(old.some((row) => row.limitUnavailable)).toBe(false)
    const html = renderToStaticMarkup(createElement(TaskManager, {
      ...legacy,
      rows, onClose: () => {}, onFreeze: () => {}, onUnfreeze: () => {}, onKill: () => {},
      onFreezeTab: () => {}, onUnfreezeTab: () => {},
    }))
    expect(html.split('limit unavailable').length - 1).toBe(1)
  })

  it('groups tab peers by the name-encoded workspace and tab', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', alive: true, slot: 1 },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'pi', alive: true, slot: 2 },
        { name: 'amber-1-2-0-c', cwd: '/c', kind: 'pi', alive: true, slot: 3 },
      ],
      {},
      new Set(),
      {},
    )
    expect(tabPeerNames(rows, 'amber-1-1-0-a')).toEqual(['amber-1-1-0-a', 'amber-1-1-1-b'])
  })

  it('never invents a row for a stale memory entry with no session', () => {
    const rows = resourceRows(
      [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', alive: true, slot: 1 }],
      { 'amber-1-9-9-ghost': { rssKb: 900 * 1024 } },
      new Set(),
      {},
    )
    expect(rows.map((row) => row.name)).toEqual(['amber-1-1-0-a'])
    expect(rows[0]?.rssKb).toBeNull()
  })
})

describe('indexResourceRows', () => {
  it('precomputes peers, user-frozen state and the summary in one index', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'pi', alive: true, slot: 1, run_state: 'claude' },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'shell', alive: true, slot: 2 },
        { name: 'amber-1-2-0-c', cwd: '/c', kind: 'pi', alive: true, slot: 3, run_state: 'suspended' },
        { name: 'plain', cwd: '/d', kind: 'shell', alive: true, slot: 4 },
      ],
      { 'amber-1-1-0-a': { rssKb: 100 * 1024 } },
      new Set(['amber-1-1-1-b']),
      {},
    )
    const index = indexResourceRows(rows)
    expect(index.peersByName.get('amber-1-1-0-a')).toEqual(['amber-1-1-0-a', 'amber-1-1-1-b'])
    expect(index.peersByName.get('amber-1-2-0-c')).toEqual(['amber-1-2-0-c'])
    // A name encoding no workspace/tab is its own only peer.
    expect(index.peersByName.get('plain')).toEqual(['plain'])
    expect(index.userFrozenByName.get('amber-1-1-0-a')).toBe(false)
    expect(index.userFrozenByName.get('amber-1-1-1-b')).toBe(true)
    // Daemon `suspended` counts as user-frozen; a pressure park does not.
    expect(index.userFrozenByName.get('amber-1-2-0-c')).toBe(true)
    expect(isUserFrozenRow({ frozen: false, runState: 'resource-suspended' })).toBe(false)
    // Tab 1 is not fully frozen (a runs); tab 2's only pane is frozen.
    expect(index.tabFrozenByName.get('amber-1-1-0-a')).toBe(false)
    expect(index.tabFrozenByName.get('amber-1-1-1-b')).toBe(false)
    expect(index.tabFrozenByName.get('amber-1-2-0-c')).toBe(true)
    expect(index.summary).toEqual({
      measuredKb: 100 * 1024,
      measuredCount: 1,
      unmeasuredCount: 3,
      frozenCount: 2,
      partial: true,
      figures: [{ kind: 'streamed', label: 'measured', kib: 100 * 1024, count: 1 }],
      unknownCount: 3,
    })
    expect(tabPeerNames(rows, 'ghost')).toEqual(['ghost'])
    expect(tabPeerNames(rows, 'plain')).toEqual(['plain'])
  })

  it('indexes peers and frozen counts once across a 45-pane set', () => {
    const sessions = Array.from({ length: 45 }, (_, i) => {
      const tab = Math.floor(i / 15) + 1
      const ord = i % 15
      return { name: `amber-1-${tab}-${ord}-s${i}`, cwd: '/w', kind: 'shell', alive: true, slot: i + 1 }
    })
    const frozen = new Set(sessions.slice(0, 15).map((session) => session.name))
    const mem: Record<string, { rssKb: number }> = {}
    for (const session of sessions) mem[session.name] = { rssKb: 1024 }
    const index = indexResourceRows(resourceRows(sessions, mem, frozen, {}))
    expect(index.peersByName.get('amber-1-1-0-s0')).toHaveLength(15)
    expect(index.peersByName.get('amber-1-3-14-s44')).toHaveLength(15)
    expect(index.tabFrozenByName.get('amber-1-1-7-s7')).toBe(true)
    expect(index.tabFrozenByName.get('amber-1-2-7-s22')).toBe(false)
    expect(index.summary).toEqual({
      measuredKb: 45 * 1024,
      measuredCount: 45,
      unmeasuredCount: 0,
      frozenCount: 15,
      partial: false,
      figures: [{ kind: 'streamed', label: 'measured', kib: 45 * 1024, count: 45 }],
      unknownCount: 0,
    })
  })

  it('excludes exited peers from a grouped tab', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', alive: true, slot: 1 },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'pi', alive: false, slot: 2 },
        { name: 'amber-1-2-0-c', cwd: '/c', kind: 'pi', alive: true, slot: 3 },
      ],
      {},
      new Set(),
      {},
    )
    expect(tabPeerNames(rows, 'amber-1-1-0-a')).toEqual(['amber-1-1-0-a'])
    expect(tabPeerNames(rows, 'amber-1-1-1-b')).toEqual(['amber-1-1-0-a'])
  })

  it('returns no peers for a grouped tab where every session has exited', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', alive: false, slot: 1 },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'pi', alive: false, slot: 2 },
      ],
      {},
      new Set(),
      {},
    )
    expect(tabPeerNames(rows, 'amber-1-1-0-a')).toEqual([])
  })

  it('indexes live-only peers and tab-frozen state for a mixed live, frozen and exited tab', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', alive: true, slot: 1 },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'pi', alive: false, slot: 2 },
        { name: 'amber-1-2-0-c', cwd: '/c', kind: 'pi', alive: true, slot: 3 },
        { name: 'amber-1-2-1-d', cwd: '/d', kind: 'shell', alive: false, slot: 4 },
      ],
      {},
      new Set(['amber-1-1-0-a', 'amber-1-2-1-d']),
      {},
    )
    const index = indexResourceRows(rows)
    // Tab 1: only a is live (and frozen); exited b is not a peer, so the
    // live tab counts as frozen.
    expect(index.peersByName.get('amber-1-1-0-a')).toEqual(['amber-1-1-0-a'])
    expect(index.peersByName.get('amber-1-1-1-b')).toEqual(['amber-1-1-0-a'])
    expect(index.tabFrozenByName.get('amber-1-1-0-a')).toBe(true)
    expect(index.tabFrozenByName.get('amber-1-1-1-b')).toBe(true)
    // Tab 2: only c is live and it is not frozen; exited frozen d does
    // not make the live tab frozen.
    expect(index.peersByName.get('amber-1-2-0-c')).toEqual(['amber-1-2-0-c'])
    expect(index.tabFrozenByName.get('amber-1-2-0-c')).toBe(false)
    expect(index.tabFrozenByName.get('amber-1-2-1-d')).toBe(false)
  })
})

describe('TaskManager with an older daemon', () => {
  it('offers freeze, unfreeze, kill, and tab freeze without inventing sessions', async () => {
    const onFreeze = vi.fn()
    const onUnfreeze = vi.fn()
    const onKill = vi.fn()
    const onFreezeTab = vi.fn()
    const onUnfreezeTab = vi.fn()
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/proj', kind: 'pi', alive: true, slot: 1, run_state: 'claude', title: 'Alpha' },
        { name: 'amber-1-1-1-b', cwd: '/other', kind: 'shell', alive: true, slot: 2, run_state: null },
      ],
      { 'amber-1-1-0-a': { rssKb: 256 * 1024 } },
      new Set(['amber-1-1-1-b']),
      {},
    )
    const props = {
      ...legacy,
      rows,
      onClose: () => {},
      onFreeze,
      onUnfreeze,
      onKill,
      onFreezeTab,
      onUnfreezeTab,
    }
    const html = renderToStaticMarkup(createElement(TaskManager, props))
    expect(html).toContain('Task manager')
    expect(html).toContain('Alpha')
    expect(html).toContain('256 MB')
    const alpha = await menuOf(props, '#1 Alpha')
    expect(alpha).toContain('Freeze')
    expect(await menuOf(props, '#2 /other')).toContain('Unfreeze')
    expect(alpha).toContain('Close')
    expect(html).toContain('Freeze tab')
    expect(html).toContain('aria-label="Task manager"')
  })

  it('labels protected sessions and offers protect/unprotect without changing their state', async () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/proj', kind: 'pi', alive: true, slot: 1, run_state: 'claude', protected: true },
        { name: 'amber-1-1-1-b', cwd: '/other', kind: 'pi', alive: true, slot: 2, run_state: 'claude' },
      ],
      {},
      new Set(),
      {},
    )
    expect(rows.find((row) => row.name === 'amber-1-1-0-a')?.protected).toBe(true)
    expect(rows.find((row) => row.name === 'amber-1-1-1-b')?.protected).toBe(false)
    // Protection is not a freeze: the state label still says the pane runs.
    expect(rows.find((row) => row.name === 'amber-1-1-0-a')?.stateLabel).toBe('Running')
    const props = {
      ...legacy,
      rows,
      onClose: () => {},
      onFreeze: () => {},
      onUnfreeze: () => {},
      onProtect: () => {},
      onUnprotect: () => {},
      onKill: () => {},
      onFreezeTab: () => {},
      onUnfreezeTab: () => {},
    }
    const html = renderToStaticMarkup(createElement(TaskManager, props))
    expect(await menuOf(props, '#2 /other')).toContain('Protect')
    expect(await menuOf(props, '#1 /proj')).toContain('Unprotect')
    expect(html).toContain('protected')
  })

  const propsOf = (rows: ReturnType<typeof resourceRows>): TaskManagerProps => ({
    ...legacy,
    rows,
    onClose: () => {},
    onFreeze: () => {},
    onUnfreeze: () => {},
    onKill: () => {},
    onFreezeTab: () => {},
    onUnfreezeTab: () => {},
  })
  const render = (rows: ReturnType<typeof resourceRows>): string => renderToStaticMarkup(createElement(TaskManager, propsOf(rows)))

  it('never calls a partial measured subtotal "resident"', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/proj', kind: 'pi', alive: true, slot: 1, run_state: 'claude' },
        { name: 'amber-1-1-1-b', cwd: '/other', kind: 'pi', alive: true, slot: 2, run_state: 'claude' },
      ],
      { 'amber-1-1-0-a': { rssKb: 100 * 1024 } },
      new Set(),
      {},
    )
    const html = render(rows).toLowerCase()
    expect(html).toContain('100 mb')
    expect(html).toContain('partial — 1 of 2 sessions')
    expect(html).not.toContain('resident')
  })

  it('labels a complete measured total without claiming its source', () => {
    const rows = resourceRows(
      [{ name: 'amber-1-1-0-a', cwd: '/proj', kind: 'pi', alive: true, slot: 1, run_state: 'claude' }],
      { 'amber-1-1-0-a': { rssKb: 100 * 1024 } },
      new Set(),
      {},
    )
    const html = render(rows).toLowerCase()
    expect(html).toContain('100 mb</strong> measured')
    expect(html).not.toContain('partial')
    expect(html).not.toContain('resident')
  })

  it('still says Unmeasured when no session has a reading', () => {
    const rows = resourceRows(
      [{ name: 'amber-1-1-0-a', cwd: '/proj', kind: 'pi', alive: true, slot: 1, run_state: 'claude' }],
      {},
      new Set(),
      {},
    )
    const html = render(rows).toLowerCase()
    expect(html).toContain('unmeasured</strong> memory')
    expect(html).not.toContain('resident')
  })

  it('summarizes a detailed-only pane from its report, singular and partial (Electron one-pane case)', () => {
    const rows = resourceRows(
      [{ name: 'amber-1-1-0-a', cwd: '/proj', kind: 'pi', alive: true, slot: 1, run_state: 'claude', title: 'Alpha' }],
      {},
      new Set(),
      {},
    )
    const onePaneReport: MemoryDetailsReport = {
      source: 'process-tree-rss',
      sampled_at_ms: 1_700_000_000_000,
      partial: true,
      sessions_total: 1,
      rss_kib: 2 * 1024,
      sessions: [{
        name: 'amber-1-1-0-a', slot: 1, incarnation: 'epoch-1', source: 'process-tree-rss', partial: true,
        rss_kib: 2 * 1024,
      }],
    }
    const html = renderToStaticMarkup(createElement(TaskManager, {
      ...legacy,
      rows,
      memoryDetails: onePaneReport,
      nowMs: 1_700_000_000_000,
      onClose: () => {},
      onFreeze: () => {},
      onUnfreeze: () => {},
      onKill: () => {},
      onFreezeTab: () => {},
      onUnfreezeTab: () => {},
    }))
    const lower = html.toLowerCase()
    // Summary matches the group and row: 2 MB process-tree RSS,
    // partial — never "1 sessions, Unmeasured memory".
    expect(html).toContain('1</strong> session')
    expect(html).not.toContain('1</strong> sessions')
    expect(html).not.toContain('of 1 sessions')
    expect(html).toContain('2 MB</strong> process-tree RSS')
    expect(html).toContain('(partial — 1 of 1 session)')
    expect(html).toContain('process-tree RSS 2 MB (1 of 1 session)')
    expect(lower).not.toContain('unmeasured')
    expect(lower).not.toContain('resident')
    expect(lower).not.toContain('idle')
    // No duplicate source line and no duplicate primary breakdown:
    // the cell carries "2 MB RSS"; the breakdown would repeat it.
    expect(html).not.toContain('detailed: process-tree RSS')
    expect(html).not.toContain('rss 2 MB')
    // Dropdown carries no redundant prose and inherits the dialog's
    // dark color scheme.
    expect(html).not.toContain('Groups stay in workspace/tab order')
    expect(html).not.toContain('Memory sorting compares figures')
    expect(html).toContain('color-scheme:dark')
    expect(html).toContain('color-scheme:inherit')
  })

  it('keeps the live individual Freeze button for an unbound (streamed-only) heavy row without offering multi-freeze', async () => {
    const rows = resourceRows(
      [{ name: 'amber-1-1-0-a', cwd: '/proj', kind: 'pi', alive: true, slot: 1, run_state: 'claude', title: 'Alpha' }],
      { 'amber-1-1-0-a': { rssKb: 512 * 1024 } },
      new Set(),
      {},
    )
    const html = render(rows)
    expect(await menuOf(propsOf(rows), '#1 Alpha')).toContain('Freeze')
    expect(html).not.toContain('Freeze reviewed selections')
    expect(html).not.toContain('Review memory-heavy sessions')
  })

  it('offers Unfreeze tab only when every peer in the tab is user-frozen', () => {
    const frozenRows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'pi', alive: true, slot: 1, run_state: 'claude' },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'shell', alive: true, slot: 2 },
      ],
      {},
      new Set(['amber-1-1-0-a', 'amber-1-1-1-b']),
      {},
    )
    const frozenHtml = render(frozenRows)
    expect(frozenHtml).toContain('>Unfreeze tab</button>')
    expect(frozenHtml).not.toContain('>Freeze tab</button>')

    const mixedRows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'pi', alive: true, slot: 1, run_state: 'claude' },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'shell', alive: true, slot: 2 },
      ],
      {},
      new Set(['amber-1-1-1-b']),
      {},
    )
    const mixedHtml = render(mixedRows)
    expect(mixedHtml).toContain('>Freeze tab</button>')
    expect(mixedHtml).not.toContain('>Unfreeze tab</button>')
  })
})

describe('memory details', () => {
  const report: MemoryDetailsReport = {
    source: 'cgroup2',
    sampled_at_ms: 5,
    partial: true,
    sessions_total: 3,
    charged_kib: 300 * 1024,
    sessions: [
      {
        name: 'amber-1-1-0-a', slot: 1, incarnation: 'secret-epoch-1', source: 'cgroup2', partial: false,
        charged_kib: 300 * 1024, anon_kib: 200 * 1024, swap_kib: 0,
      },
      // Same name, different known slot: a reused target from an older
      // incarnation. Must never land on the live session.
      {
        name: 'amber-1-1-1-b', slot: 99, incarnation: 'secret-epoch-2', source: 'cgroup2', partial: true,
        charged_kib: 900 * 1024,
      },
      {
        name: 'amber-1-9-9-ghost', slot: 7, incarnation: 'secret-epoch-3', source: 'cgroup2', partial: false,
        charged_kib: 700 * 1024,
      },
    ],
  }
  const sessions = [
    { name: 'amber-1-1-0-a', slot: 1 },
    { name: 'amber-1-1-1-b', slot: 2 },
  ]

  it('matches by name and slot, dropping reused slots and unknown sessions', () => {
    const matched = matchMemoryDetails(sessions, report)
    expect([...matched.keys()]).toEqual(['amber-1-1-0-a'])
    expect(matched.get('amber-1-1-0-a')?.charged_kib).toBe(300 * 1024)
    // An unavailable report matches nothing, whatever its rows claim.
    expect(matchMemoryDetails(sessions, { ...report, source: 'unavailable' }).size).toBe(0)
    expect(matchMemoryDetails(sessions, null).size).toBe(0)
    // A 0 (unknown) slot on either side does not veto a name match.
    const legacy = matchMemoryDetails(
      [{ name: 'amber-1-1-0-a', slot: 0 }],
      { ...report, sessions: [{ ...report.sessions[0]!, slot: 0 }] },
    )
    expect(legacy.has('amber-1-1-0-a')).toBe(true)
  })

  it('omits absent counters, keeps measured zeros, and falls back charged -> rss -> unknown', () => {
    const detail = report.sessions[0]!
    expect(memoryDetailBreakdown(detail)).toEqual([
      { key: 'charged', label: 'charged', kib: 300 * 1024 },
      { key: 'anon', label: 'anon', kib: 200 * 1024 },
      { key: 'swap', label: 'swap', kib: 0 },
    ])
    expect(memoryDetailPrimaryKb(detail)).toBe(300 * 1024)
    expect(memoryDetailPrimaryKb({ rss_kib: 42 * 1024 })).toBe(42 * 1024)
    expect(memoryDetailPrimaryKb({})).toBeNull()
    expect(memoryDetailPrimaryKb(undefined)).toBeNull()
    expect(memoryDetailBreakdown({})).toEqual([])
  })

  it('attaches only matched details and re-sorts by the detailed primary figure', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'pi', alive: true, slot: 1, run_state: 'claude' },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'shell', alive: true, slot: 2 },
      ],
      { 'amber-1-1-1-b': { rssKb: 500 * 1024 } },
      new Set(),
      {},
    )
    const detailed = applyMemoryDetails(rows, report)
    // No mixing: a's detailed charge and b's streamed reading are
    // different kinds from different samples, so the 500 MB streamed
    // figure is never compared against (or substituted for) the
    // 300 MB charge. Detailed kinds partition first, heaviest first
    // within a kind; the streamed partition follows.
    expect(detailed.map((row) => row.name)).toEqual(['amber-1-1-0-a', 'amber-1-1-1-b'])
    expect(memoryFigure(detailed[0]!)).toEqual({ kind: 'charge', label: 'charge', kib: 300 * 1024 })
    expect(memoryFigure(detailed[1]!)).toEqual({ kind: 'streamed', label: 'measured', kib: 500 * 1024 })
    expect(detailed.find((row) => row.name === 'amber-1-1-0-a')?.memoryDetail?.charged_kib).toBe(300 * 1024)
    expect(detailed.find((row) => row.name === 'amber-1-1-1-b')?.memoryDetail).toBeUndefined()
    // No match at all: the legacy rows pass through with no invented detail.
    expect(applyMemoryDetails(rows, null)).toBe(rows)
  })

  it('renders the breakdown without raw incarnation ids or dropped targets', () => {
    const rows = resourceRows(
      [
        { name: 'amber-1-1-0-a', cwd: '/a', kind: 'pi', alive: true, slot: 1, run_state: 'claude' },
        { name: 'amber-1-1-1-b', cwd: '/b', kind: 'shell', alive: true, slot: 2 },
      ],
      {},
      new Set(),
      {},
    )
    const html = renderToStaticMarkup(createElement(TaskManager, {
      ...legacy,
      rows,
      memoryDetails: report,
      onClose: () => {},
      onFreeze: () => {},
      onUnfreeze: () => {},
      onKill: () => {},
      onFreezeTab: () => {},
      onUnfreezeTab: () => {},
    }))
    // The summary leads with the detailed charge itself (partial
    // because the other row is unknown); the sample-age line no
    // longer repeats the source behind it.
    expect(html).toContain('300 MB</strong> charge')
    expect(html).toContain('anon 200 MB')
    expect(html).toContain('swap 0 MB')
    expect(html).toContain('partial')
    // The primary figure is not repeated in the row breakdown: the
    // memory cell shows "300 MB charge", the breakdown lists only
    // the secondary counters.
    expect(html).not.toContain('charged 300 MB')
    // Absent counters are omitted, never shown as a false zero.
    expect(html).not.toContain('kernel')
    expect(html).not.toContain('file ')
    // The reused-slot detail (900 MB) and every incarnation id stay out.
    expect(html).not.toContain('900 MB')
    expect(html).not.toContain('secret-epoch')
  })

  it('keeps the legacy display when no detailed snapshot arrived', () => {
    const rows = resourceRows(
      [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'pi', alive: true, slot: 1, run_state: 'claude' }],
      { 'amber-1-1-0-a': { rssKb: 256 * 1024 } },
      new Set(),
      {},
    )
    const html = renderToStaticMarkup(createElement(TaskManager, {
      ...legacy,
      rows,
      onClose: () => {},
      onFreeze: () => {},
      onUnfreeze: () => {},
      onKill: () => {},
      onFreezeTab: () => {},
      onUnfreezeTab: () => {},
    }))
    expect(html).toContain('256 MB')
    expect(html).not.toContain('detailed:')
    expect(html).not.toContain('detailed: cgroup charge')
  })

  it('drops a detail whose own source is unavailable, and shows unavailable + unknown age', () => {
    const sessions = [{ name: 'amber-1-1-0-a', slot: 1 }]
    const mixed: MemoryDetailsReport = {
      ...report,
      sessions: [{ ...report.sessions[0]!, source: 'unavailable' }],
    }
    expect(matchMemoryDetails(sessions, mixed).size).toBe(0)

    const rows = resourceRows(
      [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'pi', alive: true, slot: 1, run_state: 'claude' }],
      { 'amber-1-1-0-a': { rssKb: 256 * 1024 } },
      new Set(),
      {},
    )
    const unavailable: MemoryDetailsReport = {
      source: 'unavailable', sampled_at_ms: 0, partial: true, sessions_total: 1,
      sessions: [{
        name: 'amber-1-1-0-a', slot: 1, incarnation: 'x', source: 'unavailable', partial: false,
        charged_kib: 999 * 1024,
      }],
    }
    const html = renderToStaticMarkup(createElement(TaskManager, {
      ...legacy,
      rows,
      memoryDetails: unavailable,
      nowMs: 1_700_000_000_000,
      onClose: () => {},
      onFreeze: () => {},
      onUnfreeze: () => {},
      onKill: () => {},
      onFreezeTab: () => {},
      onUnfreezeTab: () => {},
    }))
    expect(html).toContain('detailed: unavailable')
    expect(html).toContain('sample age unknown')
    // The unavailable row's invented-looking 999 MB never reaches the view;
    // the streamed reading stands instead.
    expect(html).not.toContain('999 MB')
    expect(html).toContain('256 MB')
  })
})

const mkRow = (over: Partial<ResourceRow> & { name: string }): ResourceRow => ({
  slot: 1,
  title: over.name,
  kind: 'pi',
  cwd: '/w',
  alive: true,
  rssKb: null,
  runState: 'claude',
  frozen: false,
  protected: false,
  ws: 1,
  tab: 1,
  stateLabel: 'Running',
  ...over,
})

const detail = (over: Partial<ResourceRow['memoryDetail']> = {}): NonNullable<ResourceRow['memoryDetail']> => ({
  name: 'amber-1-1-0-a',
  slot: 1,
  incarnation: 'epoch',
  source: 'cgroup2',
  partial: false,
  ...over,
})

describe('memoryFigure', () => {
  it('keeps charge, RSS, streamed and unknown strictly apart', () => {
    expect(memoryFigure(mkRow({ name: 'a', memoryDetail: detail({ charged_kib: 100, rss_kib: 90 }) })))
      .toEqual({ kind: 'charge', label: 'charge', kib: 100 })
    expect(memoryFigure(mkRow({ name: 'a', memoryDetail: detail({ rss_kib: 90 }) })))
      .toEqual({ kind: 'rss', label: 'process-tree RSS', kib: 90 })
    // A detailed reading with no primary counter is unknown — the
    // streamed reading is a different sample and is NOT substituted.
    expect(memoryFigure(mkRow({ name: 'a', rssKb: 500, memoryDetail: detail({ anon_kib: 10 }) })))
      .toEqual({ kind: 'unknown', label: 'unavailable', kib: null })
    // No detailed reading at all: the streamed figure, honestly labelled.
    expect(memoryFigure(mkRow({ name: 'a', rssKb: 42 })))
      .toEqual({ kind: 'streamed', label: 'measured', kib: 42 })
    expect(memoryFigure(mkRow({ name: 'a' })))
      .toEqual({ kind: 'unknown', label: 'unavailable', kib: null })
  })
})

describe('sortResourceRows', () => {
  it('orders stably by workspace, tab, slot, then name regardless of titles', () => {
    const rows = [
      mkRow({ name: 'amber-2-1-0-z', ws: 2, tab: 1, slot: 1, title: 'Same' }),
      mkRow({ name: 'amber-1-2-0-b', ws: 1, tab: 2, slot: 2, title: 'Same' }),
      mkRow({ name: 'plain', ws: null, tab: null, slot: 1, title: 'Same' }),
      mkRow({ name: 'amber-1-1-1-d', ws: 1, tab: 1, slot: 0, title: 'Same' }),
      mkRow({ name: 'amber-1-1-0-a', ws: 1, tab: 1, slot: 3, title: 'Same' }),
      mkRow({ name: 'amber-1-1-2-c', ws: 1, tab: 1, slot: 3, title: 'Same' }),
    ]
    expect(sortResourceRows(rows, 'stable').map((row) => row.name)).toEqual([
      'amber-1-1-0-a',
      'amber-1-1-2-c',
      'amber-1-1-1-d',
      'amber-1-2-0-b',
      'amber-2-1-0-z',
      'plain',
    ])
    // Input untouched.
    expect(rows[0]?.name).toBe('amber-2-1-0-z')
  })

  it('orders memory heaviest-first only within one figure kind, unknowns last', () => {
    const rows = [
      mkRow({ name: 'streamed-big', rssKb: 999 * 1024 }),
      mkRow({ name: 'unknown' }),
      mkRow({ name: 'charge-small', memoryDetail: detail({ charged_kib: 100 * 1024 }) }),
      mkRow({ name: 'rss-mid', memoryDetail: detail({ rss_kib: 50 * 1024 }) }),
      mkRow({ name: 'charge-big', memoryDetail: detail({ charged_kib: 300 * 1024 }) }),
    ]
    expect(sortResourceRows(rows, 'memory').map((row) => row.name)).toEqual([
      'charge-big',
      'charge-small',
      'rss-mid',
      'streamed-big',
      'unknown',
    ])
  })
})

describe('memorySampleAgeLabel', () => {
  it('reports age plainly and refuses to invent one', () => {
    const sampled = 1_700_000_000_000
    expect(memorySampleAgeLabel(sampled, sampled + 1_000)).toBe('sampled just now')
    expect(memorySampleAgeLabel(sampled, sampled + 30_000)).toBe('sampled 30s ago')
    expect(memorySampleAgeLabel(sampled, sampled + 120_000)).toBe('sampled 2m ago')
    expect(memorySampleAgeLabel(sampled, sampled + 3 * 3_600_000)).toBe('sampled 3h ago')
    expect(memorySampleAgeLabel(sampled, sampled + 72 * 3_600_000)).toBe('sampled 3d ago')
    expect(memorySampleAgeLabel(0, sampled)).toBe('sample age unknown')
    expect(memorySampleAgeLabel(Number.NaN, sampled)).toBe('sample age unknown')
    expect(memorySampleAgeLabel(sampled, sampled - 1)).toContain('ahead of this clock')
  })
})

describe('indexResourceRows groups', () => {
  it('groups by workspace/tab in one index with per-kind subtotals, never summed across kinds', () => {
    const rows = [
      mkRow({ name: 'amber-1-1-0-a', memoryDetail: detail({ charged_kib: 100 * 1024 }) }),
      mkRow({ name: 'amber-1-1-1-b', rssKb: 70 * 1024 }),
      mkRow({ name: 'amber-1-1-2-c' }),
      mkRow({ name: 'amber-1-2-0-d', tab: 2, rssKb: 10 * 1024 }),
      mkRow({ name: 'plain', ws: null, tab: null }),
    ]
    const { groups } = indexResourceRows(rows)
    expect(groups.map((group) => resourceGroupLabel(group))).toEqual([
      'Workspace 1 · Tab 1',
      'Workspace 1 · Tab 2',
      'No workspace/tab in name',
    ])
    const first = groups[0]!
    expect(first.rows.map((row) => row.name)).toEqual(['amber-1-1-0-a', 'amber-1-1-1-b', 'amber-1-1-2-c'])
    // 100 charge and 70 streamed stay separate subtotals — no 170 total.
    expect(first.figures).toEqual([
      { kind: 'charge', label: 'charge', kib: 100 * 1024, count: 1 },
      { kind: 'streamed', label: 'measured', kib: 70 * 1024, count: 1 },
    ])
    expect(first.unknownCount).toBe(1)
    expect(first.partial).toBe(true)
    expect(groups[1]?.partial).toBe(false)
    expect(groups[2]?.figures).toEqual([])
    expect(groups[2]?.unknownCount).toBe(1)
  })

  it('summarizes per-kind figures for detailed-only rows and keeps unknown rows unknown', () => {
    const rows = [
      // Detailed-only: no streamed reading, still counts in the summary.
      mkRow({ name: 'detail-rss', memoryDetail: detail({ rss_kib: 2 * 1024 }) }),
      // Detailed with no primary counter: unknown — its streamed
      // reading is a different sample and is never substituted in.
      mkRow({ name: 'detail-unknown', rssKb: 500 * 1024, memoryDetail: detail({ anon_kib: 10 * 1024 }) }),
      mkRow({ name: 'streamed', rssKb: 100 * 1024 }),
      mkRow({ name: 'charge', memoryDetail: detail({ charged_kib: 300 * 1024 }) }),
    ]
    const { summary } = indexResourceRows(rows)
    // Charge, RSS and streamed stay separate subtotals — no 402/902 total.
    expect(summary.figures).toEqual([
      { kind: 'charge', label: 'charge', kib: 300 * 1024, count: 1 },
      { kind: 'rss', label: 'process-tree RSS', kib: 2 * 1024, count: 1 },
      { kind: 'streamed', label: 'measured', kib: 100 * 1024, count: 1 },
    ])
    expect(summary.unknownCount).toBe(1)
    expect(summary.partial).toBe(true)
  })

  it('marks a group partial for a partial detailed reading even when its figure is known', () => {
    const rows = [mkRow({ name: 'amber-1-1-0-a', memoryDetail: detail({ charged_kib: 5, partial: true }) })]
    const group = indexResourceRows(rows).groups[0]!
    expect(group.partial).toBe(true)
    expect(group.unknownCount).toBe(0)
  })
})

describe('reviewMemoryHeavy', () => {
  const heavy = MEMORY_HEAVY_THRESHOLD_KIB
  const rows: ResourceRow[] = [
    mkRow({ name: 'eligible-charge', memoryDetail: detail({ charged_kib: 300 * 1024 }) }),
    // Streamed-only: heavy and supervised, but no incarnation binds
    // the reading to this live session — unbound for multi-freeze.
    mkRow({ name: 'unbound-streamed', kind: 'codex', rssKb: 512 * 1024 }),
    // Duplicate name/slot key: considered once.
    mkRow({ name: 'eligible-charge', memoryDetail: detail({ charged_kib: 300 * 1024 }) }),
    mkRow({ name: 'protected', protected: true, rssKb: 900 * 1024 }),
    mkRow({ name: 'frozen-sidecar', frozen: true, rssKb: 900 * 1024 }),
    mkRow({ name: 'frozen-daemon', runState: 'suspended', rssKb: 900 * 1024 }),
    mkRow({ name: 'pressure-parked', runState: 'resource-suspended', rssKb: 900 * 1024 }),
    mkRow({ name: 'memory-parked', runState: 'memory-suspended', rssKb: 900 * 1024 }),
    mkRow({ name: 'exited', alive: false, rssKb: 900 * 1024 }),
    mkRow({ name: 'shell', kind: 'shell', runState: null, rssKb: 900 * 1024 }),
    mkRow({ name: 'fallback', runState: 'shell-fallback', rssKb: 900 * 1024 }),
    mkRow({ name: 'unsupervised-null', runState: null, rssKb: 900 * 1024 }),
    mkRow({ name: 'unsupervised-failed', runState: 'suspend-failed', rssKb: 900 * 1024 }),
    mkRow({ name: 'unknown-memory', rssKb: null }),
    mkRow({ name: 'incomplete', memoryDetail: detail({ charged_kib: 400 * 1024, partial: true }) }),
    mkRow({ name: 'below', rssKb: heavy - 1 }),
    mkRow({ name: 'at-threshold', kind: 'claude', runState: 'claude-retrying', memoryDetail: detail({ rss_kib: heavy }) }),
  ]

  it('admits only supervised running agents with a trustworthy heavy figure', () => {
    const review = reviewMemoryHeavy(rows)
    // Charge partition first, then RSS; the duplicate key appears
    // once. The streamed-only heavy row is unbound (below).
    expect(review.candidates.map((row) => row.name)).toEqual([
      'eligible-charge',
      'at-threshold',
    ])
    const reasons = new Map(review.excluded.map((entry) => [entry.name, entry.reason]))
    expect(reasons).toEqual(new Map([
      ['unbound-streamed', 'unbound'],
      ['protected', 'protected'],
      ['frozen-sidecar', 'frozen-by-you'],
      ['frozen-daemon', 'frozen-by-you'],
      ['pressure-parked', 'parked-for-pressure'],
      ['memory-parked', 'parked-for-pressure'],
      ['exited', 'exited'],
      ['shell', 'shell'],
      ['fallback', 'shell-fallback'],
      ['unsupervised-null', 'unsupervised'],
      ['unsupervised-failed', 'unsupervised'],
      ['unknown-memory', 'memory-unavailable'],
      ['incomplete', 'incomplete-reading'],
      ['below', 'below-threshold'],
    ]))
    expect(review.excluded).toHaveLength(14)
  })

  it('plans freezes only for currently eligible, explicitly selected, not-yet-fired keys', () => {
    const eligible = mkRow({
      name: 'amber-1-1-0-a', slot: 7,
      memoryDetail: detail({ name: 'amber-1-1-0-a', slot: 7, incarnation: 'epoch-7', charged_kib: 512 * 1024 }),
    })
    const key = reviewSelectionKey(eligible)
    expect(key).toBe('amber-1-1-0-a\0' + '7\0epoch-7')
    expect(planReviewFreeze([eligible], new Set([key]), new Set()))
      .toEqual([{ name: 'amber-1-1-0-a', slot: 7, key }])
    // Stale selection: same name reused under a new slot never fires.
    expect(planReviewFreeze([eligible], new Set(['amber-1-1-0-a\0' + '99\0epoch-7']), new Set())).toEqual([])
    // Repeat activation: an already-fired key never fires again.
    expect(planReviewFreeze([eligible], new Set([key]), new Set([key]))).toEqual([])
    // Became protected meanwhile: revalidated out.
    expect(planReviewFreeze([{ ...eligible, protected: true }], new Set([key]), new Set())).toEqual([])
    // Exited meanwhile: revalidated out.
    expect(planReviewFreeze([{ ...eligible, alive: false }], new Set([key]), new Set())).toEqual([])
    // Stale connection: read-only never fires, selection notwithstanding.
    expect(planReviewFreeze([eligible], new Set([key]), new Set(), MEMORY_HEAVY_THRESHOLD_KIB, { readOnly: true })).toEqual([])
    // Unbound multi-freeze: a streamed-only heavy row (no incarnation)
    // and a detail with the placeholder incarnation never plan one.
    const streamed = mkRow({ name: 'amber-1-1-0-a', slot: 7, rssKb: 512 * 1024 })
    expect(planReviewFreeze([streamed], new Set([reviewSelectionKey(streamed)]), new Set())).toEqual([])
    const placeholder = mkRow({
      name: 'amber-1-1-0-a', slot: 7,
      memoryDetail: detail({ name: 'amber-1-1-0-a', slot: 7, incarnation: '0', charged_kib: 512 * 1024 }),
    })
    expect(planReviewFreeze([placeholder], new Set([reviewSelectionKey(placeholder)]), new Set())).toEqual([])
  })

  it('never carries a selection across a different detail incarnation of the same name/slot', () => {
    const first = mkRow({
      name: 'amber-1-1-0-a', slot: 7,
      memoryDetail: detail({ name: 'amber-1-1-0-a', slot: 7, incarnation: 'epoch-7', charged_kib: 512 * 1024 }),
    })
    const replaced = mkRow({
      name: 'amber-1-1-0-a', slot: 7,
      memoryDetail: detail({ name: 'amber-1-1-0-a', slot: 7, incarnation: 'epoch-9', charged_kib: 512 * 1024 }),
    })
    expect(reviewSelectionKey(first)).not.toBe(reviewSelectionKey(replaced))
    expect(hasBoundIncarnation(first)).toBe(true)
    expect(hasBoundIncarnation(replaced)).toBe(true)
    // The selection was made against epoch-7; the live row is epoch-9.
    expect(planReviewFreeze([replaced], new Set([reviewSelectionKey(first)]), new Set())).toEqual([])
    expect(planReviewFreeze([replaced], new Set([reviewSelectionKey(replaced)]), new Set()))
      .toEqual([{ name: 'amber-1-1-0-a', slot: 7, key: reviewSelectionKey(replaced) }])
    // No detail at all (and slot 0) is unbound either way.
    expect(hasBoundIncarnation(mkRow({ name: 'x', slot: 0, memoryDetail: detail({ slot: 0 }) }))).toBe(false)
    expect(hasBoundIncarnation(mkRow({ name: 'x', slot: 3 }))).toBe(false)
  })

  it('flags held-key repeats of activation keys only', () => {
    expect(isRepeatActivationKey({ key: 'Enter', repeat: true })).toBe(true)
    expect(isRepeatActivationKey({ key: ' ', repeat: true })).toBe(true)
    expect(isRepeatActivationKey({ key: 'Spacebar', repeat: true })).toBe(true)
    expect(isRepeatActivationKey({ key: 'Enter', repeat: false })).toBe(false)
    expect(isRepeatActivationKey({ key: 'Enter' })).toBe(false)
    expect(isRepeatActivationKey({ key: 'a', repeat: true })).toBe(false)
    expect(isRepeatActivationKey({})).toBe(false)
  })
})

describe('TaskManager grouping, age and review with an older daemon', () => {
  const sampledAt = 1_700_000_000_000
  const makeRows = (): ResourceRow[] => resourceRows(
    [
      { name: 'amber-1-1-0-a', cwd: '/a', kind: 'pi', alive: true, slot: 1, run_state: 'claude', title: 'Alpha' },
      { name: 'amber-1-1-1-b', cwd: '/b', kind: 'shell', alive: true, slot: 2, run_state: null },
      { name: 'amber-1-1-2-c', cwd: '/c', kind: 'pi', alive: true, slot: 3, run_state: 'claude', title: 'Gamma' },
    ],
    { 'amber-1-1-1-b': { rssKb: 70 * 1024 } },
    new Set(),
    {},
  )
  const report: MemoryDetailsReport = {
    source: 'cgroup2',
    sampled_at_ms: sampledAt,
    partial: true,
    sessions_total: 3,
    sessions: [
      {
        name: 'amber-1-1-0-a', slot: 1, incarnation: 'epoch', source: 'cgroup2', partial: false,
        charged_kib: 300 * 1024, anon_kib: 70 * 1024,
      },
    ],
  }
  const renderManager = (readOnly?: boolean): string => renderToStaticMarkup(createElement(TaskManager, {
    ...legacy,
    rows: makeRows(),
    ...(readOnly === undefined ? {} : { readOnly }),
    memoryDetails: report,
    nowMs: sampledAt + 120_000,
    onClose: () => {},
    onFreeze: () => {},
    onUnfreeze: () => {},
    onKill: () => {},
    onFreezeTab: () => {},
    onUnfreezeTab: () => {},
  }))

  it('shows workspace/tab groups with per-kind subtotals, sample age, sort control and review', () => {
    const html = renderManager()
    const lower = html.toLowerCase()
    expect(html).toContain('Workspace 1')
    expect(html).toContain('Tab 1')
    // Charge subtotal counts only the charge row; the streamed row is
    // its own subtotal and the unread Gamma row is unavailable — the
    // three kinds are never added into one number.
    expect(html).toContain('charge 300 MB (1 of 3 sessions)')
    expect(html).toContain('measured 70 MB (1 of 3 sessions)')
    expect(html).toContain('1 unavailable')
    // Summary leads with the detailed charge; only the sample age
    // follows it (no second "detailed: cgroup charge" breakdown).
    expect(html).toContain('300 MB</strong> charge')
    expect(html).not.toContain('detailed: cgroup charge')
    expect(html).toContain('sampled 2m ago')
    // Keyboard-friendly native sort control with both modes.
    expect(html).toContain('aria-label="Sort sessions within workspace and tab"')
    expect(html).toContain('value="memory" selected="">Memory, heaviest first</option>')
    expect(html).toContain('value="stable">Workspace, tab, slot</option>')
    // Explicit review: Alpha (300 MB charge) is reviewable, nothing
    // pre-selected, exclusions disclosed, no savings/idleness claims.
    expect(html).toContain('Review memory-heavy sessions')
    expect(html).toContain('aria-label="Review Alpha for freezing"')
    expect(html).toContain('Freeze reviewed selections (0)')
    expect(html).toContain('Not in this review:')
    expect(html).toContain('1 shell')
    expect(html).toContain('1 memory unavailable')
    expect(lower).not.toContain('resident')
    expect(lower).not.toContain('saved')
    expect(lower).not.toContain('recovered')
    expect(lower).not.toContain('idle')
    // Writable: the review checkbox itself is enabled (the freeze
    // button is disabled only because nothing is selected yet).
    expect(html).toContain('<input type="checkbox" aria-label="Review Alpha for freezing"/>')
  })

  it('gates review selection and freeze on readOnly like every other control', () => {
    const html = renderManager(true)
    expect(html).toContain('Freeze reviewed selections (0)')
    expect((html.match(/disabled=""/g) ?? []).length).toBeGreaterThanOrEqual(3)
    expect(html).toContain('type="checkbox"')
  })
})
