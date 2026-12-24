// The renderer's control gestures, and the one place each becomes a daemon
// control message.
//
// Its own module because `index.ts` wires a live socket and
// `process.parentPort` at import time: a test that imported the mapping from
// there would boot the whole utility process.

import type { Frame, PauseAction } from '../shared/proto'
import type { TaskRequest } from '../shared/tasks'

/**
 * Every control gesture the renderer can ask for, as it arrives over the
 * control MessagePort.
 */
export type DaemonCommand =
  | { cmd: 'create'; name: string; cwd: string; sessionKind: string; title?: string }
  | { cmd: 'kill'; name: string }
  | { cmd: 'rename'; from: string; to: string }
  | { cmd: 'setTitle'; name: string; title: string | null }
  // With a requestId the dump runs on an isolated per-request socket (see
  // dumpBacklog.ts) and its reply comes back tagged with that id; without one
  // it keeps the legacy shared-connection, name-correlated path.
  | { cmd: 'dumpBacklog'; name: string; requestId?: number }
  | { cmd: 'cancelDump'; requestId: number }
  | { cmd: 'searchScrollback'; requestId: number; query: string; names: string[]; limit: number }
  | { cmd: 'listRecoveryEvents'; limit: number }
  | { cmd: 'clearRecoveryEvents' }
  | { cmd: 'listClosed' }
  | { cmd: 'reopenClosed'; id: string; name: string }
  | { cmd: 'forgetClosed'; id: string }
  | { cmd: 'suspend'; name: string }
  | { cmd: 'resume'; name: string }
  | { cmd: 'setProtected'; name: string; protected: boolean }
  | { cmd: 'setPaneMemoryLimit'; name: string; mb: number | null }
  | { cmd: 'resolvePause'; name: string; action: PauseAction; since: number }
  | { cmd: 'focus'; name: string }
  | { cmd: 'getMemoryBudget' }
  | { cmd: 'setMemoryBudget'; mb: number }
  // B1 capability discovery + M1 detailed memory (solicited replies only:
  // `Capabilities` / `MemoryDetails` arrive via onDaemonEvent).
  | { cmd: 'getCapabilities' }
  | { cmd: 'getMemoryDetails' }
  | { cmd: 'getTasks'; requestId: number; open: string[]; history: boolean }
  | { cmd: 'taskAction'; requestId: number; request: TaskRequest }
  | { cmd: 'snapshot' }
  // Agent plan quota; the daemon answers from its poller cache with `Usage`.
  | { cmd: 'getUsage'; refresh?: boolean }

/**
 * Map one renderer gesture onto the control message it sends. Extracted from
 * the port handler so the mapping is testable without a live socket — this is
 * the one place a gesture becomes a daemon message.
 */
export function handleDaemonCommand(
  conn: { send: (f: Frame) => void },
  cmd: DaemonCommand,
  dumps?: { request: (requestId: number, name: string) => void; cancel: (requestId: number) => void },
): void {
  if (cmd.cmd === 'create') {
    conn.send({ type: 'control', msg: { kind: 'Create', name: cmd.name, cwd: cmd.cwd, sessionKind: cmd.sessionKind, ...(cmd.title === undefined ? {} : { title: cmd.title }) } })
  } else if (cmd.cmd === 'kill') {
    conn.send({ type: 'control', msg: { kind: 'Kill', name: cmd.name } })
  } else if (cmd.cmd === 'rename') {
    conn.send({ type: 'control', msg: { kind: 'Rename', from: cmd.from, to: cmd.to } })
  } else if (cmd.cmd === 'setTitle') {
    conn.send({ type: 'control', msg: { kind: 'SetTitle', name: cmd.name, title: cmd.title } })
  } else if (cmd.cmd === 'dumpBacklog') {
    if (dumps && cmd.requestId !== undefined) dumps.request(cmd.requestId, cmd.name)
    else conn.send({ type: 'control', msg: { kind: 'DumpBacklog', name: cmd.name } })
  } else if (cmd.cmd === 'cancelDump') {
    dumps?.cancel(cmd.requestId)
  } else if (cmd.cmd === 'searchScrollback') {
    conn.send({
      type: 'control',
      msg: {
        kind: 'SearchScrollback', request_id: cmd.requestId,
        query: cmd.query, names: cmd.names, limit: cmd.limit,
      },
    })
  } else if (cmd.cmd === 'listRecoveryEvents') {
    conn.send({ type: 'control', msg: { kind: 'ListRecoveryEvents', limit: cmd.limit } })
  } else if (cmd.cmd === 'clearRecoveryEvents') {
    conn.send({ type: 'control', msg: { kind: 'ClearRecoveryEvents' } })
  } else if (cmd.cmd === 'listClosed') {
    conn.send({ type: 'control', msg: { kind: 'ListClosed' } })
  } else if (cmd.cmd === 'reopenClosed') {
    conn.send({ type: 'control', msg: { kind: 'ReopenClosed', id: cmd.id, name: cmd.name } })
  } else if (cmd.cmd === 'forgetClosed') {
    conn.send({ type: 'control', msg: { kind: 'ForgetClosed', id: cmd.id } })
  } else if (cmd.cmd === 'suspend') {
    conn.send({ type: 'control', msg: { kind: 'Suspend', name: cmd.name } })
  } else if (cmd.cmd === 'resume') {
    conn.send({ type: 'control', msg: { kind: 'Resume', name: cmd.name } })
  } else if (cmd.cmd === 'setProtected') {
    conn.send({ type: 'control', msg: { kind: 'SetProtected', name: cmd.name, protected: cmd.protected } })
  } else if (cmd.cmd === 'setPaneMemoryLimit') {
    conn.send({ type: 'control', msg: { kind: 'SetPaneMemoryLimit', name: cmd.name, mb: cmd.mb } })
    conn.send({ type: 'control', msg: { kind: 'ListSessionsDetailed' } })
  } else if (cmd.cmd === 'resolvePause') {
    conn.send({ type: 'control', msg: { kind: 'ResolvePause', name: cmd.name, action: cmd.action, since: cmd.since } })
    conn.send({ type: 'control', msg: { kind: 'ListSessionsDetailed' } })
  } else if (cmd.cmd === 'focus') {
    conn.send({ type: 'control', msg: { kind: 'Focus', name: cmd.name } })
  } else if (cmd.cmd === 'getMemoryBudget') {
    conn.send({ type: 'control', msg: { kind: 'GetMemoryBudget' } })
  } else if (cmd.cmd === 'setMemoryBudget') {
    conn.send({ type: 'control', msg: { kind: 'SetMemoryBudget', mb: cmd.mb } })
  } else if (cmd.cmd === 'getCapabilities') {
    conn.send({ type: 'control', msg: { kind: 'GetCapabilities' } })
  } else if (cmd.cmd === 'getMemoryDetails') {
    conn.send({ type: 'control', msg: { kind: 'GetMemoryDetails' } })
  } else if (cmd.cmd === 'getTasks') {
    conn.send({ type: 'control', msg: { kind: 'GetTasks', request_id: cmd.requestId, open: cmd.open, history: cmd.history } })
  } else if (cmd.cmd === 'taskAction') {
    conn.send({ type: 'control', msg: { kind: 'TaskAction', request_id: cmd.requestId, ...cmd.request } })
  } else if (cmd.cmd === 'snapshot') {
    conn.send({ type: 'control', msg: { kind: 'Snapshot' } })
  } else if (cmd.cmd === 'getUsage') {
    conn.send({ type: 'control', msg: { kind: cmd.refresh ? 'RefreshUsage' : 'GetUsage' } })
  }
}
