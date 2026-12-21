import { describe, expect, it } from 'vitest'
import { mkdtemp, mkdir, writeFile, readFile, readdir, symlink } from 'node:fs/promises'
import { join } from 'node:path'
import { tmpdir } from 'node:os'
import { loadProductivityFile, saveProductivityFile, readProjectProfile, writeCheckpoint, readCheckpoint, deleteCheckpoint, listCheckpoints, contained } from './productivityIO'
import { serializeCheckpoint } from '../shared/checkpoint'
import { WORKSPACE_FILE_MAX_BYTES, WORKSPACE_SCROLLBACK_MAX_CHARS, type WorkspaceDoc } from '../shared/workspaceFile'

const doc: WorkspaceDoc = { version: 1, scope: 'one', workspaces: [{ tabs: [] }] }

describe('productivity IO', () => {
  it('uses exact-content CAS and refuses oversized loads', async () => {
    const root = await mkdtemp(join(tmpdir(), 'amber-productivity-'))
    const path = join(root, 'productivity.json')
    expect(await loadProductivityFile(path)).toEqual({ text: null, version: null })
    expect(await saveProductivityFile(path, '{"version":1}', null)).toEqual({ ok: true, version: '{"version":1}' })
    expect(await saveProductivityFile(path, 'new', null)).toEqual({ conflict: true, text: '{"version":1}', version: '{"version":1}' })
    const invalid = join(root, 'invalid.json')
    expect(await saveProductivityFile(invalid, 'not-json', null)).toEqual({ error: 'invalid productivity file' })
    const link = join(root, 'linked.json')
    await symlink(path, link)
    expect(await loadProductivityFile(link)).toEqual({ text: null, version: null })
    expect(await saveProductivityFile(link, '{"version":1}', null)).toEqual({ error: 'productivity path is not a regular file' })
    await writeFile(path, 'x'.repeat(4 * 1024 * 1024 + 1))
    expect(await loadProductivityFile(path)).toEqual({ text: null, version: null })
  })

  it('validates project containment and real directories', async () => {
    const root = await mkdtemp(join(tmpdir(), 'amber-project-'))
    await mkdir(join(root, 'app'))
    await writeFile(join(root, '.amber.toml'), 'version = 1\n[[pane]]\nkind = "shell"\ncwd = "app"\n')
    const result = await readProjectProfile(root)
    expect('profile' in result && result.resolvedCwds[0]).toBe(join(root, 'app'))
    expect(contained('/tmp/root/app', '/tmp/root/app2')).toBe(false)
  })

  it('contains checkpoint paths and roundtrips valid files', async () => {
    const root = await mkdtemp(join(tmpdir(), 'amber-checkpoint-'))
    const id = 'checkpoint-123'
    const text = serializeCheckpoint(doc, { id, name: 'manual', createdAt: 10, scope: 'one', automatic: false })
    await writeCheckpoint(root, id, text)
    expect(text.startsWith('{"checkpoint":')).toBe(true)
    expect(await readCheckpoint(root, id)).toBe(text)
    expect((await listCheckpoints(root))[0]?.id).toBe(id)
    await deleteCheckpoint(root, id)
    expect(await listCheckpoints(root)).toEqual([])
    await expect(writeCheckpoint(root, '../escape', text)).rejects.toThrow(/id/)
  })

  it('retains only the newest 20 automatic checkpoints and never prunes manual ones', async () => {
    const root = await mkdtemp(join(tmpdir(), 'amber-checkpoint-retention-'))
    const manualId = 'checkpoint-manual'
    await writeCheckpoint(root, manualId, serializeCheckpoint(doc, { id: manualId, name: 'manual', createdAt: 0, scope: 'one', automatic: false }))
    for (let index = 0; index < 21; index += 1) {
      const id = `checkpoint-auto-${String(index).padStart(2, '0')}`
      await writeCheckpoint(root, id, serializeCheckpoint(doc, { id, name: `auto ${index}`, createdAt: index + 1, scope: 'one', automatic: true }))
    }
    const listed = await listCheckpoints(root)
    expect(listed.filter((point) => point.automatic)).toHaveLength(20)
    expect(listed.map((point) => point.id)).toContain(manualId)
    expect(listed.map((point) => point.id)).not.toContain('checkpoint-auto-00')
  })

  it('lists bounded metadata without parsing the workspace body and rejects symlinks', async () => {
    const root = await mkdtemp(join(tmpdir(), 'amber-checkpoint-meta-'))
    const dir = join(root, 'checkpoints')
    await mkdir(dir)
    const meta = { id: 'checkpoint-meta', name: 'metadata only', createdAt: 20, scope: 'one' as const, automatic: false }
    await writeFile(join(dir, 'checkpoint-meta.amberws'), JSON.stringify({ checkpoint: meta, version: 1, scope: 'one', workspaces: 'not a workspace' }))
    expect((await listCheckpoints(root))[0]).toMatchObject(meta)
    await expect(readCheckpoint(root, meta.id)).rejects.toThrow(/workspace/)
    const outside = join(root, 'outside.amberws')
    await writeFile(outside, serializeCheckpoint(doc, { ...meta, id: 'checkpoint-link' }))
    await symlink(outside, join(dir, 'checkpoint-link.amberws'))
    expect((await listCheckpoints(root)).map((entry) => entry.id)).not.toContain('checkpoint-link')
    await expect(readCheckpoint(root, 'checkpoint-link')).rejects.toThrow(/regular file/)
  })

  it('checkpointUsesWorkspaceBudget and a failed write leaves the prior checkpoint byte-identical', async () => {
    const FULL_B64 = 'A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS - 1) + '='
    const root = await mkdtemp(join(tmpdir(), 'amber-checkpoint-budget-'))
    const id = 'checkpoint-budget'
    const meta = { id, name: 'budget', createdAt: 30, scope: 'one' as const, automatic: false }
    const valid = serializeCheckpoint(doc, meta)
    await writeCheckpoint(root, id, valid)
    const path = join(root, 'checkpoints', `${id}.amberws`)
    // Nine full rings in hand-crafted text (bypassing serializeCheckpoint):
    // writeCheckpoint must validate before replacing the prior valid file.
    const nine = { version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: Array.from({ length: 9 }, (_, i) => ({ id: `p${i}`, kind: 'shell', cwd: '/w', ord: i, scrollback: FULL_B64 })) }] }] }
    await expect(writeCheckpoint(root, id, JSON.stringify({ checkpoint: meta, ...nine }))).rejects.toThrow('WORKSPACE_SCROLLBACK_LIMIT')
    expect(await readFile(path, 'utf8')).toBe(valid)
    expect(await readCheckpoint(root, id)).toBe(valid)
    // Malformed JSON and over-workspace-limit files likewise never replace it.
    await expect(writeCheckpoint(root, id, '{broken')).rejects.toThrow(/checkpoint/)
    expect(await readFile(path, 'utf8')).toBe(valid)
    const oversized = JSON.stringify({ checkpoint: meta, version: 2, scope: 'one', workspaces: [], pad: 'x'.repeat(WORKSPACE_FILE_MAX_BYTES) })
    await expect(writeCheckpoint(root, id, oversized)).rejects.toThrow('WORKSPACE_FILE_LIMIT')
    expect(await readFile(path, 'utf8')).toBe(valid)
  })

  it('a failed checkpoint write removes only its own temp file', async () => {
    const root = await mkdtemp(join(tmpdir(), 'amber-checkpoint-tmp-'))
    const id = 'checkpoint-blocked'
    const dir = join(root, 'checkpoints')
    await mkdir(join(dir, `${id}.amberws`), { recursive: true })
    const text = serializeCheckpoint(doc, { id, name: 'blocked', createdAt: 1, scope: 'one', automatic: false })
    await expect(writeCheckpoint(root, id, text)).rejects.toThrow()
    expect((await readdir(dir)).filter((entry) => entry.endsWith('.tmp'))).toEqual([])
  })

  it('refuses a productivity save whose template doc fails workspace checks', async () => {
    const FULL_B64 = 'A'.repeat(WORKSPACE_SCROLLBACK_MAX_CHARS - 1) + '='
    const root = await mkdtemp(join(tmpdir(), 'amber-productivity-budget-'))
    const path = join(root, 'productivity.json')
    expect(await saveProductivityFile(path, '{"version":1}', null)).toEqual({ ok: true, version: '{"version":1}' })
    const panes = (scrollback: string) => [{ id: 'p0', kind: 'shell', cwd: '/w', ord: 0, scrollback }]
    const templateText = (scrollback: string) => JSON.stringify({
      version: 1,
      templates: [{ id: 'template-over', name: 'over', createdAt: 1, doc: { version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: panes(scrollback) }] }] } }],
    })
    // Malformed history padding inside a template doc: rejected by the same
    // workspace reader checks, prior valid file untouched.
    expect(await saveProductivityFile(path, templateText('AB=C'), '{"version":1}')).toEqual({ error: 'invalid productivity file' })
    expect(await loadProductivityFile(path)).toEqual({ text: '{"version":1}', version: '{"version":1}' })
    // Nine full rings cannot even fit the 4 MiB productivity cap.
    const nine = { version: 1, templates: [{ id: 'template-nine', name: 'nine', createdAt: 1, doc: { version: 2, scope: 'one', workspaces: [{ tabs: [{ tab: 1, tree: null, panes: Array.from({ length: 9 }, (_, i) => ({ id: `p${i}`, kind: 'shell', cwd: '/w', ord: i, scrollback: FULL_B64 })) }] }] } }] }
    expect(await saveProductivityFile(path, JSON.stringify(nine), '{"version":1}')).toEqual({ error: 'productivity file exceeds 4 MiB' })
    expect(await loadProductivityFile(path)).toEqual({ text: '{"version":1}', version: '{"version":1}' })
  })
})
