import { describe, expect, it } from 'vitest'
import { emptyProductivity, nextPresetInputSlot, parseProductivity, replayProductivity, serializeProductivity } from './productivity'
import { parseProjectProfile } from './projectProfile'
import { parseCheckpoint, serializeCheckpoint } from './checkpoint'
import { parseHandoff, serializeHandoff } from './handoff'
import { buildLoadPlan, WORKSPACE_FILE_MAX_BYTES, WORKSPACE_SCROLLBACK_MAX_BYTES, WORKSPACE_SCROLLBACK_MAX_CHARS, WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES, type WorkspaceDoc } from './workspaceFile'

const doc: WorkspaceDoc = { version: 1, scope: 'one', workspaces: [{ tabs: [] }] }

describe('productivity schemas', () => {
  it('defaults malformed files and shape-guards bounded metadata', () => {
    expect(parseProductivity('bad')).toEqual(emptyProductivity())
    const value = emptyProductivity()
    value.bookmarks['s'] = Array.from({ length: 110 }, (_, i) => ({
      id: `bookmark-${String(i).padStart(3, '0')}`, createdAt: i,
      label: 'l'.repeat(130), excerpt: 'e'.repeat(600),
    }))
    const parsed = parseProductivity(serializeProductivity(value))
    expect(parsed.bookmarks['s']).toHaveLength(100)
    expect(parsed.bookmarks['s']![0]!.label).toHaveLength(120)
    expect(parsed.bookmarks['s']![0]!.excerpt).toHaveLength(500)
  })

  it('replays queued local operations over a fresh CAS-conflict remote', () => {
    const remote = emptyProductivity()
    remote.templates.push({ id: 'template-remote', name: 'remote', createdAt: 1, doc })
    remote.inputSlots.push({ slot: 1, label: 'remote', text: 'remote text', updatedAt: 1 })
    const rebased = replayProductivity(remote, [
      (file) => ({ ...file, notifications: { ...file.notifications, activity: true } }),
      (file) => ({ ...file, bookmarks: { ...file.bookmarks, session: [{ id: 'bookmark-local', createdAt: 2, label: 'local', excerpt: 'needle' }] } }),
      (file) => ({ ...file, inputSlots: [...file.inputSlots, { slot: 2, label: 'local', text: 'local text', updatedAt: 2 }] }),
    ])
    expect(rebased.templates[0]?.name).toBe('remote')
    expect(rebased.notifications.activity).toBe(true)
    expect(rebased.bookmarks['session']?.[0]?.label).toBe('local')
    expect(rebased.inputSlots.map((entry) => entry.label)).toEqual(['remote', 'local'])
  })

  it('shape-guards stable preset input slots and never retains submit/control bytes', () => {
    const value = emptyProductivity() as unknown as Record<string, unknown>
    value['inputSlots'] = [
      { slot: 2, label: 'Deploy', text: 'npm run deploy', updatedAt: 10 },
      { slot: 2, label: 'duplicate', text: 'ignored', updatedAt: 11 },
      { slot: 3, label: 'newline', text: 'echo unsafe\n', updatedAt: 12 },
      { slot: 4, label: 'escape', text: 'echo\u001b[31m', updatedAt: 13 },
      { slot: 21, label: 'too high', text: 'ignored', updatedAt: 14 },
    ]
    const parsed = parseProductivity(JSON.stringify(value))
    expect(parsed.inputSlots).toEqual([{ slot: 2, label: 'Deploy', text: 'npm run deploy', updatedAt: 10 }])
    expect(nextPresetInputSlot(parsed.inputSlots)).toBe(1)
    expect(nextPresetInputSlot(Array.from({ length: 20 }, (_, index) => ({ slot: index + 1, label: 'x', text: 'x', updatedAt: 1 })))).toBeNull()
  })

  it('parses the strict non-executable project profile', () => {
    expect(parseProjectProfile(`version = 1\nname = "web"\n[[pane]]\nkind = "shell"\ncwd = "."\n[[pane]]\nkind = "codex"\ncwd = "app"\ndirection = "v"`)).toEqual({
      version: 1, name: 'web', panes: [
        { kind: 'shell', cwd: '.', direction: 'h' },
        { kind: 'codex', cwd: 'app', direction: 'v' },
      ],
    })
    for (const source of [
      `version = 1\ncommand = "rm -rf /"\n[[pane]]\nkind = "shell"\ncwd = "."`,
      `version = 1\n[[pane]]\nkind = "shell"\ncwd = "../escape"`,
      `version = 1\n[[pane]]\nkind = "browser"\ncwd = "."`,
      `version = 2\n[[pane]]\nkind = "shell"\ncwd = "."`,
    ]) expect(() => parseProjectProfile(source)).toThrow()
  })

  it('keeps checkpoints valid as ordinary workspace documents', () => {
    const text = serializeCheckpoint(doc, { id: 'checkpoint-123', name: 'before replace', createdAt: 5, scope: 'one', automatic: true })
    const parsed = parseCheckpoint(text)
    expect(parsed.checkpoint.name).toBe('before replace')
    expect(parsed.workspaces).toEqual(doc.workspaces)
  })

  it('checkpointUsesWorkspaceBudget', () => {
    const FULL_B64 = 'A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS - 1) + '='
    const meta = { id: 'checkpoint-budget', name: 'budget', createdAt: 7, scope: 'one' as const, automatic: true }
    const withScrollbacks = (scrollbacks: string[]): WorkspaceDoc => ({
      version: 2, scope: 'one',
      workspaces: [{ tabs: [{ tab: 1, tree: null, panes: scrollbacks.map((scrollback, i) => ({ id: `p${i}`, kind: 'shell' as const, cwd: '/w', ord: i, scrollback })) }] }],
    })
    // Exactly eight full rings: readable checkpoint at the decoded total.
    const eight = withScrollbacks(Array.from({ length: 8 }, () => FULL_B64))
    const parsed = parseCheckpoint(serializeCheckpoint(eight, meta))
    expect(parsed.checkpoint).toEqual(meta)
    let n = 0
    const plan = buildLoadPlan(parsed, { mode: 'new', nextWs: 3, mintId: () => `m${n++}` })
    expect(Object.values(plan.scrollback).reduce((sum, bytes) => sum + bytes.byteLength, 0)).toBe(WORKSPACE_TOTAL_SCROLLBACK_MAX_BYTES)
    expect(Object.values(plan.scrollback).every((bytes) => bytes.byteLength === WORKSPACE_SCROLLBACK_MAX_BYTES)).toBe(true)
    // One decoded byte over the total never serializes.
    expect(() => serializeCheckpoint(withScrollbacks([...Array.from({ length: 8 }, () => FULL_B64), 'AQ==']), meta))
      .toThrow('WORKSPACE_SCROLLBACK_LIMIT')
  })

  it('checkpoint file over the workspace limit fails with the workspace limit', () => {
    const meta = { id: 'checkpoint-budget', name: 'budget', createdAt: 7, scope: 'one' as const, automatic: true }
    // The 128 MiB outer guard delegates to the 32 MiB workspace limit: a
    // checkpoint file over 32 MiB (but under 128 MiB) fails as WORKSPACE_FILE_LIMIT.
    const oversized = JSON.stringify({ checkpoint: meta, version: 2, scope: 'one', workspaces: [], pad: 'x'.repeat(WORKSPACE_FILE_MAX_BYTES) })
    expect(() => parseCheckpoint(oversized)).toThrow('WORKSPACE_FILE_LIMIT')
    // Invalid metadata is rejected by the writer, not just the reader.
    expect(() => serializeCheckpoint(doc, { ...meta, id: 'BAD ID' })).toThrow(/checkpoint id/)
  })

  it('serializes bounded handoffs without a reusable daemon name', () => {
    const text = serializeHandoff({
      version: 1, exportedAt: 10,
      session: { kind: 'shell', cwd: '/tmp', slot: 2, title: 'work' },
      scrollback: 'YWJj', bookmarks: [],
    })
    const parsed = parseHandoff(text)
    expect(parsed.session).toEqual({ kind: 'shell', cwd: '/tmp', slot: 2, title: 'work' })
    expect(text).not.toContain('amber-1-1')
    for (const corrupt of [
      { ...parsed, scrollback: 'not base64!' },
      { ...parsed, session: { ...parsed.session, kind: 'x'.repeat(33) } },
      { ...parsed, session: { ...parsed.session, cwd: 'x'.repeat(4097) } },
      { ...parsed, session: { ...parsed.session, slot: -1 } },
    ]) expect(() => parseHandoff(JSON.stringify(corrupt))).toThrow()
  })
})
