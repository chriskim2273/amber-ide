import { useEffect, useRef, type KeyboardEvent } from 'react'
import { SheetFrame } from './PocketSheets'
import { isRepeatActivationKey } from './resourceManager'
import type { Question } from './taskManager'

export function TaskQuestion({ question, sheet, readOnly, onConfirm, onFreeze, onCancel }: {
  question: Question
  /** From the bottom edge, as on a phone. */
  sheet: boolean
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
  const swallowRepeat = (event: KeyboardEvent): void => {
    // The Enter that chose the menu item may still be held down.
    if (isRepeatActivationKey(event)) event.preventDefault()
  }
  const content = <>
    <p className="dialog-text" id="task-question-text" style={{ overflowWrap: 'anywhere' }}>{question.text}</p>
    <div className="dialog-actions">
      <button ref={cancel} type="button" className="btn btn-ghost" data-initial-focus data-dismiss onClick={onCancel}>Cancel</button>
      {question.offerFreeze && <button type="button" className="btn" disabled={readOnly} onClick={once(onFreeze)}>Freeze instead</button>}
      <button type="button" className="btn danger-btn" disabled={readOnly} onClick={once(onConfirm)}>{question.confirm}</button>
    </div>
  </>
  if (sheet) {
    return (
      <SheetFrame label={question.title} describedBy="task-question-text" onDismiss={onCancel}>
        <header className="pocket-sheet-head"><span><strong>{question.title}</strong></span></header>
        <div className="task-question" onKeyDown={swallowRepeat}>{content}</div>
      </SheetFrame>
    )
  }
  return (
    <div className="help-overlay" onClick={onCancel}>
      <div className="help-card dialog-card task-question" role="dialog" aria-modal="true" aria-label={question.title} aria-describedby="task-question-text"
        onKeyDown={swallowRepeat} onClick={(event) => event.stopPropagation()}>
        <div className="help-head"><span className="help-title">{question.title}</span></div>
        <div className="dialog-body">{content}</div>
      </div>
    </div>
  )
}
