import { assertWorkspaceFileBytes, parseWorkspaceFile, utf8ByteLength, WORKSPACE_FILE_MAX_BYTES, type WorkspaceDoc } from './workspaceFile'

export const CHECKPOINT_ID = /^[a-z0-9-]{8,64}$/
// Outer read guard for checkpoint files. The effective limit delegates to
// the workspace budget (WORKSPACE_FILE_MAX_BYTES, 32 MiB) inside
// parseWorkspaceFile, so a checkpoint between the two limits fails with the
// workspace limit — the same limit every portable save enforces.
export const CHECKPOINT_FILE_MAX = 128 * 1024 * 1024
export interface CheckpointMeta {
  id: string
  name: string
  createdAt: number
  scope: 'one' | 'all'
  automatic: boolean
}
export interface CheckpointDoc extends WorkspaceDoc { checkpoint: CheckpointMeta }
export interface CheckpointSummary extends CheckpointMeta { bytes: number }

export function parseCheckpointMeta(meta: unknown): CheckpointMeta {
  if (!meta || typeof meta !== 'object' || Array.isArray(meta)) throw new Error('missing checkpoint metadata')
  const m = meta as Record<string, unknown>
  if (typeof m['id'] !== 'string' || !CHECKPOINT_ID.test(m['id'])) throw new Error('invalid checkpoint id')
  if (typeof m['name'] !== 'string' || m['name'].length === 0 || [...m['name']].length > 80) throw new Error('invalid checkpoint name')
  if (typeof m['createdAt'] !== 'number' || !Number.isFinite(m['createdAt'])) throw new Error('invalid checkpoint time')
  if (m['scope'] !== 'one' && m['scope'] !== 'all') throw new Error('invalid checkpoint scope')
  if (typeof m['automatic'] !== 'boolean') throw new Error('invalid checkpoint origin')
  return { id: m['id'], name: m['name'], createdAt: m['createdAt'], scope: m['scope'], automatic: m['automatic'] }
}

export function parseCheckpoint(text: string): CheckpointDoc {
  if (utf8ByteLength(text, CHECKPOINT_FILE_MAX) > CHECKPOINT_FILE_MAX) throw new Error('checkpoint exceeds 128 MiB')
  let raw: unknown
  try { raw = JSON.parse(text) } catch { throw new Error('invalid checkpoint JSON') }
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) throw new Error('invalid checkpoint')
  const checkpoint = parseCheckpointMeta((raw as Record<string, unknown>)['checkpoint'])
  // Delegates to the workspace limit (32 MiB file, 16 MiB decoded histories)
  // and the full structural validator — the effective failing limit.
  const doc = parseWorkspaceFile(text)
  return { ...doc, checkpoint }
}

export function serializeCheckpoint(doc: WorkspaceDoc, checkpoint: CheckpointMeta): string {
  // Metadata first lets the index read a tiny bounded prefix; restoring is the
  // only operation that parses the potentially 128 MiB workspace payload.
  parseCheckpointMeta(checkpoint)
  const text = JSON.stringify({ checkpoint, ...doc })
  assertWorkspaceFileBytes(text)
  // Same checks as every workspace save/read: an over-budget or malformed
  // checkpoint must never be written over a prior valid one.
  parseWorkspaceFile(text)
  return text
}

// Re-exported so checkpoint callers report the effective workspace limit.
export { WORKSPACE_FILE_MAX_BYTES }
