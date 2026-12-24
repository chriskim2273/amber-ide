import { useEffect, useState } from 'react'
import type { MemoryGuardEvent, PauseAction, PauseInfo } from '../shared/proto'
import { Icon } from './Icon'
import { formatGb, noticeText, pauseText } from './memoryGuard'

/** How long to wait for the pane to change before a click may be repeated. */
const RETRY_MS = 5_000

/** Covers a pane that is paused because the machine is low on memory. */
export function PausedOverlay({ info, onResolve }: {
  info: PauseInfo
  onResolve: (action: PauseAction, since: number) => void
}): JSX.Element {
  const [sent, setSent] = useState(false)
  useEffect(() => {
    if (!sent) return
    const timer = setTimeout(() => setSent(false), RETRY_MS)
    return () => clearTimeout(timer)
  }, [sent])
  const text = pauseText(info)
  const action = (label: string, value: PauseAction): JSX.Element =>
    <button type="button" disabled={sent} onClick={() => { setSent(true); onResolve(value, info.since) }}>{label}</button>
  return (
    <div className="paused-overlay" role="group" aria-label={text.title}>
      <div className="paused-overlay-title" role="alert"><Icon name="pause" size={16} /> {text.title}</div>
      <div>{text.detail}</div>
      {text.job && <div>{text.job}</div>}
      <div className="paused-overlay-actions">
        {action('Continue', 'continue')}
        {info.biggest && action('Stop biggest job', 'stop-biggest-job')}
        {info.can_freeze && action('Freeze', 'freeze')}
      </div>
      {info.auto_resume && <div className="paused-overlay-hint">It resumes by itself when memory recovers.</div>}
    </div>
  )
}

/** Lies over a pane, so that the terminal keeps its size. */
export function GuardNotice({ event, kind, runState, onRaise, onDismiss }: {
  event: MemoryGuardEvent
  kind: string
  runState?: string | undefined
  onRaise?: ((mb: number) => void) | undefined
  onDismiss: () => void
}): JSX.Element | null {
  const text = noticeText(event, kind, runState)
  if (!text) return null
  const { raiseToMb } = text
  return (
    <div className="guard-notice" role="status">
      <div className="guard-notice-text"><strong>{text.title}</strong> {text.body}</div>
      <div className="guard-notice-actions">
        {raiseToMb !== null && onRaise &&
          <button type="button" className="btn btn-accent" onClick={() => onRaise(raiseToMb)}>
            {`Raise limit to ${formatGb(raiseToMb * 1024)}`}
          </button>}
        <button type="button" className="btn" onClick={onDismiss}>Dismiss</button>
      </div>
    </div>
  )
}
