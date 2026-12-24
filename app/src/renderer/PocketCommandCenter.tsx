import { useEffect, useRef, useState } from 'react'
import { piChatAvailable } from './store'
import { pocketRows } from './commandCenter'
import type { CommandCenterItem, CommandCenterModel } from './commandCenter'
import type { ProviderUsage } from '../shared/proto'
import { normalizeFriendlyTitle } from '../shared/layoutFile'
import { remaining, tightest } from '../shared/usageView'
import { shortCwd } from './tabView'
import './PocketCommandCenter.css'

export interface PocketWorkspaceOption {
  ws: number
  label: string
}

export interface PocketCommandCenterProps {
  active?: boolean
  result?: { message: string; item: CommandCenterItem; dismiss: () => void } | undefined
  onHistory?: () => void
  onTasks?: () => void
  onHelp?: () => void
  offlineSince?: number | undefined
  model: CommandCenterModel
  loading: boolean
  machineName: string
  connected: boolean
  upstreamLost?: boolean
  workspaceOptions: PocketWorkspaceOption[]
  activeWorkspace: number | null
  workspaceLabels: Record<number, string>
  tabLabels: Record<string, string>
  titles: Record<string, string>
  home: string
  /** Agent plan quota, as the daemon last reported it. May be empty. */
  usage: ProviderUsage[]
  onWorkspace: (workspace: number | null) => void
  onOpen: (item: CommandCenterItem) => void
  onOpenChat: (item: CommandCenterItem) => void
  onActions: (item: CommandCenterItem) => void
  onMosaic: () => void
  onDesktop: () => void
  onNew: () => void
}

export function pocketSessionTitle(item: CommandCenterItem, titles: Record<string, string>, home: string): string {
  const friendly = normalizeFriendlyTitle(item.pane.title)
  if (friendly) return friendly
  const live = titles[item.pane.name]?.trim()
  if (live) return live
  const cwd = shortCwd(item.pane.cwd, home)
  const leaf = cwd.split('/').filter(Boolean).at(-1)
  if (leaf && leaf !== '~') return leaf
  return item.pane.kind.length > 0
    ? item.pane.kind[0]!.toUpperCase() + item.pane.kind.slice(1)
    : 'Session'
}

export interface PocketSessionIdentity {
  project: string
  branch?: string | undefined
  kind: string
}

/**
 * The line that answers "which session is this?" without opening it.
 *
 * A live OSC title cannot do this job: it exists only once a pane is attached
 * and rendering, and Pocket does not attach a session until it is opened —
 * which is exactly why sessions had to be opened to be recognised. Project,
 * branch and kind are all known from the daemon's session list alone.
 */
export function pocketSessionIdentity(item: CommandCenterItem, home: string): PocketSessionIdentity {
  const cwd = shortCwd(item.pane.cwd, home)
  const leaf = cwd.split('/').filter(Boolean).at(-1)
  const branch = item.pane.branch?.trim()
  return {
    project: leaf && leaf !== '~' ? leaf : '~',
    branch: branch && branch.length > 0 ? branch : undefined,
    kind: item.pane.kind,
  }
}

/**
 * The badge text, with the kind the row already shows in its chip stripped.
 *
 * `commandCenterModel` labels states for every surface, so it spells the kind
 * out ("Pi working"). Beside a `pi` chip that spends the badge's width saying
 * the same word twice and then truncates the half that carries the meaning.
 */
export function pocketBadgeLabel(item: CommandCenterItem): string {
  const kind = item.pane.kind
  if (kind.length === 0) return item.stateLabel
  const prefix = `${kind[0]!.toUpperCase()}${kind.slice(1)} `
  if (!item.stateLabel.startsWith(prefix)) return item.stateLabel
  const rest = item.stateLabel.slice(prefix.length).trim()
  return rest.length > 0 ? rest : item.stateLabel
}

export function PocketNav({ disabled, active, onSessions, onMosaic, onDesktop, onNew }: {
  active: 'sessions' | 'mosaic'
  disabled?: boolean
  onSessions: () => void
  onMosaic: () => void
  onDesktop: () => void
  onNew: () => void
}): JSX.Element {
  return (
    <nav className="pocket-nav" aria-label="Pocket navigation">
      <button type="button" className={active === 'sessions' ? 'active' : ''}
        aria-current={active === 'sessions' ? 'page' : undefined} onClick={onSessions}>
        <span className="pocket-nav-mark sessions" aria-hidden="true" />
        <span>Sessions</span>
      </button>
      <button type="button" className={active === 'mosaic' ? 'active' : ''}
        aria-current={active === 'mosaic' ? 'page' : undefined} onClick={onMosaic}>
        <span className="pocket-nav-mark mosaic" aria-hidden="true" />
        <span>Mosaic</span>
      </button>
      <button type="button" aria-label="Full desktop view"
        title="Show the original full desktop interface" onClick={onDesktop}>
        <span className="pocket-nav-mark desktop" aria-hidden="true" />
        <span>Desktop</span>
      </button>
      <button type="button" disabled={disabled} onClick={onNew}>
        <span className="pocket-nav-mark new" aria-hidden="true" />
        <span>New</span>
      </button>
    </nav>
  )
}

/**
 * "claude 85% left" — the tightest LIVE gauge across providers, or null when no
 * provider reports one. Null hides the row rather than showing a dead label.
 */
export function usageLine(rows: ProviderUsage[]): string | null {
  const best = tightest(rows)
  return best ? `${best.row.provider} ${Math.round(remaining(best.gauge))}% left` : null
}

export function PocketFocusHeader({
  title,
  machineName,
  stateLabel,
  piView,
  onBack,
  backTo = 'Sessions',
  onActions,
  onPiView,
}: {
  title: string
  machineName: string
  stateLabel: string
  piView?: 'terminal' | 'gui'
  backTo?: 'Sessions' | 'Mosaic'
  onBack: () => void
  onActions: () => void
  onPiView?: (view: 'terminal' | 'gui') => void
}): JSX.Element {
  return (
    <header role="group" aria-label="Focused session" className="pocket-focus-head">
      <button type="button" className="pocket-focus-back" aria-label={`Back to ${backTo}`} onClick={onBack}>
        <span className="pocket-back-mark" aria-hidden="true" />
        <span>Back</span>
      </button>
      <span className="pocket-focus-copy">
        <strong>{title}</strong>
        <span role="status" title={machineName}>{stateLabel.includes('Input paused') ? stateLabel : machineName + ' / ' + stateLabel}</span>
      </span>
      {piView && onPiView && <div className="pocket-focus-views" role="group" aria-label="Pi view">
        <button type="button" className="pocket-focus-view-toggle"
          aria-label="Show Pi chat" aria-pressed={piView === 'gui'}
          onClick={() => onPiView('gui')}>Chat</button>
        <button type="button" className="pocket-focus-view-toggle"
          aria-label="Show Pi terminal" aria-pressed={piView === 'terminal'}
          onClick={() => onPiView('terminal')}>Terminal</button>
      </div>}
      <button type="button" className="pocket-focus-actions" aria-label={`Actions for ${title}`} onClick={onActions}>
        <span className="pocket-more-mark" aria-hidden="true" />
      </button>
    </header>
  )
}

function highlight(text: string, words: string[]): React.ReactNode {
  const query = words.find(word => text.toLowerCase().includes(word))
  if (!query) return text
  const start = text.toLowerCase().indexOf(query)
  return <>{text.slice(0, start)}<mark>{text.slice(start, start + query.length)}</mark>{text.slice(start + query.length)}</>
}

export function PocketCommandCenter({
  model,
  active = true, result,
  onHistory, onTasks, onHelp, offlineSince,
  loading,
  machineName,
  connected,
  upstreamLost,
  workspaceOptions,
  activeWorkspace,
  workspaceLabels,
  tabLabels,
  titles,
  home,
  usage,
  onWorkspace,
  onOpen,
  onOpenChat,
  onActions,
  onMosaic,
  onDesktop,
  onNew,
}: PocketCommandCenterProps): JSX.Element {
  const [query, setQuery] = useState('')
  const [attentionOnly, setAttention] = useState(false)
  const scroller = useRef<HTMLDivElement>(null)
  const anchor = useRef<{ name?: string; offset: number; top: number; index: number } | null>(null)
  const { rows: all, urgent } = pocketRows(model)
  const words = query.trim().toLowerCase().split(/\s+/).filter(Boolean)
  const rows = (attentionOnly ? urgent : all).filter(item => {
    if (!words.length) return true
    const { pane, ws, tab } = item
    const text = [pane.name, pane.title, pocketSessionTitle(item, titles, home), pane.cwd, pane.branch,
      pane.kind, item.stateLabel, 'workspace ' + ws, 'tab ' + tab, workspaceLabels[ws],
      tabLabels[ws + ':' + tab], pane.runState, item.group].join(' ').toLowerCase()
    return words.every(word => /^#\d+$/.test(word) || (words.length === 1 && /^\d+$/.test(word))
      ? String(pane.slot) === word.replace(/^#/, '') : text.includes(word))
  })
  const names = new Map<string, number>()
  for (const row of all) {
    const title = pocketSessionTitle(row, titles, home)
    names.set(title, (names.get(title) ?? 0) + 1)
  }
  const remember = (item: CommandCenterItem): void => {
    const box = scroller.current
    if (!box?.querySelectorAll) return
    const index = rows.indexOf(item)
    const target = box.querySelectorAll<HTMLElement>('.pocket-session-open')[index]
    if (target) anchor.current = { name: item.pane.name, index, top: box.scrollTop,
      offset: target.getBoundingClientRect().top - box.getBoundingClientRect().top }
  }
  useEffect(() => {
    const saved = anchor.current
    const box = scroller.current
    if (!active || !saved || !box) return
    anchor.current = null
    const buttons = Array.from(box.querySelectorAll<HTMLElement>('.pocket-session-open'))
    const target = buttons.find(el => el.dataset.session === saved.name) ?? buttons[Math.min(saved.index, buttons.length - 1)]
    if (target) {
      box.scrollTop += target.getBoundingClientRect().top - box.getBoundingClientRect().top - saved.offset
      target.focus({ preventScroll: true })
    } else box.scrollTop = saved.top
  }, [active])
  const resetScroll = (): void => { if (scroller.current) scroller.current.scrollTop = 0 }
  const clear = (): void => { setQuery(''); setAttention(false); onWorkspace(null); resetScroll() }
  return (
    <main hidden={!active} className="pocket-command" aria-label="Amber Pocket sessions">
      <header className="pocket-machine">
        {onHelp ? <button className="pocket-guide" type="button" onClick={onHelp}
          aria-label="Terminal help and keyboard shortcuts">?</button> :
          <span className="pocket-machine-mark" aria-hidden="true">A</span>}
        <span className="pocket-machine-copy">
          <strong>{machineName}</strong>
          <span role="status" className={connected ? 'connected' : 'disconnected'}>
            <span className="pocket-state-dot" aria-hidden="true" />
            {connected ? 'Connected' : upstreamLost ? 'Service unavailable · last known' : 'Reconnecting'}
          </span>
        </span>
        {usageLine(usage) !== null && (
          <span className="pocket-machine-usage" aria-label="Agent plan usage">{usageLine(usage)}</span>
        )}
        {!loading && <span role="status" className="pocket-session-count">{rows.length === model.count ? '' : rows.length + ' / '}{model.count} session{model.count === 1 ? '' : 's'}</span>}
        {onTasks && <button type="button" className="pocket-history" onClick={onTasks} aria-label="Task manager">Tasks</button>}
        {onHistory && <button type="button" className="pocket-history" onClick={onHistory} aria-label="Closed panes">Closed</button>}
      </header>

      <div className="pocket-filter">
        <input type="search" value={query} autoComplete="off" spellCheck={false} autoCapitalize="none"
          aria-label="Find a session" placeholder="Find by title, branch or #"
          onChange={event => { setQuery(event.target.value); resetScroll() }} />
        {(urgent.length > 0 || attentionOnly) && <button type="button" className="pocket-urgent"
          aria-pressed={attentionOnly} onClick={() => { setAttention(!attentionOnly); resetScroll() }}>
          {attentionOnly ? 'All states' : urgent.length + (urgent.length === 1 ? ' needs you' : ' need you')}
        </button>}
      </div>
      <div className="pocket-workspaces" role="group" aria-label="Workspace filter">
        <button type="button" className={activeWorkspace === null ? 'active' : ''}
          aria-pressed={activeWorkspace === null} onClick={() => { onWorkspace(null); resetScroll() }}>All</button>
        {workspaceOptions.map((workspace) => (
          <button type="button" key={workspace.ws}
            className={activeWorkspace === workspace.ws ? 'active' : ''}
            aria-pressed={activeWorkspace === workspace.ws}
            onClick={() => { onWorkspace(workspace.ws); resetScroll() }}>{workspace.label}</button>
        ))}
      </div>

      <div ref={scroller} className="pocket-command-scroll">
        {!connected && offlineSince && !loading && <div className="pocket-alert">
          Showing the last list from before {new Date(offlineSince).toLocaleTimeString()}. Input is paused.
        </div>}
        {result && <div role="status" className="pocket-result">
          {result.message}
          <button type="button" onClick={() => { remember(result.item); onOpen(result.item); result.dismiss() }}>Open</button>
          <button type="button" onClick={result.dismiss} aria-label="Dismiss confirmation">×</button>
        </div>}
        {loading && (
          <section className="pocket-loading" role="status" aria-live="polite">
            <span className="pocket-loading-line wide" />
            <span className="pocket-loading-line" />
            <p>Connecting to Amber</p>
          </section>
        )}
        {!loading && model.alerts.map((alert) => (
          <div key={alert.id} className="pocket-alert" role="alert">
            <span className="pocket-alert-mark" aria-hidden="true">!</span>
            <span>{alert.text}</span>
          </div>
        ))}

        {!loading && (rows.length === 0 && (words.length > 0 || attentionOnly) ?
          <section className="pocket-empty">
            <h1>No matching sessions</h1>
            <button type="button" onClick={clear}>Clear filters</button>
          </section> : model.count === 0 ? (
          <section className="pocket-empty" aria-label="No sessions">
            <h1>No terminal sessions here</h1>
            <p>{workspaceOptions.length > 0 ? 'Create a session or choose another workspace.'
              : 'Start a session on ' + machineName + '. It stays available when you leave Amber.'}</p>
            {activeWorkspace !== null && <button type="button" onClick={clear}>Clear filters</button>}
            <button type="button" disabled={!connected} onClick={onNew}>Create session</button>
          </section>
        ) : (
              <div className="pocket-session-list">
                {rows.map((item) => {
                  const title = pocketSessionTitle(item, titles, home)
                  const identity = pocketSessionIdentity(item, home)
                  const label = (names.get(title) ?? 0) > 1
                    ? title + ' · ' + (item.pane.slot ? '#' + item.pane.slot : item.pane.name) : title
                  const hint = 'location-' + item.pane.name
                  return (
                    <article key={item.pane.name} className={`pocket-session pocket-session-${item.group}`}>
                      <button type="button" className="pocket-session-open"
                        data-session={item.pane.name} aria-labelledby={'open-' + hint + ' copy-' + hint}
                        aria-label={'Open ' + label} onClick={() => { remember(item); onOpen(item) }}>
                        <span id={'open-' + hint} hidden>Open</span>
                        <span className="pocket-session-copy" id={'copy-' + hint}>
                          <span className="pocket-session-title">
                            {item.pane.slot ? <code>#{item.pane.slot}</code> : null}{' '}
                            <strong>{highlight(title, words)}</strong>{' '}
                          </span>
                          {identity.branch && <bdi className="pocket-branch" title={identity.branch}>{highlight(identity.branch, words)}</bdi>}{' '}
                          <span className="pocket-session-ident">
                            <span className="pocket-ident-project">{highlight(identity.project, words)}</span>{' '}
                            <span className="pocket-ident-kind">{identity.kind}</span>{' '}
                            {item.group !== 'quiet' && <span className={'pocket-badge pocket-badge-' + item.group} title={pocketBadgeLabel(item)}>
                              {item.group === 'parked' ? (item.stateLabel === 'Frozen by you' ? 'Frozen' : 'Parked') : pocketBadgeLabel(item)}
                            </span>}
                          </span>
                        </span>
                      </button>
                      {piChatAvailable(item.pane, item.pane.deadCode ?? undefined) &&
                        <button type="button" className="pocket-session-chat"
                          aria-label={'Open chat for ' + label} onClick={() => { remember(item); onOpenChat(item) }}>
                          <span className="pocket-chat-mark" aria-hidden="true" />
                        </button>}
                      <button type="button" className="pocket-session-actions"
                        aria-label={'Actions for ' + label} onClick={() => onActions(item)}>
                        <span className="pocket-more-mark" aria-hidden="true" />
                      </button>
                    </article>
                  )
                })}
              </div>
        ))}
      </div>

      {active && <PocketNav disabled={!connected} active="sessions" onSessions={() => {}} onMosaic={onMosaic}
        onDesktop={onDesktop} onNew={onNew} />}
    </main>
  )
}
