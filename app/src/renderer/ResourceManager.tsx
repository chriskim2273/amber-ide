import { Icon } from './Icon'
import { fmtMem } from './SplitView'
import type { ResourceRow } from './resourceManager'
import { tabPeerNames } from './resourceManager'

export function ResourceManager({ rows, readOnly, onClose, onFreeze, onUnfreeze, onProtect, onUnprotect, onKill, onFreezeTab, onUnfreezeTab }: {
  rows: ResourceRow[]
  readOnly?: boolean
  onClose: () => void
  onFreeze: (name: string) => void
  onUnfreeze: (name: string) => void
  onProtect?: (name: string) => void
  onUnprotect?: (name: string) => void
  onKill: (names: string[]) => void
  onFreezeTab: (names: string[]) => void
  onUnfreezeTab: (names: string[]) => void
}): JSX.Element {
  const rssKb = rows.reduce((sum, row) => sum + (row.rssKb ?? 0), 0)
  const frozen = rows.filter((row) => row.frozen || row.runState === 'suspended').length
  return (
    <div className="help-overlay" onClick={onClose}>
      <div className="help-card dialog-card sessions-card resource-card" role="dialog" aria-modal="true" aria-label="Resource manager"
        onClick={(event) => event.stopPropagation()}>
        <div className="help-head">
          <span className="help-title">Resource manager ({rows.length})</span>
          <button className="icon-btn" aria-label="close" title="close" onClick={onClose}><Icon name="close" /></button>
        </div>
        <div className="dialog-body">
          <p className="dialog-text">
            Live sessions on this machine, heaviest first. Freeze parks an agent and blocks a shell.
            Kill ends the pty. Tab actions cover every daemon session in that tab.
          </p>
          <div className="activity-summary" aria-label="resource summary">
            <span><strong>{rows.length}</strong> sessions</span>
            <span><strong>{rows.some(row => row.rssKb !== null) ? fmtMem(rssKb) : 'Unmeasured'}</strong> resident</span>
            <span><strong>{frozen}</strong> frozen</span>
          </div>
          {rows.length === 0 && <div className="session-empty">No sessions.</div>}
          <ul className="session-list">
            {rows.map((row) => {
              const peers = tabPeerNames(rows, row.name)
              const userFrozenOf = (name: string): boolean => {
                const item = rows.find((candidate) => candidate.name === name)
                return !!item && (item.frozen || item.runState === 'suspended')
              }
              const tabFrozen = peers.length > 0 && peers.every(userFrozenOf)
              const userFrozen = userFrozenOf(row.name)
              return (
                <li key={row.name} className="session-row resource-row">
                  <span className="session-slot">{row.slot ? `#${row.slot}` : '—'}</span>
                  <span className="session-main">
                    <span className="session-name">
                      {row.title}
                      {!row.alive && <span className="session-tag dead"> exited</span>}
                    </span>
                    <span className="session-sub">
                      {row.kind} · {row.stateLabel}
                      {row.ws !== null ? ` · ws ${row.ws} tab ${row.tab}` : ''}
                      {' · '}{row.cwd}
                      {row.protected && <span className="session-tag protected"> protected</span>}
                    </span>
                  </span>
                  <span className="resource-mem">{row.rssKb === null ? '—' : fmtMem(row.rssKb)}</span>
                  <span className="resource-actions">
                    {row.alive && (userFrozen
                      ? <button disabled={readOnly} className="btn btn-ghost" onClick={() => onUnfreeze(row.name)}>Unfreeze</button>
                      : <button disabled={readOnly} className="btn btn-ghost" onClick={() => onFreeze(row.name)}>Freeze</button>)}
                    {row.alive && onProtect && onUnprotect && (row.protected
                      ? <button disabled={readOnly} className="btn btn-ghost" title="Allow automatic suspension again" onClick={() => onUnprotect(row.name)}>Unprotect</button>
                      : <button disabled={readOnly} className="btn btn-ghost" title="Never park this session automatically" onClick={() => onProtect(row.name)}>Protect</button>)}
                    {row.ws !== null && peers.length > 0 && (tabFrozen
                      ? <button disabled={readOnly} className="btn btn-ghost" onClick={() => onUnfreezeTab(peers)}>Unfreeze tab</button>
                      : <button disabled={readOnly} className="btn btn-ghost" onClick={() => onFreezeTab(peers)}>Freeze tab</button>)}
                    <button disabled={readOnly} className="btn btn-ghost" onClick={() => onKill([row.name])}>Kill</button>
                  </span>
                </li>
              )
            })}
          </ul>
        </div>
      </div>
    </div>
  )
}
