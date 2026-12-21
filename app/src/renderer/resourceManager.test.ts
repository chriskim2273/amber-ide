import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ResourceManager } from './ResourceManager'
import { resourceRows, resourceStateLabel, tabPeerNames } from './resourceManager'

describe('resourceRows', () => {
  it('sorts by resident memory and labels user freezes apart from pressure parks', () => {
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
})

describe('ResourceManager', () => {
  it('offers freeze, unfreeze, kill, and tab freeze without inventing sessions', () => {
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
    const html = renderToStaticMarkup(createElement(ResourceManager, {
      rows,
      onClose: () => {},
      onFreeze,
      onUnfreeze,
      onKill,
      onFreezeTab,
      onUnfreezeTab,
    }))
    expect(html).toContain('Resource manager')
    expect(html).toContain('Alpha')
    expect(html).toContain('256 MB')
    expect(html).toContain('Freeze')
    expect(html).toContain('Unfreeze')
    expect(html).toContain('Kill')
    expect(html).toContain('Freeze tab')
    expect(html).toContain('aria-label="Resource manager"')
  })

  it('labels protected sessions and offers protect/unprotect without changing their state', () => {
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
    const html = renderToStaticMarkup(createElement(ResourceManager, {
      rows,
      onClose: () => {},
      onFreeze: () => {},
      onUnfreeze: () => {},
      onProtect: () => {},
      onUnprotect: () => {},
      onKill: () => {},
      onFreezeTab: () => {},
      onUnfreezeTab: () => {},
    }))
    expect(html).toContain('Protect')
    expect(html).toContain('Unprotect')
    expect(html).toContain('protected')
  })
})
