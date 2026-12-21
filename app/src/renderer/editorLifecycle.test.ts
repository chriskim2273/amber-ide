import { Text } from '@codemirror/state'
import { describe, expect, it } from 'vitest'
import { docIsDirty, EditorDraftSync } from './Editor'

// Pure lifecycle logic behind Editor.tsx (the CodeMirror view itself needs a
// DOM, which the node test environment does not provide). These cover the
// D3 editor contract: precise immutable-document dirty checks (including
// undo-to-clean) and draft writes a late completion cannot resurrect.

describe('docIsDirty', () => {
  it('is clean for the identical document reference', () => {
    const doc = Text.of(['{', '  "a": 1', '}'])
    expect(docIsDirty(doc, doc)).toBe(false)
  })

  it('is clean after undo-to-clean produces a fresh but equal document', () => {
    const baseline = Text.of(['hello', 'world'])
    const edited = baseline.replace(0, 0, Text.of(['x']))
    expect(docIsDirty(edited, baseline)).toBe(true)
    const undone = edited.replace(0, 1, Text.of(['']))
    expect(undone).not.toBe(baseline)
    expect(docIsDirty(undone, baseline)).toBe(false)
  })

  it('is dirty for same-length different content and for length changes', () => {
    const baseline = Text.of(['abc'])
    expect(docIsDirty(Text.of(['abd']), baseline)).toBe(true)
    expect(docIsDirty(Text.of(['abcd']), baseline)).toBe(true)
    expect(docIsDirty(Text.of(['ab']), baseline)).toBe(true)
  })

  it('treats a missing baseline as the empty document', () => {
    expect(docIsDirty(Text.of(['']), null)).toBe(false)
    expect(docIsDirty(Text.of(['x']), null)).toBe(true)
  })

  it('stays precise on a large document with a one-character edit', () => {
    const lines = Array.from({ length: 10_000 }, (_, i) => `line ${i} ${'x'.repeat(40)}`)
    const baseline = Text.of(lines)
    const edited = baseline.replace(1, 2, Text.of(['y']))
    expect(docIsDirty(edited, baseline)).toBe(true)
    expect(docIsDirty(Text.of([...lines]), baseline)).toBe(false)
  })
})

interface Deferred<T> { promise: Promise<T>; resolve: (value: T) => void; reject: (e: unknown) => void }

function deferred<T = void>(): Deferred<T> {
  let resolve!: (value: T) => void
  let reject!: (e: unknown) => void
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej })
  return { promise, resolve, reject }
}

const flush = async (): Promise<void> => { await new Promise((r) => setTimeout(r, 0)); await new Promise((r) => setTimeout(r, 0)) }

describe('EditorDraftSync', () => {
  it('runs a clear after an in-flight write so the write cannot resurrect the draft', async () => {
    const ops: string[] = []
    let draft: string | null = null
    const gate = deferred()
    const sync = new EditorDraftSync({
      write: async (_paneId, text) => { ops.push(`write:${text}`); await gate.promise; draft = text },
      clear: async () => { ops.push('clear'); draft = null },
    })
    sync.requestWrite('pane-1', 'unsaved edits')
    await flush()
    expect(ops).toEqual(['write:unsaved edits'])
    sync.requestClear('pane-1')
    gate.resolve()
    await flush()
    expect(ops).toEqual(['write:unsaved edits', 'clear'])
    expect(draft).toBeNull()
  })

  it('skips a queued write superseded by a clear', async () => {
    const writes: string[] = []
    let clears = 0
    const gate = deferred()
    const sync = new EditorDraftSync({
      write: async (_paneId, text) => { writes.push(text); await gate.promise },
      clear: async () => { clears += 1 },
    })
    sync.requestWrite('pane-1', 'first')
    await flush()
    sync.requestWrite('pane-1', 'second')
    sync.requestClear('pane-1')
    gate.resolve()
    await flush()
    expect(writes).toEqual(['first'])
    expect(clears).toBe(1)
  })

  it('lands the newest write after a save-then-edit-again sequence', async () => {
    const ops: string[] = []
    let draft: string | null = null
    const gate = deferred()
    const sync = new EditorDraftSync({
      write: async (_paneId, text) => { ops.push(`write:${text}`); await gate.promise; draft = text },
      clear: async () => { ops.push('clear'); draft = null },
    })
    sync.requestWrite('pane-1', 'before save')
    await flush()
    sync.requestClear('pane-1') // save landed
    sync.requestWrite('pane-1', 'after save') // user kept typing
    gate.resolve()
    await flush()
    expect(draft).toBe('after save')
    expect(ops[0]).toBe('write:before save')
    expect(ops.at(-1)).toBe('write:after save')
  })

  it('keeps the chain alive when the sink rejects', async () => {
    const ops: string[] = []
    const sync = new EditorDraftSync({
      write: async () => { throw new Error('disk gone') },
      clear: async () => { ops.push('clear') },
    })
    sync.requestWrite('pane-1', 'x')
    sync.requestClear('pane-1')
    await flush()
    expect(ops).toEqual(['clear'])
  })
})
