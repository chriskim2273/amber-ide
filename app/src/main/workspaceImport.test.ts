import { afterEach, describe, expect, it } from 'vitest'
import { mkdtemp, readFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { emptyBrowserState } from '../shared/tabBrowserState'
import { parseWorkspaceFile, WORKSPACE_SCROLLBACK_MAX_BYTES, WORKSPACE_SCROLLBACK_MAX_CHARS, WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES, type WorkspaceDoc } from '../shared/workspaceFile'
import { commitPreparedWorkspaceImport, prepareWorkspaceImport } from './workspaceImport'
import { TabBrowserStateStore } from './tabBrowserStateStore'
import { stageWorkspaceBrowserState } from './tabBrowserService'
import { saveLayoutFile } from './layoutIO'
import { parseLayout, serializeLayout } from '../shared/layoutFile'

const dirs: string[] = []
afterEach(async () => { await Promise.all(dirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true }))) })

const current = {
  version: 2,
  activeWorkspace: 1,
  workspaces: {
    '1': { activeTab: 1, tabs: { '1': { tree: { kind: 'leaf' as const, paneId: 'editor-1-1-0-old' }, browser: { id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', width: 420, collapsed: false } } } },
    '4': { activeTab: 1, tabs: { '1': { tree: null } } },
  },
  editors: { 'editor-1-1-0-old': { ws: 1, tab: 1, ord: 0, path: '/old' } },
  frozen: { 'amber-1-1-1-old': { note: 'old' }, 'amber-4-1-0-keep': { note: 'keep' } },
}

function doc(withBrowser: boolean): WorkspaceDoc {
  return { version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 7, tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p1' } }, panes: [
    { id: 'p0', kind: 'shell', cwd: '/tmp', ord: 0, scrollback: '', frozenNote: 'restored' },
    { id: 'p1', kind: 'editor', cwd: '', ord: 1, scrollback: '', path: '/new' },
  ], ...(withBrowser ? { browser: { mode: 'browse', safeRestoreUrl: 'https://example.test/' } } : {}) }] }] }
}

describe('prepareWorkspaceImport', () => {
  it('derives destinations in main and includes trees, editors, and frozen intent in one sidecar', () => {
    let n = 0
    const prepared = prepareWorkspaceImport({ current, browserState: emptyBrowserState(1), doc: doc(true), mode: 'replace', activeWorkspace: 1, mintId: () => `mint${++n}` })
    expect(prepared.plan.targetWorkspaces).toEqual([1])
    expect(prepared.next.workspaces['1']!.tabs['7']!.tree).not.toBeNull()
    expect(Object.values(prepared.next.editors ?? {})).toContainEqual(expect.objectContaining({ ws: 1, tab: 7, path: '/new' }))
    expect(prepared.next.editors).not.toHaveProperty('editor-1-1-0-old')
    expect(Object.entries(prepared.next.frozen ?? {})).toContainEqual([expect.stringMatching(/^amber-1-7-/), { note: 'restored' }])
    expect(prepared.next.frozen).toHaveProperty('amber-4-1-0-keep')
    expect(prepared.next.frozen).not.toHaveProperty('amber-1-1-1-old')
    expect(prepared.needsBrowserHost).toBe(true)
  })

  it('commits the complete sidecar and browser resources through the production transaction', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'amber-workspace-import-')); dirs.push(dir)
    const layoutPath = join(dir, 'ui-layout.json'); const stored = await saveLayoutFile(layoutPath, serializeLayout(current), null)
    if (!('ok' in stored)) throw new Error('fixture save failed')
    const store = new TabBrowserStateStore(dir)
    const browserState = stageWorkspaceBrowserState(await store.load(), { entries: [{ id: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', browser: { mode: 'browse', safeRestoreUrl: 'https://old.test/' } }], recovery: [] }, 1)
    await store.save(browserState)
    let n = 0
    const prepared = prepareWorkspaceImport({ current, browserState, doc: doc(true), mode: 'replace', activeWorkspace: 1, mintId: () => `mint${++n}` })
    let imported = false
    await commitPreparedWorkspaceImport({ prepared, layoutPath, expectedLayoutVersion: stored.version, browserStore: store, browserHost: {
      importWorkspaceBrowsersCommitted: async () => { imported = true }, destroyForAssociation: async () => {},
    } })
    expect(imported).toBe(true)
    const reloaded = parseLayout(await readFile(layoutPath, 'utf8'))
    expect(reloaded.editors).toEqual(prepared.next.editors)
    expect(reloaded.frozen).toEqual(prepared.next.frozen)
    expect(reloaded.workspaces).toEqual(prepared.next.workspaces)
    expect(Object.keys((await store.load()).records)).toEqual([prepared.plan.browserRails[0]!.id])
    expect((await store.load()).records).not.toHaveProperty('browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa')
  })

  it('keeps v1 extra browser intent as bounded recovery when main parses the portable source', () => {
    const legacy = parseWorkspaceFile(JSON.stringify({ version: 1, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'split', dir: 'h', ratio: 0.5, a: { kind: 'leaf', paneId: 'p0' }, b: { kind: 'leaf', paneId: 'p1' } }, panes: [
      { id: 'p0', kind: 'browser', cwd: '', ord: 0, scrollback: '', url: 'https://one.test/' },
      { id: 'p1', kind: 'browser', cwd: '', ord: 1, scrollback: '', url: 'https://two.test/' },
    ] }] }] }))
    const prepared = prepareWorkspaceImport({ current: { version: 2, activeWorkspace: 1, workspaces: { '1': current.workspaces['1']! } }, browserState: emptyBrowserState(1), doc: legacy, mode: 'new', activeWorkspace: 1, mintId: () => 'mint' })
    expect(prepared.browsers.entries).toHaveLength(1)
    expect(prepared.browsers.recovery).toEqual([expect.objectContaining({ browser: expect.objectContaining({ safeRestoreUrl: 'https://two.test/' }) })])
  })

  it('rejects over-budget, malformed and dangerous docs before planning', () => {
    const FULL_B64 = 'A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS - 1) + '='
    const base = { current: { version: 2, activeWorkspace: 1, workspaces: { '1': current.workspaces['1']! } }, browserState: null, mode: 'new' as const, activeWorkspace: 1, mintId: () => 'mint' }
    const withPanes = (panes: WorkspaceDoc['workspaces'][number]['tabs'][number]['panes']): WorkspaceDoc => ({
      version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes }] }],
    })
    const pane = (i: number, scrollback: string) => ({ id: `p${i}`, kind: 'shell' as const, cwd: '/tmp', ord: i, scrollback })
    expect(() => prepareWorkspaceImport({ ...base, doc: withPanes(Array.from({ length: 9 }, (_, i) => pane(i, FULL_B64))) }))
      .toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    expect(() => prepareWorkspaceImport({ ...base, doc: withPanes([...Array.from({ length: 8 }, (_, i) => pane(i, FULL_B64)), pane(8, 'AQ==')]) }))
      .toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    expect(() => prepareWorkspaceImport({ ...base, doc: withPanes([pane(0, 'AB=C')]) })).toThrow('WORKSPACE_SCROLLBACK_INVALID')
    const dangerous = withPanes([pane(0, '')])
    dangerous.workspaces[0]!.tabs[0]!.panes[0]!.id = '__proto__'
    expect(() => prepareWorkspaceImport({ ...base, doc: dangerous })).toThrow(/WORKSPACE_PANE_KEY/)
    const badTree: WorkspaceDoc = { version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: { kind: 'leaf', paneId: 'constructor' }, panes: [pane(0, '')] }] }] }
    expect(() => prepareWorkspaceImport({ ...base, doc: badTree })).toThrow(/WORKSPACE_TREE_LIMIT/)
  })

  it('accepts exactly eight full rings and commits nothing over budget', async () => {
    const FULL_B64 = 'A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS - 1) + '='
    const eight: WorkspaceDoc = {
      version: 2, scope: 'one',
      workspaces: [{ tabs: [{ tab: 1, tree: null, panes: Array.from({ length: 8 }, (_, i) => ({ id: `p${i}`, kind: 'shell' as const, cwd: '/tmp', ord: i, scrollback: FULL_B64 })) }] }],
    }
    const prepared = prepareWorkspaceImport({ current: { version: 2, activeWorkspace: 1, workspaces: { '1': current.workspaces['1']! } }, browserState: null, doc: eight, mode: 'new', activeWorkspace: 1, mintId: () => 'mint' })
    const decoded = Object.values(prepared.plan.scrollback)
    expect(decoded).toHaveLength(8)
    expect(decoded.reduce((sum, bytes) => sum + bytes.byteLength, 0)).toBe(WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES)
    expect(decoded.every((bytes) => bytes.byteLength === WORKSPACE_SCROLLBACK_MAX_BYTES)).toBe(true)
    // A hand-tampered prepared plan is refused at commit, layout untouched.
    const dir = await mkdtemp(join(tmpdir(), 'amber-workspace-import-budget-')); dirs.push(dir)
    const path = join(dir, 'ui-layout.json')
    const initial = await saveLayoutFile(path, serializeLayout({ version: 2, activeWorkspace: 1, workspaces: { '1': current.workspaces['1']! } }), null)
    if (!('ok' in initial)) throw new Error('fixture save failed')
    const before = await readFile(path, 'utf8')
    prepared.plan.scrollback['amber-tampered'] = new Uint8Array(WORKSPACE_SCROLLBACK_MAX_BYTES + 1)
    await expect(commitPreparedWorkspaceImport({ prepared, layoutPath: path, expectedLayoutVersion: initial.version, browserStore: null, browserHost: null }))
      .rejects.toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    expect(await readFile(path, 'utf8')).toBe(before)
  })

  it('requires no BrowserHost for a terminal/editor-only new import', async () => {
    const prepared = prepareWorkspaceImport({ current: { version: 2, activeWorkspace: 1, workspaces: { '1': current.workspaces['1']! } }, browserState: null, doc: doc(false), mode: 'new', activeWorkspace: 1, mintId: () => 'mint' })
    expect(prepared.plan.targetWorkspaces).toEqual([2])
    expect(prepared.needsBrowserHost).toBe(false)
    expect(prepared.browsers).toEqual({ entries: [], recovery: [] })
    const dir = await mkdtemp(join(tmpdir(), 'amber-workspace-no-browser-')); dirs.push(dir)
    const path = join(dir, 'ui-layout.json'); const initial = await saveLayoutFile(path, serializeLayout({ version: 2, activeWorkspace: 1, workspaces: { '1': current.workspaces['1']! } }), null)
    if (!('ok' in initial)) throw new Error('fixture save failed')
    await expect(commitPreparedWorkspaceImport({ prepared, layoutPath: path, expectedLayoutVersion: initial.version, browserStore: null, browserHost: null })).resolves.toHaveProperty('version')
    expect(parseLayout(await readFile(path, 'utf8')).workspaces['2']).toBeDefined()
  })
})
