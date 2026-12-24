import { useState } from 'react'
import { parseBudgetInput } from '../shared/budget'
import { Icon } from './Icon'
import { formatGb } from './memoryGuard'

export function MemoryLimitDialog({ title, usedKb, limitKb, custom, saving, error, readOnly, onSubmit, onClose }: {
  title: string
  /** What the pane holds now, when known. */
  usedKb: number | undefined
  limitKb: number
  custom: boolean
  saving: boolean
  /** Why the daemon refused the last size. */
  error: string | null
  readOnly: boolean
  /** MiB, or null for the default. */
  onSubmit: (mb: number | null) => void
  onClose: () => void
}): JSX.Element {
  const [text, setText] = useState('')
  const [unreadable, setUnreadable] = useState(false)
  const submit = (): void => {
    const size = parseBudgetInput(text)
    const valid = size?.kind === 'mib' && size.mb > 0
    setUnreadable(!valid)
    if (valid) onSubmit(size.mb)
  }
  const problem = unreadable ? 'Enter a size such as 6G or 900M.' : error
  const blocked = readOnly || saving
  return (
    <div className="help-overlay" onClick={onClose}>
      <div className="help-card dialog-card" role="dialog" aria-modal="true" aria-label="Memory limit"
        onClick={(e) => e.stopPropagation()}>
        <div className="help-head">
          <span className="help-title">Memory limit</span>
          <button type="button" className="icon-btn" aria-label="close" title="close" onClick={onClose}><Icon name="close" /></button>
        </div>
        <div className="dialog-body">
          <p className="dialog-text" style={{ overflowWrap: 'anywhere' }}>{title}</p>
          <p className="dialog-text">
            {usedKb === undefined ? '' : `Uses ${formatGb(usedKb)} now. `}
            {limitKb > 0 ? `Limit: ${formatGb(limitKb)} (${custom ? 'set by you' : 'default'})` : 'No limit is in force.'}
          </p>
          <p className="dialog-text">When the pane reaches its limit, one job in it is stopped. Other panes and apps are not affected.</p>
          <div className="dialog-actions">
            <input className="router-input" data-initial-focus aria-label="New limit" placeholder="6G" value={text}
              onChange={(e) => { setText(e.target.value); setUnreadable(false) }}
              onKeyDown={(e) => { if (e.key === 'Enter' && !blocked) submit() }} />
            <button type="button" className="btn btn-accent" style={{ whiteSpace: 'nowrap' }} disabled={blocked} onClick={submit}>Set limit</button>
            <button type="button" className="btn" style={{ whiteSpace: 'nowrap' }} disabled={blocked || !custom} onClick={() => onSubmit(null)}>Use default</button>
          </div>
          {problem && <p className="dialog-text dialog-error" role="alert">{problem}</p>}
          {saving && <p className="dialog-text" role="status">Setting the limit…</p>}
        </div>
      </div>
    </div>
  )
}
