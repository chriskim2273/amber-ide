import { Icon } from './Icon'
import { isAgentKind } from './store'
import type { ClosedEditor } from '../shared/layoutFile'

export interface ClosedHistorySession {
  id: string
  closed_at: number
  name: string
  cwd: string
  kind: string
  title?: string
  resumable: boolean
}

function sessionOutcome(kind: string, resumable: boolean): string {
  if (!isAgentKind(kind)) {
    return 'Opens a new shell in the same folder. The previous process and its scrollback stay closed.'
  }
  if (resumable) {
    return 'Resumes the recorded conversation when the agent still has it. Scrollback stays closed.'
  }
  return 'Starts a fresh conversation in the same folder. Scrollback stays closed.'
}

const EDITOR_OUTCOME = 'Opens the file from disk. Unsaved draft text stays closed.'

function whenClosed(ms: number): string {
  const date = new Date(ms)
  return Number.isNaN(date.getTime()) ? '' : date.toLocaleString()
}

export function ClosedHistory({
  sessions, editors, loading, error, destination, readOnly, onStopChecking, onClose, onReopenSession, onForgetSession, onReopenEditor, onForgetEditor,
}: {
  sessions: ClosedHistorySession[]
  editors: ClosedEditor[]
  loading: boolean
  destination?: string
  readOnly?: boolean
  onStopChecking?: (() => void) | undefined
  error: string | null
  onClose: () => void
  onReopenSession: (id: string) => void
  onForgetSession: (id: string) => void
  onReopenEditor: (id: string) => void
  onForgetEditor: (id: string) => void
}): JSX.Element {
  const empty = sessions.length === 0 && editors.length === 0
  return (
    <div className="help-overlay" onClick={onClose}>
      <div className="help-card dialog-card sessions-card resource-card" role="dialog" aria-modal="true" aria-label="Closed panes"
        onClick={(event) => event.stopPropagation()}>
        <div className="help-head">
          <span className="help-title">Closed panes</span>
          <button className="icon-btn" aria-label="close" title="close" onClick={onClose}><Icon name="close" /></button>
        </div>
        <div className="dialog-body">
          <p className="dialog-text">
            Reopen a session you closed{destination ? ' in ' + destination : ''}.
            {editors.length > 0 && ' Editors reopen from disk.'}
            Browser tabs keep their own address recovery.
          </p>
          {loading && <p className="dialog-text">Loading closed panes…</p>}
          {readOnly && <p role="status">Reconnect to change closed sessions.</p>}
          {onStopChecking && <button className="btn" onClick={onStopChecking}>Outcome unknown. Stop checking</button>}
          {error && <p className="dialog-text">{error}</p>}
          {empty && !loading && <div className="session-empty">No closed panes.</div>}
          {sessions.length > 0 && (
            <ul className="session-list">
              {sessions.map((row) => (
                <li key={row.id} className="session-row resource-row">
                  <span className="session-main">
                    <span className="session-name">{row.title || row.cwd}</span>
                    <span className="session-sub">
                      {row.kind} · {row.cwd} · {whenClosed(row.closed_at * 1000)}
                    </span>
                    <span className="session-sub">{sessionOutcome(row.kind, row.resumable)}</span>
                  </span>
                  <span className="resource-actions">
                    <button className="btn btn-ghost" disabled={readOnly || loading} onClick={() => onReopenSession(row.id)}>Reopen</button>
                    <button className="btn btn-ghost" disabled={readOnly || loading} onClick={() => onForgetSession(row.id)}>Forget</button>
                  </span>
                </li>
              ))}
            </ul>
          )}
          {editors.length > 0 && (
            <ul className="session-list">
              {editors.map((row) => (
                <li key={row.id} className="session-row resource-row">
                  <span className="session-main">
                    <span className="session-name">{row.title || row.path}</span>
                    <span className="session-sub">editor · {row.path} · {whenClosed(row.closedAt)}</span>
                    <span className="session-sub">{EDITOR_OUTCOME}</span>
                  </span>
                  <span className="resource-actions">
                    <button className="btn btn-ghost" onClick={() => onReopenEditor(row.id)}>Reopen</button>
                    <button className="btn btn-ghost" onClick={() => onForgetEditor(row.id)}>Forget</button>
                  </span>
                </li>
              ))}
            </ul>
          )}
        </div>
      </div>
    </div>
  )
}
