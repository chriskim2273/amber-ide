import { useEffect, useRef } from 'react'
import { isRepeatActivationKey } from './resourceManager'
import type { Question } from './taskManager'

export function TaskQuestion({ question, readOnly, onConfirm, onFreeze, onCancel }: {
  question: Question
  readOnly: boolean
  onConfirm: () => void
  onFreeze: () => void
  onCancel: () => void
}): JSX.Element {
  const cancel = useRef<HTMLButtonElement>(null)
  const answered = useRef(false)
  const once = (run: () => void) => (): void => {
    if (answered.current) return
    answered.current = true
    run()
  }
  useEffect(() => { cancel.current?.focus() }, [])
  return (
    <div className="help-overlay" onClick={onCancel}>
      <div className="help-card dialog-card" role="dialog" aria-modal="true" aria-label={question.title} aria-describedby="task-question-text"
        // The Enter that chose the menu item may still be held down.
        onKeyDown={(event) => { if (isRepeatActivationKey(event)) event.preventDefault() }}
        onClick={(event) => event.stopPropagation()}>
        <div className="help-head"><span className="help-title">{question.title}</span></div>
        <div className="dialog-body">
          <p className="dialog-text" id="task-question-text" style={{ overflowWrap: 'anywhere' }}>{question.text}</p>
          <div className="dialog-actions">
            <button ref={cancel} type="button" className="btn btn-ghost" data-initial-focus data-dismiss onClick={onCancel}>Cancel</button>
            {question.offerFreeze && <button type="button" className="btn" disabled={readOnly} onClick={once(onFreeze)}>Freeze instead</button>}
            <button type="button" className="btn danger-btn" disabled={readOnly} onClick={once(onConfirm)}>{question.confirm}</button>
          </div>
        </div>
      </div>
    </div>
  )
}
