import { describe, it, expect } from 'vitest'
import type { Node } from '../renderer/layout'
import type { LayoutFile } from './layoutFile'
import type { DaemonSessionKind } from './proto'
import { mergeBrowserRailTabs } from '../renderer/store'

import { assembleSave as _asm, planLoad as _pl, parseWorkspaceFile as _parse, requireWorkspaceBrowserSnapshots, serializeWorkspaceFile as _ser } from './workspaceFile'

describe('workspace browser viewport mode', () => {
  it('defaults old browser entries to fit and round-trips fixed mode', () => {
    const old = _parse(JSON.stringify({ version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [], browser: { mode: 'browse', safeRestoreUrl: 'https://example.test/' } }] }] }))
    expect(old.workspaces[0]!.tabs[0]!.browser?.viewportMode).toBe('fit')
    const fixed = _parse(JSON.stringify({ version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [], browser: { mode: 'browse', safeRestoreUrl: 'https://example.test/', viewportMode: 'fixed' } }] }] }))
    expect(fixed.workspaces[0]!.tabs[0]!.browser?.viewportMode).toBe('fixed')
    expect(JSON.parse(_ser(fixed)).workspaces[0].tabs[0].browser.viewportMode).toBe('fixed')
  })
})

describe('workspace browser snapshot boundary', () => {
  it('aborts rather than writing a workspace with missing browser intent', () => {
    expect(() => requireWorkspaceBrowserSnapshots({ ok: false })).toThrow('browser snapshot unavailable')
    expect(() => requireWorkspaceBrowserSnapshots({ ok: true, result: {} }, ['browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'])).toThrow('browser snapshot incomplete')
    expect(requireWorkspaceBrowserSnapshots({ ok: true, result: {} })).toEqual({})
  })
})

describe('editor panes in .amberws', () => {
  it('save emits an editor pane with its path, no scrollback and no contents', () => {
    const doc = _asm('one',
      [{ ws: 1, tabs: [{ tab: 1, panes: [{ name: 'editor-1-1-0-a', cwd: '/w', kind: 'editor', ord: 0, path: '/tmp/a.md' }] }] }],
      { version: 1, activeWorkspace: 1, workspaces: { '1': { activeTab: 1, tabs: { '1': { tree: { kind: 'leaf', paneId: 'editor-1-1-0-a' } } } } } },
      { 'editor-1-1-0-a': new Uint8Array([1, 2, 3]) })
    const pane = doc.workspaces[0]!.tabs[0]!.panes[0]!
    expect(pane.kind).toBe('editor')
    expect(pane.path).toBe('/tmp/a.md')
    expect(pane.scrollback).toBe('')
    expect(_ser(doc)).not.toContain('scratch contents')
  })
  it('save keeps a null path for an unsaved scratch pane', () => {
    const doc = _asm('one',
      [{ ws: 1, tabs: [{ tab: 1, panes: [{ name: 'editor-1-1-0-a', cwd: '', kind: 'editor', ord: 0, path: null }] }] }],
      { version: 1, activeWorkspace: 1, workspaces: {} }, {})
    expect(doc.workspaces[0]!.tabs[0]!.panes[0]!.path).toBeNull()
    expect(_parse(_ser(doc)).workspaces[0]!.tabs[0]!.panes[0]!.path).toBeNull()
  })
  it('load routes an editor pane to editors, not creates', () => {
    const doc: WorkspaceDoc = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'leaf', paneId: 'p0' },
      panes: [{ id: 'p0', kind: 'editor', cwd: '', ord: 0, scrollback: '', path: '/tmp/z.json' }] }] }] }
    let n = 0
    const plan = _pl(doc, { mode: 'new', currentWs: 1, liveWs: [1], mintId: () => `m${n++}` })
    expect(plan.creates).toEqual([])
    const [name, entry] = Object.entries(plan.editors)[0]!
    expect(name.startsWith('editor-2-1-0-')).toBe(true)
    expect(entry).toEqual({ ws: 2, tab: 1, ord: 0, path: '/tmp/z.json' })
    // the tree leaf is rewritten to the minted editor id
    expect(plan.workspaces['2']!.tabs['1']!.tree).toEqual({ kind: 'leaf', paneId: name })
  })
  it('a missing/malformed path loads as a scratch buffer (null), never throws', () => {
    const doc = _parse(JSON.stringify({ version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null,
      panes: [{ id: 'p0', kind: 'editor', cwd: '', ord: 0, scrollback: '', path: 42 }] }] }] }))
    const plan = _pl(doc, { mode: 'new', currentWs: 1, liveWs: [1], mintId: () => 'm0' })
    expect(Object.values(plan.editors)[0]!.path).toBeNull()
  })
  it('planLoad merges editors across replace + new workspaces', () => {
    const wsWith = (path: string): WorkspaceDoc['workspaces'][number] => ({ tabs: [{ tab: 1, tree: null, panes: [{ id: 'p0', kind: 'editor', cwd: '', ord: 0, scrollback: '', path }] }] })
    const doc: WorkspaceDoc = { version: 1, scope: 'all', workspaces: [wsWith('/a'), wsWith('/b')] }
    let n = 0
    const plan = _pl(doc, { mode: 'replace', currentWs: 1, liveWs: [1], mintId: () => `m${n++}` })
    expect(Object.values(plan.editors).map((e) => e.path).sort()).toEqual(['/a', '/b'])
  })
})

describe('browser panes in .amberws', () => {
  it('round-trips a browser-only tab through renderer projection, save, parse, and load plan', () => {
    const id = 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
    const sidecar: LayoutFile = { version: 2, activeWorkspace: 3, workspaces: { '3': { activeTab: 7, tabs: { '7': { tree: null, browser: { id, width: 510, collapsed: true } } } } } }
    const projected = mergeBrowserRailTabs([], sidecar.workspaces)
    expect(projected).toEqual([{ ws: 3, tabs: [{ tab: 7, panes: [] }] }])
    const doc = _asm('one', [{ ws: 3, tabs: [{ tab: 7, panes: [], browser: { mode: 'preview', safeRestoreUrl: 'https://example.test/app?secret=x', width: 510, collapsed: true } }] }], sidecar, {})
    const parsed = _parse(_ser(doc))
    const plan = _pl(parsed, { mode: 'new', currentWs: 3, liveWs: [3], mintId: () => 'x', mintBrowserId: () => 'browser-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' })
    expect(plan.workspaces['4']!.tabs['7']!.browser).toEqual({ id: 'browser-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', width: 510, collapsed: true })
    expect(plan.browserRails[0]!.browser).toMatchObject({ mode: 'preview', safeRestoreUrl: 'https://example.test/app' })
  })
  it('rejects the removed live browser-pane save fallback', () => {
    expect(() => _asm('one',
      [{ ws: 1, tabs: [{ tab: 1, panes: [{ name: 'browser-1-1-0-a', cwd: '', kind: 'browser', ord: 0 }] }] }],
      { version: 1, activeWorkspace: 1, workspaces: { '1': { activeTab: 1, tabs: { '1': { tree: { kind: 'leaf', paneId: 'browser-1-1-0-a' } } } } } },
      {})).toThrow('unsupported live pane kind: browser')
  })
  it('rejects workspace browser URL scheme bypasses and strips persisted secrets', () => {
    const unsafe = JSON.stringify({ version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'leaf', paneId: 'p0' }, panes: [{ id: 'p0', kind: 'browser', cwd: '', ord: 0, scrollback: '', url: 'javascript:alert(1)' }] }] }] })
    expect(_parse(unsafe).workspaces[0]!.tabs[0]!.browser!.safeRestoreUrl).toBe('about:blank')
    const secret = JSON.stringify({ version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'leaf', paneId: 'p0' }, panes: [{ id: 'p0', kind: 'browser', cwd: '', ord: 0, scrollback: '', url: 'https://user:pass@example.test/a?q=secret#token' }] }] }] })
    expect(_parse(secret).workspaces[0]!.tabs[0]!.browser!.safeRestoreUrl).toBe('https://example.test/a')
  })

  it('migrates v1 browsers to a collision-safe rail and resets sharing/controller', () => {
    const doc = _parse(JSON.stringify({ version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'leaf', paneId: 'p0' },
      panes: [{ id: 'p0', kind: 'browser', cwd: '', ord: 0, scrollback: '', url: 'https://y.dev' }] }] }] }))
    const ids = ['browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'browser-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'] as const
    let n = 0
    const plan = _pl(doc, { mode: 'new', currentWs: 1, liveWs: [1], mintId: () => `m${n++}`, mintBrowserId: () => ids[n++ % 2]!, existingBrowserIds: new Set([ids[0]]) })
    expect(plan.creates).toEqual([])
    expect(plan.browserRails[0]).toMatchObject({ id: ids[1], ws: 2, tab: 1, rail: { id: ids[1], width: 420, collapsed: false } })
    expect(plan.workspaces['2']!.tabs['1']!.browser).not.toHaveProperty('sharedWithPi')
    expect(plan.workspaces['2']!.tabs['1']!.browser).not.toHaveProperty('designatedPi')
    expect(plan.workspaces['2']!.tabs['1']!.browser).not.toHaveProperty('fullAccess')
  })

  it('recovers extra v1 browsers and serializes neither recovery nor sharing secrets', () => {
    const doc = _parse(JSON.stringify({ version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p1' } }, panes: [
      { id: 'p0', kind: 'browser', cwd: '', ord: 0, scrollback: '', url: 'https://one.test/?secret=x' },
      { id: 'p1', kind: 'browser', cwd: '', ord: 1, scrollback: '', url: 'https://two.test/#token' },
    ] }] }] }))
    expect(doc.workspaces[0]!.tabs[0]!.browser!.safeRestoreUrl).toBe('https://one.test/')
    expect(doc.workspaces[0]!.tabs[0]!.browserRecovery).toEqual([{ mode: 'browse', viewportMode: 'fit', safeRestoreUrl: 'https://two.test/' }])
    const wire = _ser(doc)
    expect(wire).not.toContain('browserRecovery')
    expect(wire).not.toContain('sharedWithPi')
    expect(wire).not.toContain('designatedPi')
    expect(wire).not.toContain('fullAccess')
  })

  it('rejects v2 browser panes, duplicate placeholders, unknown tree leaves, and invalid browser geometry', () => {
    const base = { version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [] }] }] }
    expect(() => _parse(JSON.stringify({ ...base, workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [{ id: 'p0', kind: 'browser', cwd: '', ord: 0, scrollback: '' }] }] }] }))).toThrow(/tab-owned/)
    const pane = { id: 'p0', kind: 'shell', cwd: '', ord: 0, scrollback: '' }
    expect(() => _parse(JSON.stringify({ ...base, workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [pane, pane] }] }] }))).toThrow(/duplicate/)
    expect(() => _parse(JSON.stringify({ ...base, workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'leaf', paneId: 'gone' }, panes: [] }] }] }))).toThrow(/unknown placeholder/)
    expect(() => _parse(JSON.stringify({ ...base, workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [], browser: { mode: 'browse', safeRestoreUrl: 'https://x.test', viewport: { width: 1, height: 600 } } }] }] }))).toThrow(/viewport/)
  })
})

describe('Pi panes in .amberws', () => {
  it('loads Pi as a daemon create and never as an app-local pane', () => {
    const doc = _parse(JSON.stringify({ version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'leaf', paneId: 'p0' },
      panes: [{ id: 'p0', kind: 'pi', cwd: '/work', ord: 0, scrollback: '' }] }] }] }))
    const plan = _pl(doc, { mode: 'new', currentWs: 1, liveWs: [1], mintId: () => 'pi-id' })

    expect(plan.creates).toEqual([{ name: 'amber-2-1-0-pi-id', cwd: '/work', kind: 'pi' }])
    const kind: DaemonSessionKind = plan.creates[0]!.kind
    expect(kind).toBe('pi')
    expect(plan.browserRails).toEqual([])
    expect(plan.editors).toEqual({})
  })

  it('rejects an unknown pane kind instead of creating a daemon session it cannot run', () => {
    const doc = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null,
      panes: [{ id: 'p0', kind: 'unknown-agent', cwd: '/work', ord: 0, scrollback: '' }] }] }] }
    expect(() => _parse(JSON.stringify(doc))).toThrow(/pane\.kind/)
  })
})
import {
  WORKSPACE_FILE_MAX_BYTES,
  WORKSPACE_MAX_PANES_PER_TAB,
  WORKSPACE_MAX_TREE_DEPTH,
  WORKSPACE_SCROLLBACK_MAX_BYTES,
  WORKSPACE_SCROLLBACK_MAX_CHARS,
  WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES,
  WORKSPACE_TOTAL_SCROLLBACK_MAX_CHARS,
  WORKSPACE_VERSION,
  decodedHistoryBytes,
  validateWorkspaceDoc,
  parseWorkspaceFile,
  serializeWorkspaceFile,
  treeToPlaceholders,
  treeFromPlaceholders,
  assembleSave,
  buildLoadPlan,
  nextFreeWs,
  planLoad,
  type WorkspaceDoc,
  type SaveWorkspace,
} from './workspaceFile'

// A minimal valid doc for reuse.
function sampleDoc(): WorkspaceDoc {
  return {
    version: WORKSPACE_VERSION,
    scope: 'one',
    workspaces: [
      {
        label: 'backend',
        tabOrder: [2, 1],
        tabs: [
          {
            tab: 1,
            label: 'edit',
            tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p1' } },
            panes: [
              { id: 'p0', kind: 'shell', cwd: '/a', ord: 0, scrollback: '' },
              { id: 'p1', kind: 'claude', cwd: '/b', ord: 1, frozenNote: 'brb', scrollback: '' },
            ],
          },
          { tab: 2, tree: null, panes: [{ id: 'p0', kind: 'shell', cwd: '/c', ord: 0, scrollback: '' }] },
        ],
      },
    ],
  }
}

describe('parse/serialize round-trip', () => {
  it('round-trips a full doc', () => {
    const doc = sampleDoc()
    expect(parseWorkspaceFile(serializeWorkspaceFile(doc))).toEqual(doc)
  })
  it('round-trips base64 scrollback with arbitrary bytes', () => {
    const bytes = new Uint8Array([0, 1, 27, 91, 50, 74, 255, 254, 10, 13])
    const dumps = { 'amber-1-1-0-x': bytes }
    const live: SaveWorkspace[] = [
      { ws: 1, tabs: [{ tab: 1, panes: [{ name: 'amber-1-1-0-x', cwd: '/w', kind: 'shell', ord: 0 }] }] },
    ]
    const doc = assembleSave('one', live, { version: 1, activeWorkspace: 1, workspaces: {} }, dumps)
    const round = parseWorkspaceFile(serializeWorkspaceFile(doc))
    const plan = buildLoadPlan(round, { mode: 'new', nextWs: 5, mintId: mkMint() })
    const only = Object.values(plan.scrollback)[0]!
    expect(Array.from(only)).toEqual(Array.from(bytes))
  })
})

describe('parse validation', () => {
  it('throws on wrong version', () => {
    const bad = JSON.stringify({ ...sampleDoc(), version: 99 })
    expect(() => parseWorkspaceFile(bad)).toThrow(/unsupported version/)
  })
  it('throws on invalid json', () => {
    expect(() => parseWorkspaceFile('{not json')).toThrow()
  })
  it('throws on a non-array workspaces', () => {
    expect(() => parseWorkspaceFile(JSON.stringify({ version: 1, scope: 'one', workspaces: {} }))).toThrow()
  })
  it('throws on an invalid scope', () => {
    expect(() => parseWorkspaceFile(JSON.stringify({ version: 1, scope: 'nope', workspaces: [] }))).toThrow()
  })
  it('throws when a workspace has no tabs array', () => {
    expect(() => parseWorkspaceFile(JSON.stringify({ version: 1, scope: 'one', workspaces: [{ tabs: 5 }] }))).toThrow()
  })
  it('throws when a pane is structurally broken (missing cwd)', () => {
    const doc = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [{ id: 'p0', kind: 'shell', ord: 0, scrollback: '' }] }] }] }
    expect(() => parseWorkspaceFile(JSON.stringify(doc))).toThrow()
  })
  it('throws when a tree is a malformed Node', () => {
    const doc = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'bogus' }, panes: [] }] }] }
    expect(() => parseWorkspaceFile(JSON.stringify(doc))).toThrow()
  })
  it('rejects bounded hostile files before planning or base64 decode', () => {
    expect(() => parseWorkspaceFile('x'.repeat(WORKSPACE_FILE_MAX_BYTES + 1))).toThrow('WORKSPACE_FILE_LIMIT')
    const pane = { id: 'p', kind: 'shell', cwd: '', ord: 0, scrollback: '' }
    const tooWide = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: Array.from({ length: WORKSPACE_MAX_PANES_PER_TAB + 1 }, (_, i) => ({ ...pane, id: `p${i}` })) }] }] }
    expect(() => parseWorkspaceFile(JSON.stringify(tooWide))).toThrow('WORKSPACE_PANE_LIMIT')
    const tooDeep: Record<string, unknown> = { kind: 'leaf', paneId: 'p' }
    let node: Record<string, unknown> = tooDeep
    for (let i = 0; i < WORKSPACE_MAX_TREE_DEPTH + 1; i++) node = { kind: 'split', dir: 'h', ratio: 0.5, a: node, b: { kind: 'leaf', paneId: 'q' } }
    const deep = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: node, panes: [] }] }] }
    expect(() => parseWorkspaceFile(JSON.stringify(deep))).toThrow('WORKSPACE_TREE_LIMIT')
    const longDump = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [{ ...pane, scrollback: 'A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS + 4) }] }] }] }
    expect(() => parseWorkspaceFile(JSON.stringify(longDump))).toThrow('WORKSPACE_SCROLLBACK_LIMIT')
  })
})

describe('parse shape-guards (drop malformed optionals silently)', () => {
  it('drops a non-string ws label and non-array tabOrder', () => {
    const doc = { version: 1, scope: 'one', workspaces: [{ label: 42, tabOrder: 'x', tabs: [{ tab: 1, tree: null, panes: [] }] }] }
    const ws = parseWorkspaceFile(JSON.stringify(doc)).workspaces[0]!
    expect(ws.label).toBeUndefined()
    expect(ws.tabOrder).toBeUndefined()
  })
  it('filters non-number entries out of tabOrder', () => {
    const doc = { version: 1, scope: 'one', workspaces: [{ tabOrder: [2, 'x', 1, null], tabs: [{ tab: 1, tree: null, panes: [] }] }] }
    expect(parseWorkspaceFile(JSON.stringify(doc)).workspaces[0]!.tabOrder).toEqual([2, 1])
  })
  it('normalizes friendly titles and drops controls', () => {
    const doc = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [
      { id: 'p0', kind: 'shell', cwd: '/a', ord: 0, title: ' Build ', scrollback: '' },
      { id: 'p1', kind: 'shell', cwd: '/b', ord: 1, title: 'bad\nname', scrollback: '' },
      { id: 'p2', kind: 'shell', cwd: '/c', ord: 2, title: 'é'.repeat(61), scrollback: '' },
    ] }] }] }
    const panes = parseWorkspaceFile(JSON.stringify(doc)).workspaces[0]!.tabs[0]!.panes
    expect(panes[0]!.title).toBe('Build')
    expect(panes[1]!.title).toBeUndefined()
    expect(panes[2]!.title).toBeUndefined()
  })

  it('drops a non-string tab label and a non-string frozenNote', () => {
    const doc = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, label: 9, tree: null, panes: [{ id: 'p0', kind: 'shell', cwd: '/a', ord: 0, frozenNote: 5, scrollback: '' }] }] }] }
    const tab = parseWorkspaceFile(JSON.stringify(doc)).workspaces[0]!.tabs[0]!
    expect(tab.label).toBeUndefined()
    expect(tab.panes[0]!.frozenNote).toBeUndefined()
  })
  it('keeps an empty-string frozenNote (presence = frozen)', () => {
    const doc = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [{ id: 'p0', kind: 'shell', cwd: '/a', ord: 0, frozenNote: '', scrollback: '' }] }] }] }
    expect(parseWorkspaceFile(JSON.stringify(doc)).workspaces[0]!.tabs[0]!.panes[0]!.frozenNote).toBe('')
  })
})

describe('placeholder rewrites', () => {
  const tree: Node = { kind: 'split', dir: 'v', ratio: 0.5, a: { kind: 'leaf', paneId: 'amber-1-1-0-a' }, b: { kind: 'leaf', paneId: 'amber-1-1-1-b' } }
  it('rewrites live names → placeholders and back', () => {
    const nameToId = { 'amber-1-1-0-a': 'p0', 'amber-1-1-1-b': 'p1' }
    const placeholders = treeToPlaceholders(tree, nameToId)
    expect(placeholders).toEqual({ kind: 'split', dir: 'v', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p1' } })
    const idToName = { p0: 'amber-9-1-0-z', p1: 'amber-9-1-1-y' }
    const back = treeFromPlaceholders(placeholders, idToName)
    expect(back).toEqual({ kind: 'split', dir: 'v', ratio: 0.5, a: { kind: 'leaf', paneId: 'amber-9-1-0-z' }, b: { kind: 'leaf', paneId: 'amber-9-1-1-y' } })
  })
  it('handles a null tree in both directions', () => {
    expect(treeToPlaceholders(null, {})).toBeNull()
    expect(treeFromPlaceholders(null, {})).toBeNull()
  })
  it('drops an unmapped leaf and collapses the split (write-clean)', () => {
    const t: Node = { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p5' } }
    // Only p0 maps → sibling p5 dropped, split collapses to the surviving leaf.
    expect(treeFromPlaceholders(t, { p0: 'amber-1-1-0-a' })).toEqual({ kind: 'leaf', paneId: 'amber-1-1-0-a' })
  })
  it('reduces a tree with no mapped leaves to null', () => {
    const t: Node = { kind: 'split', dir: 'v', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p1' } }
    expect(treeFromPlaceholders(t, {})).toBeNull()
  })
})

// Deterministic id minter for load-plan tests.
function mkMint(): () => string {
  let n = 0
  return () => `id${n++}`
}

describe('assembleSave', () => {
  const sidecar: LayoutFile = {
    version: 1,
    activeWorkspace: 1,
    workspaces: {
      '1': {
        activeTab: 1,
        label: 'backend',
        tabOrder: [2, 1],
        tabs: {
          '1': { tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'amber-1-1-0-a' }, b: { kind: 'leaf', paneId: 'amber-1-1-1-b' } }, label: 'edit' },
          '2': { tree: null },
        },
      },
    },
    frozen: { 'amber-1-1-1-b': { note: 'brb' } },
  }
  const live: SaveWorkspace[] = [
    {
      ws: 1,
      tabs: [
        { tab: 1, panes: [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', ord: 0 }, { name: 'amber-1-1-1-b', cwd: '/b', kind: 'claude', ord: 1 }] },
        { tab: 2, panes: [{ name: 'amber-1-2-0-c', cwd: '/c', kind: 'shell', ord: 0 }] },
      ],
    },
  ]

  it('builds a doc from live groupings + sidecar + dumps', () => {
    const dumps = { 'amber-1-1-0-a': new Uint8Array([65, 66]) }
    const doc = assembleSave('one', live, sidecar, dumps)
    expect(doc.version).toBe(WORKSPACE_VERSION)
    expect(doc.scope).toBe('one')
    expect(doc.workspaces).toHaveLength(1)
    const ws = doc.workspaces[0]!
    expect(ws.label).toBe('backend')
    expect(ws.tabOrder).toEqual([2, 1])
    const t1 = ws.tabs[0]!
    expect(t1.label).toBe('edit')
    // Tree leaves rewritten to placeholders p0/p1 in pane order.
    expect(t1.tree).toEqual({ kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p1' } })
    expect(t1.panes.map((p) => p.id)).toEqual(['p0', 'p1'])
    expect(t1.panes[0]!.scrollback).not.toBe('') // has a dump
    expect(t1.panes[1]!.scrollback).toBe('')     // no dump → empty
    // Frozen pane carries frozenNote.
    expect(t1.panes[1]!.frozenNote).toBe('brb')
    expect(t1.panes[0]!.frozenNote).toBeUndefined()
  })

  it('includes pane titles in the portable document', () => {
    const doc = assembleSave('one', [{ ws: 1, tabs: [{ tab: 1, panes: [
      { name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', ord: 0, title: 'Build monitor' },
    ] }] }], { version: 1, activeWorkspace: 1, workspaces: {} }, {})
    expect(doc.workspaces[0]!.tabs[0]!.panes[0]!.title).toBe('Build monitor')
  })

  it('drops a sidecar tree leaf naming a session absent from live panes (no raw-name leak)', () => {
    const sc: LayoutFile = {
      version: 1, activeWorkspace: 1,
      workspaces: { '1': { activeTab: 1, tabs: { '1': { tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'amber-1-1-0-a' }, b: { kind: 'leaf', paneId: 'amber-1-1-9-gone' } } } } } },
    }
    // Only pane -a is live; the stale -gone leaf must not leak into the file.
    const doc = assembleSave('one', [{ ws: 1, tabs: [{ tab: 1, panes: [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', ord: 0 }] }] }], sc, {})
    expect(doc.workspaces[0]!.tabs[0]!.tree).toEqual({ kind: 'leaf', paneId: 'p0' })
  })

  it('encodes a noteless-frozen pane as an empty-string frozenNote', () => {
    const sc: LayoutFile = { version: 1, activeWorkspace: 1, workspaces: {}, frozen: { 'amber-1-1-0-a': {} } }
    const doc = assembleSave('one', [{ ws: 1, tabs: [{ tab: 1, panes: [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', ord: 0 }] }] }], sc, {})
    expect(doc.workspaces[0]!.tabs[0]!.panes[0]!.frozenNote).toBe('')
  })

  it('serializes multiple workspaces for scope all', () => {
    const multi: SaveWorkspace[] = [
      { ws: 1, tabs: [{ tab: 1, panes: [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', ord: 0 }] }] },
      { ws: 2, tabs: [{ tab: 1, panes: [{ name: 'amber-2-1-0-b', cwd: '/b', kind: 'shell', ord: 0 }] }] },
    ]
    const doc = assembleSave('all', multi, { version: 1, activeWorkspace: 1, workspaces: {} }, {})
    expect(doc.scope).toBe('all')
    expect(doc.workspaces).toHaveLength(2)
  })
})

describe('buildLoadPlan', () => {
  it('mints names, rewrites trees, and emits sidecar + scrollback for mode new', () => {
    const doc = assembleSave(
      'one',
      [{ ws: 1, tabs: [{ tab: 1, panes: [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', ord: 0 }, { name: 'amber-1-1-1-b', cwd: '/b', kind: 'claude', ord: 1 }] }] }],
      {
        version: 1, activeWorkspace: 1,
        workspaces: { '1': { activeTab: 1, label: 'be', tabs: { '1': { tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'amber-1-1-0-a' }, b: { kind: 'leaf', paneId: 'amber-1-1-1-b' } } } } } },
        frozen: { 'amber-1-1-1-b': { note: 'brb' } },
      },
      { 'amber-1-1-0-a': new Uint8Array([1, 2, 3]) },
    )
    const plan = buildLoadPlan(doc, { mode: 'new', nextWs: 7, mintId: mkMint() })
    expect(plan.targetWorkspaces).toEqual([7])
    // Two creates with minted names in ws 7.
    expect(plan.creates.map((c) => c.name)).toEqual(['amber-7-1-0-id0', 'amber-7-1-1-id1'])
    expect(plan.creates.map((c) => c.kind)).toEqual(['shell', 'claude'])
    expect(plan.creates.map((c) => c.cwd)).toEqual(['/a', '/b'])
    // Sidecar tree rewritten to real minted names.
    const ws = plan.workspaces['7']!
    expect(ws.label).toBe('be')
    expect(ws.activeTab).toBe(1)
    expect(ws.tabs['1']!.tree).toEqual({ kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'amber-7-1-0-id0' }, b: { kind: 'leaf', paneId: 'amber-7-1-1-id1' } })
    // Frozen entry keyed by the minted name.
    expect(plan.frozen).toEqual({ 'amber-7-1-1-id1': { note: 'brb' } })
    // Scrollback keyed by minted name; missing dump omitted.
    expect(Object.keys(plan.scrollback)).toEqual(['amber-7-1-0-id0'])
    expect(Array.from(plan.scrollback['amber-7-1-0-id0']!)).toEqual([1, 2, 3])
  })

  it('carries daemon/editor titles alongside an independent tab browser rail', () => {
    const doc: WorkspaceDoc = {
      version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null,
        browser: { mode: 'browse', safeRestoreUrl: 'https://example.com/' }, panes: [
        { id: 'p0', kind: 'shell', cwd: '/a', ord: 0, title: 'Build', scrollback: '' },
        { id: 'p1', kind: 'editor', cwd: '', ord: 1, title: 'Docs', path: '/docs.md', scrollback: '' },
      ] }] }],
    }
    const plan = buildLoadPlan(doc, { mode: 'new', nextWs: 4, mintId: mkMint() })
    expect(plan.creates[0]!.title).toBe('Build')
    expect(Object.values(plan.titles)).toEqual(['Docs'])
    expect(Object.keys(plan.editors)).toEqual(Object.keys(plan.titles))
    expect(plan.browserRails).toHaveLength(1)
    expect(plan.browserRails[0]!.browser.safeRestoreUrl).toBe('https://example.com/')
  })

  it('reuses the target ws for mode replace', () => {
    const doc = assembleSave('one', [{ ws: 1, tabs: [{ tab: 1, panes: [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', ord: 0 }] }] }], { version: 1, activeWorkspace: 1, workspaces: {} }, {})
    const plan = buildLoadPlan(doc, { mode: 'replace', ws: 3, mintId: mkMint() })
    expect(plan.targetWorkspaces).toEqual([3])
    expect(plan.creates[0]!.name).toBe('amber-3-1-0-id0')
  })

  it('assigns consecutive ws numbers for a multi-workspace all-scope load', () => {
    const doc = assembleSave(
      'all',
      [
        { ws: 1, tabs: [{ tab: 1, panes: [{ name: 'amber-1-1-0-a', cwd: '/a', kind: 'shell', ord: 0 }] }] },
        { ws: 5, tabs: [{ tab: 1, panes: [{ name: 'amber-5-1-0-b', cwd: '/b', kind: 'shell', ord: 0 }] }] },
      ],
      { version: 1, activeWorkspace: 1, workspaces: {} },
      {},
    )
    const plan = buildLoadPlan(doc, { mode: 'new', nextWs: 10, mintId: mkMint() })
    expect(plan.targetWorkspaces).toEqual([10, 11])
    expect(plan.creates.map((c) => c.name)).toEqual(['amber-10-1-0-id0', 'amber-11-1-0-id1'])
    expect(Object.keys(plan.workspaces).sort()).toEqual(['10', '11'])
  })

  it('encodes an empty-string frozenNote back to a noteless frozen entry', () => {
    const doc: WorkspaceDoc = {
      version: 1, scope: 'one',
      workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [{ id: 'p0', kind: 'shell', cwd: '/a', ord: 0, frozenNote: '', scrollback: '' }] }] }],
    }
    const plan = buildLoadPlan(doc, { mode: 'new', nextWs: 1, mintId: mkMint() })
    expect(plan.frozen).toEqual({ 'amber-1-1-0-id0': {} })
  })

  it('drops a dangling tree leaf on load (placeholder with no pane)', () => {
    const doc: WorkspaceDoc = {
      version: 1, scope: 'one',
      workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p5' } }, panes: [{ id: 'p0', kind: 'shell', cwd: '/a', ord: 0, scrollback: '' }] }] }],
    }
    const plan = buildLoadPlan(doc, { mode: 'new', nextWs: 1, mintId: mkMint() })
    // p5 has no pane → dropped; tree collapses to the one real leaf, no 'p5' leak.
    expect(plan.workspaces['1']!.tabs['1']!.tree).toEqual({ kind: 'leaf', paneId: 'amber-1-1-0-id0' })
  })

  it('keeps a null tab tree null (renderer reconciles it to equal splits)', () => {
    const doc: WorkspaceDoc = {
      version: 1, scope: 'one',
      workspaces: [{ tabs: [{ tab: 1, tree: null, panes: [{ id: 'p0', kind: 'shell', cwd: '/a', ord: 0, scrollback: '' }, { id: 'p1', kind: 'shell', cwd: '/b', ord: 1, scrollback: '' }] }] }],
    }
    const plan = buildLoadPlan(doc, { mode: 'new', nextWs: 1, mintId: mkMint() })
    expect(plan.workspaces['1']!.tabs['1']!.tree).toBeNull()
    // Panes still created so the renderer can reconstruct the grouping.
    expect(plan.creates.map((c) => c.name)).toEqual(['amber-1-1-0-id0', 'amber-1-1-1-id1'])
  })
})

describe('nextFreeWs', () => {
  it('is max+1, never reuses gaps', () => {
    expect(nextFreeWs([1, 3, 4])).toBe(5) // gap at 2 not reused
    expect(nextFreeWs([2])).toBe(3)
    expect(nextFreeWs([])).toBe(1)
  })
})

// One-pane-per-workspace doc, N workspaces, for targeting assertions.
function multiWsDoc(n: number): WorkspaceDoc {
  return {
    version: 1, scope: 'all',
    workspaces: Array.from({ length: n }, (_, i) => ({
      tabs: [{ tab: 1, tree: null, panes: [{ id: 'p0', kind: 'shell', cwd: `/w${i}`, ord: 0, scrollback: '' }] }],
    })),
  }
}

describe('planLoad', () => {
  it('new mode: every file workspace lands above max live ws, in doc order', () => {
    const plan = planLoad(multiWsDoc(2), { mode: 'new', currentWs: 1, liveWs: [1, 3, 4], mintId: mkMint() })
    expect(plan.targetWorkspaces).toEqual([5, 6]) // max(4)+1, +2
  })

  it('replace mode single-ws file: reuses the current workspace number', () => {
    const plan = planLoad(multiWsDoc(1), { mode: 'replace', currentWs: 3, liveWs: [1, 3, 4], mintId: mkMint() })
    expect(plan.targetWorkspaces).toEqual([3])
  })

  it('replace mode multi-ws file: first replaces current, rest are new above max', () => {
    // DECIDED policy: first→currentWs, remaining→genuinely free numbers (max+1…).
    const plan = planLoad(multiWsDoc(3), { mode: 'replace', currentWs: 3, liveWs: [1, 3, 4], mintId: mkMint() })
    expect(plan.targetWorkspaces).toEqual([3, 5, 6])
    // Every created pane's name encodes its target ws — no collision with live.
    const wsOf = (name: string): number => Number(name.split('-')[1])
    expect(plan.creates.map((c) => wsOf(c.name))).toEqual([3, 5, 6])
  })

  it('empty file → empty plan (no creates)', () => {
    const plan = planLoad(multiWsDoc(0), { mode: 'replace', currentWs: 2, liveWs: [1, 2], mintId: mkMint() })
    expect(plan.creates).toEqual([])
    expect(plan.targetWorkspaces).toEqual([])
  })
})

describe('R1 read/write symmetry', () => {
  const FULL = WORKSPACE_SCROLLBACK_MAX_BYTES
  // Valid encoding of FULL zero-ish bytes: max chars, one padding char.
  const FULL_B64 = 'A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS - 1) + '='
  const ringLive = (count: number): SaveWorkspace[] => [{
    ws: 1,
    tabs: [{ tab: 1, panes: Array.from({ length: count }, (_, i) => ({
      name: `amber-1-1-${i}-r${i}`, cwd: '/w', kind: 'shell', ord: i,
      ...(i === 0 ? { title: 'é'.repeat(60) } : {}),
    })) }],
  }]
  const ringDumps = (count: number): Record<string, Uint8Array> => Object.fromEntries(
    Array.from({ length: count }, (_, i) => [`amber-1-1-${i}-r${i}`, new Uint8Array(FULL).fill(65 + i)]),
  )
  const patternPanes = (scrollbacks: string[]) => scrollbacks.map((scrollback, i) => ({
    id: `p${i}`, kind: 'shell' as const, cwd: '/w', ord: i, scrollback,
  }))
  const patternDoc = (scrollbacks: string[]): WorkspaceDoc => ({
    version: WORKSPACE_VERSION, scope: 'one',
    workspaces: [{ tabs: [{ tab: 1, tree: null, panes: patternPanes(scrollbacks) }] }],
  })

  it('decodedHistoryBytes counts decoded bytes and rejects malformed padding', () => {
    expect(decodedHistoryBytes('')).toBe(0)
    expect(decodedHistoryBytes('AAAA')).toBe(3)
    expect(decodedHistoryBytes('AQI=')).toBe(2)
    expect(decodedHistoryBytes('AQ==')).toBe(1)
    expect(decodedHistoryBytes(FULL_B64)).toBe(FULL)
    for (const bad of ['A', 'AB', 'ABC', 'A===', 'AB=C', '====', 'AQ==AQ==', 'AQ== ', ' AQ==', 'AQ==\n', 'AQ!=', 'A===AAAA']) {
      expect(() => decodedHistoryBytes(bad), bad).toThrow('WORKSPACE_SCROLLBACK_INVALID')
    }
    expect(() => decodedHistoryBytes('A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS + 4))).toThrow('WORKSPACE_SCROLLBACK_LIMIT')
  })

  it('roundTripsEightIndependentlyPaddedRings', () => {
    const dumps = ringDumps(8)
    const doc = assembleSave('one', ringLive(8), { version: 1, activeWorkspace: 1, workspaces: {} }, dumps)
    const panes = doc.workspaces[0]!.tabs[0]!.panes
    // The regression: eight individually padded encodings exceed the old
    // aggregate character budget while decoding to exactly the 16 MiB total.
    const encoded = panes.reduce((sum, pane) => sum + pane.scrollback.length, 0)
    expect(encoded).toBeGreaterThan(WORKSPACE_TOTAL_SCROLLBACK_MAX_CHARS)
    expect(panes.reduce((sum, pane) => sum + decodedHistoryBytes(pane.scrollback), 0)).toBe(WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES)
    const parsed = parseWorkspaceFile(serializeWorkspaceFile(doc))
    expect(parsed).toEqual(doc)
    expect(parsed.workspaces[0]!.tabs[0]!.panes[0]!.title).toBe('é'.repeat(60))
    const plan = buildLoadPlan(parsed, { mode: 'new', nextWs: 9, mintId: mkMint() })
    expect(plan.creates).toHaveLength(8)
    for (const [index, create] of plan.creates.entries()) {
      const bytes = plan.scrollback[create.name]!
      expect(Buffer.from(bytes).equals(Buffer.from(dumps[`amber-1-1-${index}-r${index}`]!))).toBe(true)
    }
  })

  it('round-trips 0, 1 and 7 full rings byte-for-byte', () => {
    for (const count of [0, 1, 7]) {
      const dumps = ringDumps(count)
      const doc = assembleSave('one', ringLive(count), { version: 1, activeWorkspace: 1, workspaces: {} }, dumps)
      const parsed = parseWorkspaceFile(serializeWorkspaceFile(doc))
      expect(parsed).toEqual(doc)
    }
  })

  it('rejectsOneDecodedByteOver', () => {
    // Per-pane: one byte over the 2 MiB decoded cap fails in assembleSave,
    // before any encoding or disk I/O.
    const live1 = ringLive(1)
    expect(() => assembleSave('one', live1, { version: 1, activeWorkspace: 1, workspaces: {} },
      { 'amber-1-1-0-r0': new Uint8Array(FULL + 1) })).toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    // Total: eight full rings plus a single decoded byte.
    const live9 = ringLive(9)
    const dumps9 = { ...ringDumps(8), 'amber-1-1-8-r8': new Uint8Array([1]) }
    expect(() => assembleSave('one', live9, { version: 1, activeWorkspace: 1, workspaces: {} }, dumps9))
      .toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    // Reader: 16 MiB + 1 decoded byte in crafted text.
    const overTotal = patternDoc([...Array.from({ length: 8 }, () => FULL_B64), 'AQ=='])
    expect(() => parseWorkspaceFile(JSON.stringify(overTotal))).toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    expect(() => validateWorkspaceDoc(overTotal)).toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    // Reader: one pane whose padded encoding decodes to FULL + 1.
    const overPane = patternDoc(['A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS)])
    expect(() => parseWorkspaceFile(JSON.stringify(overPane))).toThrow('WORKSPACE_SCROLLBACK_LIMIT')
  })

  it('writer rejects nine full panes the reader would reject', () => {
    const doc9 = patternDoc(Array.from({ length: 9 }, () => FULL_B64))
    expect(() => serializeWorkspaceFile(doc9)).toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    expect(() => parseWorkspaceFile(JSON.stringify(doc9))).toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    // Nine tiny histories are within budget: the cap is decoded bytes, not panes.
    const tiny = patternDoc(Array.from({ length: 9 }, () => 'AAAA'))
    expect(parseWorkspaceFile(serializeWorkspaceFile(tiny))).toEqual(tiny)
  })

  it('rejects malformed padding, dangerous keys and invalid trees on read and write', () => {
    for (const scrollback of ['AB', 'A===', 'AB=C', '====', 'AQ==AQ==']) {
      const doc = patternDoc([scrollback])
      expect(() => parseWorkspaceFile(JSON.stringify(doc)), scrollback).toThrow('WORKSPACE_SCROLLBACK_INVALID')
      expect(() => serializeWorkspaceFile(doc), scrollback).toThrow('WORKSPACE_SCROLLBACK_INVALID')
    }
    // One- and two-byte tails round-trip to exact bytes.
    for (const [scrollback, bytes] of [['AQ==', [1]], ['AQI=', [1, 2]], ['AAAA', [0, 0, 0]]] as const) {
      const parsed = parseWorkspaceFile(serializeWorkspaceFile(patternDoc([scrollback])))
      const plan = buildLoadPlan(parsed, { mode: 'new', nextWs: 2, mintId: mkMint() })
      expect(Array.from(Object.values(plan.scrollback)[0]!)).toEqual([...bytes])
    }
    const dangerous = patternDoc([''])
    dangerous.workspaces[0]!.tabs[0]!.panes[0]!.id = '__proto__'
    expect(() => parseWorkspaceFile(JSON.stringify(dangerous))).toThrow(/WORKSPACE_PANE_KEY/)
    expect(() => serializeWorkspaceFile(dangerous)).toThrow(/WORKSPACE_PANE_KEY/)
    const badTree = patternDoc([''])
    badTree.workspaces[0]!.tabs[0]!.tree = { kind: 'leaf', paneId: 'constructor' }
    expect(() => parseWorkspaceFile(JSON.stringify(badTree))).toThrow(/WORKSPACE_TREE_LIMIT/)
    expect(() => serializeWorkspaceFile(badTree)).toThrow(/WORKSPACE_TREE_LIMIT/)
    const bogusTree = { ...patternDoc(['']), workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'bogus' }, panes: patternPanes(['']) }] }] } as unknown as WorkspaceDoc
    expect(() => serializeWorkspaceFile(bogusTree)).toThrow(/WORKSPACE_TREE_LIMIT/)
    const duplicate = patternDoc(['', ''])
    duplicate.workspaces[0]!.tabs[0]!.panes[1]!.id = 'p0'
    expect(() => parseWorkspaceFile(JSON.stringify(duplicate))).toThrow(/duplicate/)
    expect(() => serializeWorkspaceFile(duplicate)).toThrow(/duplicate/)
    // Multibyte titles are bounded in bytes: 60 × 'é' (120 bytes) survives,
    // 61 × 'é' is dropped by the reader exactly as before.
    const longTitle = patternDoc([''])
    longTitle.workspaces[0]!.tabs[0]!.panes[0]!.title = 'é'.repeat(61)
    expect(parseWorkspaceFile(serializeWorkspaceFile(longTitle)).workspaces[0]!.tabs[0]!.panes[0]!.title).toBeUndefined()
  })

  it('keeps v1 editor/browser data readable through the symmetric writer', () => {
    const legacy = { version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p1' } }, panes: [
      { id: 'p0', kind: 'editor', cwd: '', ord: 0, scrollback: '', path: '/tmp/a.md' },
      { id: 'p1', kind: 'browser', cwd: '', ord: 1, scrollback: '', url: 'https://example.test/' },
    ] }] }] }
    const parsed = parseWorkspaceFile(JSON.stringify(legacy))
    const reparsed = parseWorkspaceFile(serializeWorkspaceFile(parsed))
    expect(reparsed.workspaces[0]!.tabs[0]!.panes.map((pane) => pane.kind)).toEqual(['editor'])
    expect(reparsed.workspaces[0]!.tabs[0]!.panes[0]!.path).toBe('/tmp/a.md')
    expect(reparsed.workspaces[0]!.tabs[0]!.browser?.safeRestoreUrl).toBe('https://example.test/')
  })
})
