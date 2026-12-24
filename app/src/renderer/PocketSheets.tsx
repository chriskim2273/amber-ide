import { useState } from 'react'
import type { CommandCenterItem } from './commandCenter'
import { isAgentKind } from './store'
import { DAEMON_PANE_KIND_OPTIONS, type DaemonPaneKind } from './uiModel'
import type { PauseAction } from '../shared/proto'
import { formatGb, pauseText } from './memoryGuard'
import { HostFolder, validHostFolder } from './HostFolder'
import './PocketSheets.css'

export type PocketSessionKind = DaemonPaneKind

export function SheetFrame({ label, describedBy, onDismiss, children }: {
  label: string
  describedBy?: string
  onDismiss: () => void
  children: React.ReactNode
}): JSX.Element {
  return (
    <div className="pocket-sheet-overlay" onClick={onDismiss}>
      <section className="pocket-sheet" role="dialog" aria-modal="true" aria-label={label} aria-describedby={describedBy}
        onClick={(event) => event.stopPropagation()}>
        <div className="pocket-sheet-grip" aria-hidden="true" />
        {children}
      </section>
    </div>
  )
}

export function PocketSessionSheet({
  item,
  title,
  parked,
  readOnly,
  onOpen,
  onTogglePark,
  onEdit, onProtect, isProtected, focus,
  onResolvePause, onMemoryLimit,
  onCopyCwd,
  onShowMosaic,
  onCloseSession,
  onDismiss,
}: {
  item: CommandCenterItem
  title: string
  parked: boolean
  readOnly?: boolean
  onOpen: () => void
  onTogglePark: () => void
  onEdit?: () => void
  onProtect?: () => void
  isProtected?: boolean
  onResolvePause?: (action: PauseAction, since: number) => void
  onMemoryLimit?: () => void
  focus?: {
    onFind: () => void
    onPaste: () => void
    onReview: () => string
    readerMode: boolean
    toggleReader: () => void
    size: number
    changeSize: (delta: number) => void
    paused: boolean
  }
  onCopyCwd: () => void
  onShowMosaic: () => void
  onCloseSession: () => void
  onDismiss: () => void
}): JSX.Element {
  const [excerpt, setExcerpt] = useState<string>()
  const pause = item.pane.paused
  const canTogglePark = !pause && isAgentKind(item.pane.kind)
    && (parked || (item.pane.runState !== 'shell-fallback' && item.pane.runState !== 'suspend-failed'))
  return (
    <SheetFrame label={`Actions for ${title}`} onDismiss={onDismiss}>
      <header className="pocket-sheet-head">
        <span>
          <strong>{title}</strong>
          <small>Workspace {item.ws} · Tab {item.tab}</small>
        </span>
        <button type="button" onClick={onDismiss} aria-label="Close actions">Close</button>
      </header>
      <div className="pocket-detail">
        {item.pane.slot ? '#' + item.pane.slot + ' · ' : ''}{item.stateLabel}
        {item.pane.branch && <code>{item.pane.branch}</code>}
        <code>{item.pane.cwd}</code>
      </div>
      <div className="pocket-sheet-actions">
        {pause && onResolvePause && <>
          <button type="button" disabled={readOnly} onClick={() => onResolvePause('continue', pause.since)}>
            <strong>Continue</strong><span>{pauseText(pause).detail}</span>
          </button>
          {pause.biggest && <button type="button" disabled={readOnly} onClick={() => onResolvePause('stop-biggest-job', pause.since)}>
            <strong>Stop biggest job</strong><span>{pause.biggest.label}, {formatGb(pause.biggest.rss_kb)}</span>
          </button>}
          {pause.can_freeze && <button type="button" disabled={readOnly} onClick={() => onResolvePause('freeze', pause.since)}>
            <strong>Freeze</strong><span>Free agent memory now</span>
          </button>}
        </>}
        {focus ? <>
          <button type="button" disabled={readOnly || focus.paused} onClick={focus.onPaste}>
            <strong>Paste</strong><span>Send clipboard contents to this terminal</span>
          </button>
          <button type="button" onClick={focus.onFind}><strong>Find in terminal</strong></button>
          <button type="button" aria-expanded={excerpt !== undefined} onClick={() =>
            setExcerpt(excerpt === undefined ? focus.onReview() : undefined)}>
            <strong>Review and copy text</strong><span>Selection or up to 100 lines around the visible screen</span>
          </button>
          {excerpt !== undefined && <textarea readOnly autoFocus rows={6} aria-label="Terminal excerpt"
            onFocus={(e) => e.target.select()} value={excerpt} placeholder="No text on screen" />}
          <div className="pocket-size">
            <strong>Text size</strong>
            <button type="button" aria-label="Smaller text" onClick={() => focus.changeSize(-1)}>−</button>
            <button type="button" aria-label={'Reset text size, currently ' + focus.size + 'px'} onClick={() => focus.changeSize(0)}>{focus.size}px</button>
            <button type="button" aria-label="Larger text" onClick={() => focus.changeSize(1)}>+</button>
          </div>
          <button type="button" aria-pressed={focus.readerMode} onClick={focus.toggleReader}>
            <strong>Screen reader mode</strong><span>{focus.readerMode ? 'On' : 'Off'} · Focused terminal only</span>
          </button>
        </> : <button type="button" onClick={onOpen}>
          <strong>Open terminal</strong>
          <span>{item.stateLabel}</span>
        </button>}
        {onEdit && <button type="button" disabled={readOnly} onClick={onEdit}><strong>Edit title</strong></button>}
        {onProtect && <button type="button" disabled={readOnly} onClick={onProtect}>
          <strong>{isProtected ? 'Unprotect' : 'Protect'}</strong>
          <span>{isProtected ? 'Allow automatic parking under pressure' : 'Skip automatic parking under pressure. Manual close still works.'}</span>
        </button>}
        {onMemoryLimit && <button type="button" disabled={readOnly} onClick={onMemoryLimit}>
          <strong>Memory limit…</strong>
        </button>}
        {canTogglePark && (
          <button type="button" disabled={readOnly} onClick={onTogglePark}>
            <strong>{parked ? 'Resume session' : 'Freeze session'}</strong>
            <span>{parked ? 'Continue the same conversation' : 'Free agent memory now'}</span>
          </button>
        )}
        <button type="button" onClick={onCopyCwd}>
          <strong>Copy working directory</strong>
        </button>
        <button type="button" onClick={onShowMosaic}>
          <strong>Show in Mosaic</strong>
          <span>Workspace {item.ws}, tab {item.tab}</span>
        </button>
        <button type="button" className="danger" disabled={readOnly} onClick={onCloseSession}>
          <strong>Close session</strong>
          <span>Kills the process after confirmation</span>
        </button>
      </div>
    </SheetFrame>
  )
}

export function PocketNewSessionSheet({
  defaultKind,
  cwd,
  destination, destinations, folders, pending, uncertain, readOnly,
  onChooseCwd, onStopChecking,
  onCreate,
  onDismiss,
}: {
  defaultKind: PocketSessionKind
  cwd: string
  destination: string
  onStopChecking?: () => void
  onChooseCwd: () => void
  destinations?: { value: string; label: string }[]
  folders?: string[]
  pending?: boolean
  uncertain?: boolean
  readOnly?: boolean
  onCreate: (kind: PocketSessionKind, path: string, destination: string) => void
  onDismiss: () => void
}): JSX.Element {
  const [selected, setSelected] = useState<PocketSessionKind>(defaultKind)
  const [folder, setFolder] = useState(cwd)
  const [where, setWhere] = useState(destination)
  const path = folders ? folder : cwd
  const unavailable = destinations && !destinations.some(option => option.value === where)
  const selectedOption = DAEMON_PANE_KIND_OPTIONS.find((option) => option.kind === selected)!
  return (
    <SheetFrame label="Create session" onDismiss={onDismiss}>
      <header className="pocket-sheet-head">
        <span>
          <strong>New session</strong>
          {!destinations && <small>{destination}</small>}
        </span>
        <button type="button" onClick={onDismiss} aria-label="Close new session">Close</button>
      </header>
      <form onSubmit={(event) => {
        event.preventDefault()
        if (!readOnly && !pending && !unavailable && validHostFolder(path)) onCreate(selected, path, where)
      }}>
        <fieldset disabled={pending} className="pocket-kind-grid">
          <legend>Session kind</legend>
          {DAEMON_PANE_KIND_OPTIONS.map((kind) => (
            <label key={kind.kind}>
              <input type="radio" name="pocket-kind" value={kind.kind}
                checked={selected === kind.kind} onChange={() => setSelected(kind.kind)} />
              <span>{kind.label}</span>
            </label>
          ))}
        </fieldset>
        <p className="pocket-kind-detail">{selectedOption.detail}</p>
        <fieldset disabled={pending} className="pocket-destination">
          {destinations && <label>Destination tab
            <select value={where} onChange={(e) => setWhere(e.target.value)}>
              {unavailable && <option value={where} disabled>Tab removed. Choose another.</option>}
              {destinations.map(option => <option key={option.value} value={option.value}>{option.label}</option>)}
            </select>
          </label>}
          {folders ? <HostFolder value={folder} folders={folders} onChange={setFolder} /> :
          <button type="button" className="pocket-cwd-choice" onClick={onChooseCwd}>
            <span>Working directory</span>
            <code>{cwd}</code>
          </button>}
        </fieldset>
        {readOnly && <p role="status">Reconnect before creating a session.</p>}
        {uncertain && <p role="status">Still checking. Close this sheet and search Sessions before trying again.</p>}
        {uncertain && <button type="button" className="btn" onClick={onStopChecking}>Stop checking</button>}
        <button type="submit" className="pocket-create"
          disabled={readOnly || pending || unavailable || !validHostFolder(path)}>
          {pending ? 'Waiting for confirmation…' : 'Create ' + selectedOption.label}
        </button>
      </form>
    </SheetFrame>
  )
}
