import { useRef, useState, useEffect, lazy, Suspense } from 'react'
import { Pane, type SearchApi, type InputApi } from './Pane'
import { PiPane } from './PiPane'
import { modalActive } from './modalScope'
import { KeyboardDock } from './KeyBar'
import type { EditorApi } from './Editor'
import { paneRects, handles, nextPaneInDirection, focusCandidates, ratioAt, leaves, type Node, type Rect, type Zone, type FocusDir } from './layout'
import { appChord, chordLabel, findBarPassthrough } from './keys'
import { isAgentKind, paneDot, parkedOverlayText, piChatAvailable, shouldHintTerminalFocus, shouldResumeMemoryParked } from './store'
import { ParkedOverlay } from './PressureBanners'
import { GuardNotice, PausedOverlay } from './MemoryGuardNotices'
import type { GuardNotices } from './memoryGuard'
import type { PauseAction, PauseInfo } from '../shared/proto'
import { reloadAgentCommand, reloadAgentVisibility } from './reloadAgent'
import { Icon } from './Icon'
import { PANE_KIND_OPTIONS, paneHeaderPresentation } from './uiModel'
import { memoryLabel } from './memoryLabel'
// CodeMirror + marked (the editor's whole dependency graph) load LAZILY: they
// are the largest single block in the bundle but matter only when an editor
// pane actually mounts. A static import here made every app start pay for
// them (~1.1 MB of the main chunk). The EditorApi type import is erased at
// compile time — no runtime edge.
const Editor = lazy(() => import('./Editor').then((m) => ({ default: m.Editor })))

/** How long a finger must rest before a drag arms instead of scrolling. */
const LONG_PRESS_MS = 400

export interface PaneMeta {
  slot?: number | undefined
  kind: string
  title: string
  cwd: string
  /** Latest daemon-owned liveness. App-local panes are always live. */
  alive?: boolean | undefined
  friendlyTitle?: string | undefined
  runState?: string | undefined
  rssKb?: number | undefined
  growing?: boolean | undefined
  claudeId?: string | undefined
  /** Manual user protection from automatic suspension (daemon-owned). */
  isProtected?: boolean | undefined
  /** Set while the pane is paused because the machine is low on memory. */
  paused?: PauseInfo | undefined
}

/** Which agent binary a pane's recorded conversation id belongs to. Explicit
 *  agent kinds map to themselves; a shell pane with a recorded id got it from a
 *  hand-started claude (the global SessionStart hook), so it stays claude. */
export function agentOf(kind: string): 'claude' | 'grok' | 'codex' | 'opencode' | 'hermes' | 'pi' | 'muse' {
  if (kind === 'grok' || kind === 'codex' || kind === 'opencode' || kind === 'hermes' || kind === 'pi' || kind === 'muse') return kind
  return 'claude'
}

export type PaneKind = 'shell' | 'claude' | 'grok' | 'codex' | 'opencode' | 'hermes' | 'pi' | 'muse' | 'editor'

// The window listener below dismisses an open context menu on an outside
// pointer press. React delivers `click` only after `pointerdown`; treating a
// press on a menu row as outside would unmount that row before its action ran.
export function shouldDismissContextMenu(target: EventTarget | null): boolean {
  return !(target instanceof Element && target.closest('.ctx-menu'))
}

/** Header memory text. Same function the reducer uses to decide that a KiB
 *  twitch is not a new reading. */
export function fmtMem(rssKb: number): string {
  return memoryLabel(rssKb)
}

// Per-pane scrollback find bar (chrome). Drives the pane's imperative SearchApi:
// debounced incremental findNext on type, Enter/Shift+Enter step, Escape closes.
// Rendered as an absolute overlay so it never enters the terminal's layout box
// (which would SIGWINCH the pty on open/close).
function FindBar({ api, focusSeq, initialQuery, onClose }: { api: SearchApi; focusSeq: number; initialQuery?: string | undefined; onClose: () => void }): JSX.Element {
  const [query, setQuery] = useState(initialQuery ?? '')
  const [res, setRes] = useState<{ index: number; count: number }>({ index: -1, count: 0 })
  const inputRef = useRef<HTMLInputElement>(null)
  // Focus on mount AND whenever the find chord re-fires on this pane (focusSeq
  // bumps) — reopening an already-open bar must put the caret back in the input.
  useEffect(() => { inputRef.current?.focus() }, [focusSeq])
  useEffect(() => { if (initialQuery !== undefined) setQuery(initialQuery) }, [initialQuery, focusSeq])
  useEffect(() => {
    api.onResults((r) => setRes({ index: r.resultIndex, count: r.resultCount }))
    return () => {
      api.onResults(() => {}) // detach — a later clear() must not setState here
      // Unmount = this pane stops being the find target (close, chord moved to
      // another pane, pane killed). Always drop its decorations, not only on the
      // explicit ✕/Escape path. try: the pane-kill path disposes the Terminal
      // (and the addon) in the same commit — clearing then must not throw.
      try { api.clear() } catch { /* terminal already disposed */ }
    }
  }, [api])
  // Debounced incremental search on type; empty query clears decorations rather
  // than searching for '' (which the addon treats as a no-op/clear anyway).
  // The pending timer lives in a ref so Enter/Shift+Enter/button navigation can
  // cancel it — otherwise it fires findNext(incremental) ~150 ms AFTER the user
  // already stepped, yanking the active match back.
  const debounceRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const cancelDebounce = (): void => {
    if (debounceRef.current !== null) { clearTimeout(debounceRef.current); debounceRef.current = null }
  }
  useEffect(() => {
    debounceRef.current = setTimeout(() => {
      debounceRef.current = null
      if (query) api.findNext(query, { incremental: true })
      else { api.clear(); setRes({ index: -1, count: 0 }) }
    }, 150)
    return cancelDebounce
  }, [query, api])
  // >1000 matches trips the addon threshold and reports resultIndex -1 with a
  // real count — show the count without a bogus 0/N ordinal in that case.
  const ordinal = res.count === 0 ? (query ? 'no matches' : '')
    : res.index < 0 ? `${res.count}` : `${res.index + 1}/${res.count}`
  return (
    <div className="find-bar" onMouseDown={(e) => e.stopPropagation()}>
      <input ref={inputRef} className="find-input" type="text" placeholder="Find" aria-label="find in pane"
        spellCheck={false} value={query} onChange={(e) => setQuery(e.target.value)}
        onKeyDown={(e) => {
          // Navigation chords (tab/pane/palette) bubble to the window handlers;
          // everything else stays local so typing never drives app chords.
          const chord = appChord(e)
          if (chord && findBarPassthrough(chord)) return
          e.stopPropagation() // keep typing/Enter out of the global app-chord handlers
          if (e.key === 'Escape') { e.preventDefault(); onClose() }
          else if (e.key === 'Enter') {
            e.preventDefault()
            if (query) {
              cancelDebounce()
              if (e.shiftKey) api.findPrevious(query); else api.findNext(query)
            }
          }
        }} />
      <span className="find-count">{ordinal}</span>
      <button className="icon-btn" aria-label="previous match" title="previous (Shift+Enter)"
        onClick={() => { if (query) { cancelDebounce(); api.findPrevious(query) } }}><Icon name="up" /></button>
      <button className="icon-btn" aria-label="next match" title="next (Enter)"
        onClick={() => { if (query) { cancelDebounce(); api.findNext(query) } }}><Icon name="down" /></button>
      <button className="icon-btn" aria-label="close find" title="close (Esc)" onClick={onClose}><Icon name="close" /></button>
    </div>
  )
}

// Inline note prompt shown over a pane when freezing (context-menu path).
// Enter commits (empty note allowed), Escape cancels. Blur = CANCEL (not commit)
// so an accidental click-away never silently parks the pane — an accidental
// freeze is a worse surprise than a dropped note. stopPropagation keeps typing
// away from the global chords.
function FreezeNoteInput({ noun, onCommit, onCancel }:
  { noun: 'pane' | 'session'; onCommit: (note: string) => void; onCancel: () => void }): JSX.Element {
  const committed = useRef(false)
  return (
    <div className="freeze-note" onMouseDown={(e) => e.stopPropagation()}>
      <span className="freeze-note-label"><Icon name="snowflake" size={14} /> Freeze {noun} — add a note</span>
      <input className="freeze-note-input" autoFocus aria-label="freeze note"
        placeholder="note (optional), Enter to freeze" spellCheck={false}
        onKeyDown={(e) => {
          e.stopPropagation()
          if (e.key === 'Enter') { committed.current = true; e.currentTarget.blur() }
          else if (e.key === 'Escape') { e.preventDefault(); e.currentTarget.blur() }
        }}
        onBlur={(e) => { if (committed.current) onCommit(e.currentTarget.value); else onCancel() }} />
    </div>
  )
}

// Which zone of a pane the cursor is over: a center band swaps, the outer
// bands re-split. The center band is the middle third on both axes.
function zoneAt(rect: Rect, cx: number, cy: number): Zone {
  const fx = (cx - rect.x) / rect.w
  const fy = (cy - rect.y) / rect.h
  if (fx >= 1 / 3 && fx <= 2 / 3 && fy >= 1 / 3 && fy <= 2 / 3) return 'center'
  const d: Record<Zone, number> = { left: fx, right: 1 - fx, top: fy, bottom: 1 - fy, center: Infinity }
  return (Object.keys(d) as Zone[]).reduce((a, b) => (d[b] < d[a] ? b : a))
}

// The sub-rect to highlight for a given drop zone within a pane.
function zoneRect(r: Rect, zone: Zone): Rect {
  switch (zone) {
    case 'left': return { x: r.x, y: r.y, w: r.w / 2, h: r.h }
    case 'right': return { x: r.x + r.w / 2, y: r.y, w: r.w / 2, h: r.h }
    case 'top': return { x: r.x, y: r.y, w: r.w, h: r.h / 2 }
    case 'bottom': return { x: r.x, y: r.y + r.h / 2, w: r.w, h: r.h / 2 }
    case 'center': return r
  }
}

export interface FocusableSurface { focus: () => void }

/** Find the imperative focus target for any pane kind without remounting it. */
export function focusSurface(
  root: { querySelector: (selector: string) => Element | null } | null | undefined,
): FocusableSurface | null {
  if (!root) return null
  return (root.querySelector('textarea')
    ?? root.querySelector('webview')
    ?? root.querySelector('.cm-content')) as FocusableSurface | null
}

export function SplitView(props: {
  tree: Node
  deadCodes: Record<string, number>
  meta: Record<string, PaneMeta>
  // Whether this view's tab is the visible one. Background tabs stay MOUNTED
  // (keep-alive — no terminal teardown/backlog-replay on switch) but hidden via
  // display:none by the parent. When false, this view ignores window keyboard
  // chords (its focusedRef is stale) so a chord only ever acts on the visible tab.
  active: boolean
  connected?: boolean
  paused?: ReadonlySet<string>
  epoch: number
  portEpoch: number
  fontSize: number
  onPaneTitle: (session: string, title: string) => void
  onSetTitle: (paneId: string) => void
  onPaneFocus: (session: string) => void
  /** One-shot cross-workspace reveal request from desktop overview surfaces. */
  focusRequest?: { paneId: string; seq: number } | null
  onSetRatio: (path: Array<'a' | 'b'>, ratio: number) => void
  onSplit: (paneId: string, dir: 'h' | 'v', kind?: PaneKind) => void
  onMove: (sourceId: string, targetId: string, zone: Zone) => void
  // Cross-group move: the pane was dropped on a tab header (`{ tab }`) or a
  // workspace pill (`{ ws }`). Grouping is name-encoded, so App turns this into a
  // daemon Rename (or a sidecar edit for editor panes) — never a local tree move.
  moveOptions?: { label: string; target: { tab: number } | { ws: number } }[]
  onMoveTo: (sourceId: string, target: { ws: number } | { tab: number }) => void
  onClose: (paneId: string) => void
  // App-local editor panes (kind==='editor'): the sidecar entry IS the pane.
  // `onEditorState` persists path/view changes; `onCloseGuard` lets a pane with
  // unsaved work veto its own close (spec §3.3).
  editors: Record<string, { path: string | null; view?: 'code' | 'split' | 'preview'; outline?: boolean; wrap?: boolean }>
  onEditorPath: (paneId: string, path: string | null) => void
  onEditorViewState: (paneId: string, patch: { view?: 'code' | 'split' | 'preview'; outline?: boolean; wrap?: boolean }) => void
  onEditorDirty: (paneId: string, dirty: boolean) => void
  // Imperative per-pane handle (same pattern as Pane's onSearchReady): the close
  // guard needs a synchronous dirty read and an awaitable save.
  onEditorReady: (paneId: string, api: EditorApi | null) => void
  // Optional Pi-only semantic view. Absence means the unchanged terminal.
  piViews: Record<string, 'gui'>
  onPiView: (paneId: string, view: 'terminal' | 'gui') => void
  // Zoom is transient per-tab renderer state owned by App (never persisted); this
  // view is presentational — it renders the zoomed pane full-stage and toggles.
  zoomedPane: string | null
  onToggleZoom: (paneId: string) => void
  // Parked panes (display-only), keyed by session name → optional note. App-owned
  // sidecar state; freezing never touches the daemon.
  frozen: Record<string, { note?: string }>
  onFreeze: (paneId: string, note: string) => void
  onUnfreeze: (paneId: string) => void
  // Manual protection from automatic suspension (daemon-owned, like a freeze
  // button: toggle on/off from the pane menu; a badge labels protected panes).
  onProtect?: (paneId: string) => void
  onUnprotect?: (paneId: string) => void
  onResolvePause?: (paneId: string, action: PauseAction, since: number) => void
  /** What was stopped in a pane to protect the machine. */
  guardNotices?: GuardNotices
  onDismissNotice?: (paneId: string) => void
  onSetMemoryLimit?: (paneId: string, mb: number) => void
  /** Opens the dialog. Absent when the daemon has no limits. */
  onMemoryLimit?: (paneId: string) => void
  onBookmark?: (paneId: string, excerpt: string) => void
  onExportHandoff?: (paneId: string) => void
  readerMode?: boolean
  terminalRegistry?: Map<string, SearchApi>
  findRequest?: { paneId: string; query: string; seq: number } | undefined
  paneActionRequest?: { action: 'bookmark' | 'handoff'; seq: number } | undefined
  onPresetInputs?: (paneId: string) => void
  hasPresetInputs?: boolean
  insertPresetRequest?: { paneId: string; text: string; seq: number } | undefined
  onPresetInserted?: (seq: number) => void
  /** App-level effective mode, including the user's Pocket/Desktop override. */
  mobile: boolean
}): JSX.Element {
  const ref = useRef<HTMLDivElement>(null)
  const [size, setSize] = useState<Rect>({ x: 0, y: 0, w: 0, h: 0 })
  const [drag, setDrag] = useState<{ source: string; hover: { targetId: string; zone: Zone } | null } | null>(null)
  // Focused pane lives HERE (not App) so a focus change doesn't churn App's
  // reconcile/persist effects. `focusin` bubbles up from xterm's textarea.
  const [focused, setFocused] = useState<string | null>(null)
  const mobile = props.mobile
  const focusedRef = useRef<string | null>(null)
  focusedRef.current = focused
  // Live `active` for the once-registered window keydown handler (read via ref so
  // toggling active never rebinds the listener). Bumped `activateSeq` is handed to
  // every Pane so it can repaint when the tab becomes visible again (keep-alive).
  const activeRef = useRef(props.active)
  activeRef.current = props.active
  const [activateSeq, setActivateSeq] = useState(0)
  // Which pane (if any) has its find bar open. The find chord opens it on the
  // FOCUSED pane; only that pane renders the bar. `findSeq` bumps on every chord
  // fire so re-invoking find on an already-open bar refocuses its input.
  const [findPane, setFindPane] = useState<string | null>(null)
  const [findSeq, setFindSeq] = useState(0)
  const [findInitial, setFindInitial] = useState<string | undefined>(undefined)
  useEffect(() => {
    const request = props.findRequest
    if (!props.active || !request || !leaves(props.tree).includes(request.paneId)) return
    setFocused(request.paneId)
    setFindPane(request.paneId)
    setFindInitial(request.query)
    setFindSeq(request.seq)
  }, [props.findRequest?.seq, props.active, props.tree])

  // Custom header context menu, if open: which pane and where (stage-relative,
  // clamped on render). Bound to the pane HEADER only — xterm owns body events.
  // With `split` set it renders the pane-kind picker for
  // that direction) — same state so dismissal/clamping/pruning are shared.
  const [menu, setMenu] = useState<{ paneId: string; x: number; y: number; split?: 'h' | 'v'; move?: boolean } | null>(null)
  // Which pane (if any) has the inline freeze-note prompt open (context-menu
  // "Freeze pane…" path). Only that pane renders the input.
  const [notePane, setNotePane] = useState<string | null>(null)
  // Which pane (if any) has the "reload claude" confirmation open. Runs
  // `claude --resume` in the pane's shell — a real command, so it's gated behind
  // this confirm. Only that pane renders the prompt.
  const [reloadPane, setReloadPane] = useState<string | null>(null)
  // Live frozen set for the keydown handler + focus guards (registered once —
  // read via ref so freeze/unfreeze doesn't rebind the window listener).
  const frozenSet = new Set(Object.keys(props.frozen))
  const frozenRef = useRef(frozenSet)
  frozenRef.current = frozenSet
  // Live tree/size for the keydown handler (registered once). Directional focus
  // needs the current geometry without re-binding the listener each render.
  const treeRef = useRef(props.tree)
  treeRef.current = props.tree
  const sizeRef = useRef(size)
  sizeRef.current = size
  // Pane-body elements, keyed by paneId (ref callback below). Directional focus
  // calls .focus() on the target's xterm textarea; the resulting focusin bubbles
  // to onFocusCapture and updates `focused`.
  const bodyEls = useRef<Map<string, HTMLElement>>(new Map())
  // A click usually causes both pointerdown and focus. The pointer path carries
  // the hint (including clicking an already-focused xterm); suppress its paired
  // focus event. Programmatic keep-alive focus is suppressed separately.
  const pointerFocusRef = useRef<Set<string>>(new Set())
  const memoryPointerFocusRef = useRef<Set<string>>(new Set())
  const userFocusRef = useRef<Set<string>>(new Set())
  const keyboardFocusRef = useRef(false)
  const suppressedFocusRef = useRef<Set<string>>(new Set())

  const armFocusHint = (id: string): void => {
    userFocusRef.current.add(id)
    requestAnimationFrame(() => userFocusRef.current.delete(id))
  }

  const isTerminalTarget = (id: string, target: EventTarget | null): boolean => {
    const terminal = bodyEls.current.get(id)?.querySelector('.xterm')
    return target instanceof Node && terminal?.contains(target) === true
  }

  const isMemoryParkedTarget = (target: EventTarget | null): boolean =>
    target instanceof HTMLElement && target.classList.contains('memory-parked-overlay')

  // Never programmatically focus a frozen pane's terminal — it's input-locked
  // (belt-and-suspenders alongside the overlay swallowing pointer events).
  const focusPane = (id: string, userInitiated = true): void => {
    if (frozenRef.current.has(id)) return
    const surface = focusSurface(bodyEls.current.get(id))
    if (!surface) return
    if (userInitiated) armFocusHint(id)
    else {
      suppressedFocusRef.current.add(id)
      requestAnimationFrame(() => suppressedFocusRef.current.delete(id))
    }
    surface.focus()
  }

  // Keep-alive activation: when this tab goes hidden -> visible (parent flips
  // `active`), nothing remounts, so no Pane calls term.focus() and the outgoing
  // tab's blur left focus on <body>. Re-focus the previously-focused (or first)
  // pane so typing lands immediately, and bump activateSeq so every Pane repaints
  // its possibly-stale backgrounded frame. Rising edge only (a prevActive ref).
  const prevActiveRef = useRef(props.active)
  useEffect(() => {
    const rising = props.active && !prevActiveRef.current
    prevActiveRef.current = props.active
    if (!rising) return
    setActivateSeq((s) => s + 1)
    const target = focusedRef.current ?? leaves(props.tree)[0] ?? null
    if (target) focusPane(target, false)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [props.active])

  // Desktop attention/session rows can reveal a pane in another workspace. The
  // request arrives in the same render that activates this SplitView, so focus
  // only after it is visible. Manual freezes retain the header highlight but do
  // not receive terminal input; guardian-parked panes take the normal focus hint
  // path, which tells the daemon to resume them.
  useEffect(() => {
    const request = props.focusRequest
    if (!props.active || !request || !leaves(props.tree).includes(request.paneId)) return
    setFocused(request.paneId)
    focusPane(request.paneId)
    // `seq` is the event identity; paneId may repeat across consecutive reveals.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [props.active, props.focusRequest?.seq, props.tree])

  // Freeze a pane. The overlay + focusPane guard only block FUTURE focus; if this
  // pane's xterm textarea already holds DOM focus, keystrokes keep flowing into
  // its pty. So blur the live focus now (both freeze entry points route here).
  const freeze = (id: string, note: string): void => {
    const el = bodyEls.current.get(id)
    const active = document.activeElement
    if (el && active instanceof HTMLElement && el.contains(active)) active.blur()
    onFreeze(id, note)
  }

  // Reload the pane's agent in its shell: Ctrl-U clears stray input, then the
  // provider-specific resume command runs. Construction is isolated at the
  // shell trust boundary and rejects unsafe recorded ids.
  const reloadClaude = (paneId: string, id: string | null, kind: string): void => {
    const cmd = reloadAgentCommand(agentOf(kind), id)
    if (cmd === null) { setReloadPane(null); return }
    searchApis.current.get(paneId)?.insert(`\x15${cmd}\n`)
    setReloadPane(null)
  }

  // Open the split kind picker under a split button, stage-relative (the render
  // clamps it inside the stage). Every split goes through the picker so the pane
  // kind is chosen at split time instead of via the toolbar dropdown.
  const openSplitPicker = (paneId: string, dir: 'h' | 'v', btn: HTMLElement): void => {
    const b = ref.current?.getBoundingClientRect()
    if (!b) return
    const r = btn.getBoundingClientRect()
    setFocused(paneId)
    setMenu({ paneId, x: r.left - b.left, y: r.bottom - b.top, split: dir })
  }

  const openPaneMenu = (paneId: string, btn: HTMLElement): void => {
    const b = ref.current?.getBoundingClientRect()
    if (!b) return
    const r = btn.getBoundingClientRect()
    setFocused(paneId)
    setMenu({ paneId, x: r.right - b.left - 190, y: r.bottom - b.top })
  }

  // Per-pane title callbacks, cached by paneId so each `Pane` gets a REFERENTIALLY
  // STABLE `onTitle` — otherwise a fresh closure every render would defeat Pane's
  // memo (every drag mousemove would reconcile all terminals).
  //
  // CONTRACT: `props.onPaneTitle` must itself be PERMANENTLY referentially stable
  // (App creates it with useCallback([], …)). Each wrapper captures the value at
  // cache time and is never refreshed, so a changing onPaneTitle would silently
  // keep dispatching to the stale closure.
  const titleCbs = useRef<Map<string, (t: string) => void>>(new Map())
  const onPaneTitle = props.onPaneTitle
  const titleCbFor = (paneId: string): ((t: string) => void) => {
    let cb = titleCbs.current.get(paneId)
    if (!cb) { cb = (t) => onPaneTitle(paneId, t); titleCbs.current.set(paneId, cb) }
    return cb
  }
  // Same stability contract for the pane's search handle: each `Pane` gets a
  // REFERENTIALLY STABLE `onSearchReady` (per-paneId cached wrapper) that stashes
  // the delivered SearchApi in `searchApis` for the find bar to drive. A fresh
  // closure every render would defeat Pane's memo.
  // ⟳ rebuild counter, per paneId. A wedged terminal (rows painted at the wrong
  // offsets, halves swapped, frozen region) is a RENDERER desync, not wrong pty
  // content — a re-fit + `term.refresh()` repaints the same broken frame. Bumping
  // this changes the `Pane` key, so React unmounts it (disposing the Terminal and
  // its WebGL context) and mounts a fresh one, which re-Attaches and rebuilds the
  // screen from the daemon's raw backlog. Client-local by design: a resize nudge
  // would SIGWINCH the pty, which is shared with `amber web` and every attach.
  const [rebuild, setRebuild] = useState<Record<string, number>>({})
  // Same stability contract as `searchApis` below, for the on-screen key bar's
  // handle into the focused pane's pty (spec §5).
  const inputApis = useRef<Map<string, InputApi>>(new Map())
  const inputReadyCbs = useRef<Map<string, (api: InputApi) => void>>(new Map())
  const inputReadyFor = (paneId: string): ((api: InputApi) => void) => {
    let cb = inputReadyCbs.current.get(paneId)
    if (!cb) {
      cb = (api) => { inputApis.current.set(paneId, api) }
      inputReadyCbs.current.set(paneId, cb)
    }
    return cb
  }
  const searchApis = useRef<Map<string, SearchApi>>(new Map())
  const searchReadyCbs = useRef<Map<string, (api: SearchApi) => void>>(new Map())
  const pendingPreset = useRef<{ paneId: string; text: string; seq: number } | null>(null)
  const appliedPresetSeq = useRef<number | null>(null)
  const applyPreset = (request: { paneId: string; text: string; seq: number }, api: SearchApi): void => {
    if (appliedPresetSeq.current === request.seq) return
    appliedPresetSeq.current = request.seq; pendingPreset.current = null
    api.insert(request.text)
    props.onPresetInserted?.(request.seq)
    setFocused(request.paneId)
    requestAnimationFrame(() => focusPane(request.paneId, false))
  }
  useEffect(() => {
    const request = props.paneActionRequest
    if (!props.active || !request) return
    const paneId = focusedRef.current ?? leaves(props.tree)[0]
    if (!paneId || !searchApis.current.has(paneId)) return
    if (request.action === 'bookmark') props.onBookmark?.(paneId, searchApis.current.get(paneId)?.captureBookmark() ?? '')
    else props.onExportHandoff?.(paneId)
    // The request sequence is the command; callbacks intentionally read this render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [props.paneActionRequest?.seq, props.active, props.tree])
  useEffect(() => {
    const request = props.insertPresetRequest
    if (!props.active || !request || frozenRef.current.has(request.paneId)
      || !leaves(props.tree).includes(request.paneId)) return
    const api = searchApis.current.get(request.paneId)
    if (api) applyPreset(request, api)
    else pendingPreset.current = request
    // The request sequence is the command; terminal refs are intentionally live.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [props.insertPresetRequest?.seq, props.active, props.tree])
  const searchReadyFor = (paneId: string): ((api: SearchApi) => void) => {
    let cb = searchReadyCbs.current.get(paneId)
    if (!cb) {
      cb = (api) => {
        searchApis.current.set(paneId, api)
        const pending = pendingPreset.current
        if (pending?.paneId === paneId) applyPreset(pending, api)
      }
      searchReadyCbs.current.set(paneId, cb)
    }
    return cb
  }
  // Sweep cached callbacks/apis for panes no longer in the tree — the caches are
  // keyed by session name, which never repeats, so without this they grow
  // unboundedly in a long-lived renderer. Also close the find bar if its pane
  // vanished (daemon kill/reap).
  useEffect(() => {
    const live = new Set(leaves(props.tree))
    for (const id of [...titleCbs.current.keys()]) {
      if (!live.has(id)) titleCbs.current.delete(id)
    }
    // Union of both maps' keys: a cb can be cached before its api is delivered
    // (Pane not yet mounted), so sweeping only searchApis would strand cb entries.
    for (const id of new Set([...searchApis.current.keys(), ...searchReadyCbs.current.keys()])) {
      if (!live.has(id)) { searchApis.current.delete(id); searchReadyCbs.current.delete(id) }
    }
    setRebuild((r) => {
      const stale = Object.keys(r).filter((id) => !live.has(id))
      if (!stale.length) return r
      const next = { ...r }
      for (const id of stale) delete next[id]
      return next
    })
    if (pendingPreset.current && !live.has(pendingPreset.current.paneId)) pendingPreset.current = null
    setFindPane((p) => (p && !live.has(p) ? null : p))
    setMenu((m) => (m && !live.has(m.paneId) ? null : m))
    setNotePane((p) => (p && !live.has(p) ? null : p))
    setReloadPane((p) => (p && !live.has(p) ? null : p))
  }, [props.tree])

  // Dismiss the context menu on Escape or any outside click. The menu itself
  // stops mousedown propagation, so clicks inside it don't reach this listener.
  useEffect(() => {
    if (!menu) return
    const popup = ref.current?.querySelector<HTMLElement>('.ctx-menu')
    const items = [...(popup?.querySelectorAll<HTMLButtonElement>('button:enabled') ?? [])]
    items[0]?.focus({ preventScroll: true })
    const onDown = (e: PointerEvent): void => {
      if (shouldDismissContextMenu(e.target)) setMenu(null)
    }
    const onKey = (e: KeyboardEvent): void => {
      if (modalActive()) return
      if (e.key === 'Escape' || e.key === 'Tab') {
        if (e.key === 'Escape') ref.current?.querySelector<HTMLButtonElement>('.pane-more[aria-expanded="true"]')?.focus()
        setMenu(null)
      } else if (e.key === 'ArrowUp' || e.key === 'ArrowDown') {
        e.preventDefault()
        const index = items.indexOf(document.activeElement as HTMLButtonElement)
        items[(items.length + index + (e.key === 'ArrowDown' ? 1 : -1)) % items.length]?.focus()
      }
    }
    window.addEventListener('pointerdown', onDown)
    window.addEventListener('keydown', onKey)
    return () => { window.removeEventListener('pointerdown', onDown); window.removeEventListener('keydown', onKey) }
  }, [menu])

  useEffect(() => {
    const el = ref.current
    if (!el) return
    // Keep-alive: a backgrounded tab is display:none, so its stage measures 0×0.
    // If we accepted that, `panes` (below, gated on size.w>0) would collapse to []
    // and every Pane would UNMOUNT — defeating keep-alive and disposing the
    // terminals. So only accept non-zero sizes; a hidden view retains its last
    // real geometry (its Panes stay mounted, positioned, hidden by the parent),
    // and re-measures on show. Also dodges transient 0-size flicker mid-layout.
    const ro = new ResizeObserver(() => {
      if (el.clientWidth > 0 && el.clientHeight > 0) setSize({ x: 0, y: 0, w: el.clientWidth, h: el.clientHeight })
    })
    ro.observe(el)
    return () => ro.disconnect()
  }, [])

  // Keyboard: close the focused pane, and move focus between panes. New-tab /
  // switch-tab / help chords are owned by App; here we act on the ones that
  // need the focused-pane identity and pane geometry.
  const onClose = props.onClose
  const onToggleZoom = props.onToggleZoom
  const onFreeze = props.onFreeze
  const onUnfreeze = props.onUnfreeze
  useEffect(() => {
    const dirOf: Record<string, FocusDir> = {
      'focus-left': 'left', 'focus-right': 'right', 'focus-up': 'up', 'focus-down': 'down',
    }
    const h = (e: KeyboardEvent): void => {
      // Keep-alive: background (hidden) tabs stay mounted and each registers this
      // window listener. Only the visible tab may act on a chord — otherwise a
      // close/zoom would fire against a hidden tab's stale focusedRef too.
      if (!activeRef.current || modalActive()) return
      // A trusted Tab may move focus from chrome into xterm. Arm one active
      // focus event; mount-time term.focus() has no preceding user key.
      if (e.key === 'Tab' && e.isTrusted) {
        keyboardFocusRef.current = true
        requestAnimationFrame(() => { keyboardFocusRef.current = false })
      }
      const c = appChord(e)
      if (!c) return
      // Type the skip-permissions flag into the focused pane's pty (no Enter).
      if (c.type === 'insert-skip-perms' && focusedRef.current && !frozenRef.current.has(focusedRef.current)) {
        const api = searchApis.current.get(focusedRef.current)
        if (api) { e.preventDefault(); api.insert(' --dangerously-skip-permissions') }
        return
      }
      // Copy the focused pane's terminal selection to the clipboard. Only acts
      // when there IS a selection, so with none the chord is inert (on Linux it
      // never reaches here as ^C — Ctrl is required WITH Shift, which xterm
      // doesn't treat as SIGINT).
      if (c.type === 'copy' && focusedRef.current) {
        const sel = searchApis.current.get(focusedRef.current)?.copySelection()
        if (sel) { e.preventDefault(); window.amber.clipboardWrite(sel) }
        return
      }
      // Paste clipboard text into the focused pane (bracketed-paste-aware). Read
      // via the main-process clipboard bridge (reliable; no permission prompt).
      if (c.type === 'paste' && focusedRef.current && !frozenRef.current.has(focusedRef.current)) {
        const api = searchApis.current.get(focusedRef.current)
        if (api) {
          e.preventDefault()
          if (api.pasteClipboard) void api.pasteClipboard()
          else void window.amber.clipboardRead().then((t) => { if (t) api.paste(t) }).catch(() => {})
        }
        return
      }
      if (c.type === 'close' && focusedRef.current) {
        e.preventDefault()
        onClose(focusedRef.current)
        return
      }
      // Zoom toggles the FOCUSED pane (identity lives here, not App). App owns the
      // per-tab zoom state; this only requests the toggle.
      if (c.type === 'zoom' && focusedRef.current) {
        e.preventDefault()
        onToggleZoom(focusedRef.current)
        return
      }
      // Freeze toggles the FOCUSED pane. Toggle-on uses an empty note (the
      // context-menu path is the way to attach one). Display-only — no daemon call.
      if (c.type === 'freeze' && focusedRef.current) {
        e.preventDefault()
        const id = focusedRef.current
        if (frozenRef.current.has(id)) onUnfreeze(id); else freeze(id, '')
        return
      }
      // Find targets the focused pane (its SearchApi must be ready — it is, once
      // the pane has mounted). Switching the target unmounts the previous pane's
      // FindBar, whose teardown clears that pane's decorations; re-firing on the
      // already-open pane bumps findSeq, which refocuses the bar's input.
      if (c.type === 'find' && focusedRef.current && !frozenRef.current.has(focusedRef.current) && searchApis.current.has(focusedRef.current)) {
        e.preventDefault()
        setFindPane(focusedRef.current)
        setFindSeq((s) => s + 1)
        return
      }
      const dir = dirOf[c.type]
      if (dir && focusedRef.current && sizeRef.current.w > 0) {
        // Frozen panes are parked — skip them as focus targets (keeps the source).
        const rects = focusCandidates(paneRects(treeRef.current, sizeRef.current), frozenRef.current, focusedRef.current)
        const target = nextPaneInDirection(rects, focusedRef.current, dir)
        if (target) {
          e.preventDefault()
          focusPane(target)
        }
      }
    }
    window.addEventListener('keydown', h)
    return () => window.removeEventListener('keydown', h)
  }, [onClose, onToggleZoom, onFreeze, onUnfreeze])

  const panes = size.w > 0 ? paneRects(props.tree, size) : []
  const hs = size.w > 0 ? handles(props.tree, size) : []
  // Zoom is a DISPLAY override only — the layout tree is untouched. Guard against
  // a stale zoomed id (pane already gone): only zoom if it's a real pane here.
  const zoomActive = props.zoomedPane != null && panes.some((p) => p.paneId === props.zoomedPane)

  // POINTER events, not mouse: identical for a mouse (which fires both), and the
  // only way a finger can drag a divider at all. Capability-gated behaviour —
  // touch has to arm on a long-press so a scroll is not stolen — lives below.
  const startDrag = (path: Array<'a' | 'b'>, dir: 'h' | 'v') => (e: React.PointerEvent) => {
    e.preventDefault()
    // Capture the pre-drag ratio so Escape can restore it (divider drag applies
    // live via onSetRatio, so aborting means putting the stored ratio back).
    const startRatio = ratioAt(props.tree, path)
    const touchLike = e.pointerType !== 'mouse'
    // A finger landing on a 4px divider is usually the START OF A SCROLL, not a
    // resize. Arm on a long press instead, the same contract the pane grip uses.
    let armed = !touchLike
    const armTimer = touchLike
      ? window.setTimeout(() => { armed = true }, LONG_PRESS_MS)
      : null
    const move = (ev: PointerEvent) => {
      if (!armed) return
      const ratio = dir === 'h' ? (ev.clientX - size.x) / size.w : (ev.clientY - size.y) / size.h
      props.onSetRatio(path, ratio)
    }
    const cleanup = () => {
      if (armTimer !== null) clearTimeout(armTimer)
      window.removeEventListener('pointermove', move)
      window.removeEventListener('pointerup', up)
      window.removeEventListener('pointercancel', up)
      window.removeEventListener('keydown', onKey)
    }
    const up = () => cleanup()
    // Escape aborts: removing `up` before the (still-held) pointer releases stops
    // a later pointerup from committing; then restore the ratio captured at start.
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key !== 'Escape') return
      ev.preventDefault()
      cleanup()
      if (startRatio !== null) props.onSetRatio(path, startRatio)
    }
    window.addEventListener('pointermove', move)
    window.addEventListener('pointerup', up)
    window.addEventListener('pointercancel', up)
    window.addEventListener('keydown', onKey)
  }

  // Whole-pane drag: starts on the grip (never the terminal body — xterm needs
  // its own mouse events). Hit-tests the cursor against paneRects via a window
  // listener (mirrors the divider drag) rather than per-terminal DnD wiring.
  const startPaneDrag = (source: string) => (e: React.PointerEvent) => {
    e.preventDefault()
    e.stopPropagation()
    const box = ref.current?.getBoundingClientRect()
    if (!box) return
    const rects = paneRects(props.tree, size)
    const hitZone = (ev: PointerEvent): { targetId: string; zone: Zone } | null => {
      const cx = ev.clientX - box.left, cy = ev.clientY - box.top
      const hit = rects.find(({ rect }) => cx >= rect.x && cx < rect.x + rect.w && cy >= rect.y && cy < rect.y + rect.h)
      return hit ? { targetId: hit.paneId, zone: zoneAt(hit.rect, cx, cy) } : null
    }
    // Move threshold: don't enter drag state (setDrag + dimming) until the cursor
    // travels ≥4 px from mousedown, so a plain click on the grip does nothing.
    const sx = e.clientX, sy = e.clientY
    let started = false
    // On touch, movement alone must not start a drag — the same gesture is how
    // the user scrolls. A long press arms it; until then a move is ignored and
    // the browser keeps the scroll.
    const touchLike = e.pointerType !== 'mouse'
    let armed = !touchLike
    const armTimer = touchLike
      ? window.setTimeout(() => { armed = true }, LONG_PRESS_MS)
      : null
    // Tab header / workspace pill under the cursor, if any. Those live OUTSIDE
    // this view (App's toolbar), so hit-testing goes through the DOM rather than
    // the geometry tree; the highlight is applied imperatively for the same reason
    // (a React state round-trip per mousemove would reconcile every terminal).
    let dropEl: HTMLElement | null = null
    const hitGroup = (ev: PointerEvent): HTMLElement | null =>
      (document.elementFromPoint(ev.clientX, ev.clientY) as HTMLElement | null)
        ?.closest<HTMLElement>('[data-drop-tab],[data-drop-ws]') ?? null
    const markGroup = (el: HTMLElement | null): void => {
      if (el === dropEl) return
      dropEl?.classList.remove('drop-target')
      el?.classList.add('drop-target')
      dropEl = el
    }
    const cleanup = () => {
      markGroup(null)
      if (armTimer !== null) clearTimeout(armTimer)
      window.removeEventListener('pointermove', move)
      window.removeEventListener('pointerup', up)
      window.removeEventListener('pointercancel', up)
      window.removeEventListener('keydown', onKey)
    }
    const move = (ev: PointerEvent) => {
      if (!armed) return
      if (!started) {
        if (Math.hypot(ev.clientX - sx, ev.clientY - sy) < 4) return
        started = true
      }
      const g = hitGroup(ev)
      markGroup(g)
      setDrag({ source, hover: g ? null : hitZone(ev) })
    }
    const up = (ev: PointerEvent) => {
      const g = started ? hitGroup(ev) : null
      cleanup()
      if (started) {
        const tab = g?.dataset['dropTab'], wsId = g?.dataset['dropWs']
        if (tab !== undefined) props.onMoveTo(source, { tab: Number(tab) })
        else if (wsId !== undefined) props.onMoveTo(source, { ws: Number(wsId) })
        else {
          const h = hitZone(ev)
          if (h) props.onMove(source, h.targetId, h.zone)
        }
      }
      setDrag(null)
    }
    // Escape aborts an in-flight drag: drop the listeners (so the still-held
    // mouse's release can't commit a move) and clear the drag state.
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key !== 'Escape') return
      ev.preventDefault()
      cleanup()
      setDrag(null)
    }
    window.addEventListener('pointermove', move)
    window.addEventListener('pointerup', up)
    window.addEventListener('pointercancel', up)
    window.addEventListener('keydown', onKey)
  }

  const hoverRect = drag?.hover
    ? (() => {
        const r = panes.find((p) => p.paneId === drag.hover!.targetId)?.rect
        return r ? zoneRect(r, drag.hover!.zone) : null
      })()
    : null

  // The key bar is mounted only on a coarse-pointer, phone-width viewport —
  // that is the whole of its host-awareness (spec §0.1: capability, not host).
  // A new workspace is measured after the reveal request. Keep the selected
  // pane through that delay so sibling mounts cannot redirect the first key.
  const initialPane = props.focusRequest?.paneId ?? focused ?? panes[0]?.paneId
  const focusedIsPiGui = focused !== null
    && props.meta[focused]?.kind === 'pi'
    && props.piViews[focused] === 'gui'
  const memoryPaused = (name: string): boolean => props.meta[name]?.paused !== undefined
  const inputPaused = (name: string): boolean =>
    props.connected === false || props.paused?.has(name) === true || memoryPaused(name)
  const keyBarTarget = mobile && zoomActive && focused === props.zoomedPane && props.active && focused !== null && !focusedIsPiGui
    ? (inputApis.current.get(focused) ?? null)
    : null

  return (
    <div ref={ref} style={{ position: 'absolute', inset: 0 }}>
      {mobile && keyBarTarget !== null && <KeyboardDock key={focused} target={focused && !inputPaused(focused) ? keyBarTarget : null} />}
      {panes.map(({ paneId, rect }) => {
        const meta = props.meta[paneId]
        const dead = props.deadCodes[paneId]
        const isEditor = meta?.kind === 'editor'
        const isPiGui = meta?.kind === 'pi' && props.piViews[paneId] === 'gui'
        // Terminal-only affordances are meaningless for app-local panes and
        // must not attach/resize the hidden PTY while a Pi GUI is selected.
        const noTerm = isEditor || isPiGui
        const surfaceNoun = noTerm ? 'pane' : 'session'
        const dot = paneDot(meta?.kind ?? 'shell', meta?.runState)
        const parkedText = parkedOverlayText(meta?.runState)
        const frozenEntry = props.frozen[paneId]
        const isFrozen = frozenEntry !== undefined
        const isZoomedPane = zoomActive && props.zoomedPane === paneId
        // Zoomed pane fills the stage; the others stay MOUNTED but hidden via
        // display:none (Pane's ResizeObserver early-returns at 0×0, so this fires
        // NO spurious pty resize — verified in Pane.sendResize).
        const box = isZoomedPane ? size : rect
        const header = paneHeaderPresentation({
          frozen: isFrozen,
          runState: meta?.runState,
          zoomed: isZoomedPane,
          rssKb: meta?.rssKb,
          growing: meta?.growing,
          width: box.w,
          paused: memoryPaused(paneId) && dead === undefined,
        })
        const hidden = zoomActive && !isZoomedPane
        return (
          <div key={paneId}
            className={'pane' + (focused === paneId ? ' focused' : '')}
            style={{ left: box.x, top: box.y, width: box.w, height: box.h,
              opacity: drag?.source === paneId ? 0.4 : 1,
              display: hidden ? 'none' : undefined, zIndex: isZoomedPane ? 2 : undefined }}
            onFocusCapture={(e) => {
              setFocused(paneId)
              const pairedPointer = pointerFocusRef.current.delete(paneId)
              const pairedMemoryPointer = memoryPointerFocusRef.current.delete(paneId)
              const keyboardArmed = keyboardFocusRef.current
              const userArmed = userFocusRef.current.delete(paneId) || keyboardArmed
              keyboardFocusRef.current = false
              if (shouldHintTerminalFocus(props.active, isTerminalTarget(paneId, e.target), userArmed)
                && !suppressedFocusRef.current.delete(paneId) && !pairedPointer) {
                props.onPaneFocus(paneId)
              }
              if (shouldResumeMemoryParked(
                props.active,
                isMemoryParkedTarget(e.target),
                keyboardArmed,
                pairedMemoryPointer,
              )) props.onPaneFocus(paneId)
            }}
            onPointerDownCapture={(e) => {
              setFocused(paneId)
              if (shouldHintTerminalFocus(props.active, isTerminalTarget(paneId, e.target), true)) {
                pointerFocusRef.current.add(paneId)
                props.onPaneFocus(paneId)
                requestAnimationFrame(() => pointerFocusRef.current.delete(paneId))
              }
              if (shouldResumeMemoryParked(
                props.active,
                isMemoryParkedTarget(e.target),
                e.isTrusted,
              )) {
                memoryPointerFocusRef.current.add(paneId)
                props.onPaneFocus(paneId)
                requestAnimationFrame(() => memoryPointerFocusRef.current.delete(paneId))
              }
            }}>
            <div className="pane-header"
              onDoubleClick={(e) => { if (!(e.target as HTMLElement).closest('button')) props.onToggleZoom(paneId) }}
              // Mobile: a SINGLE tap on the header zooms (spec §4 — the mosaic
              // tile is the tap target). A double-tap is not a phone gesture,
              // and the terminal body must stay untouched: a tap there is how
              // you focus and type.
              onClick={(e) => {
                if (!mobile) return
                if ((e.target as HTMLElement).closest('button')) return
                props.onToggleZoom(paneId)
              }}
              onContextMenu={(e) => {
                e.preventDefault()
                const b = ref.current?.getBoundingClientRect()
                if (!b) return
                setFocused(paneId)
                setMenu({ paneId, x: e.clientX - b.left, y: e.clientY - b.top })
              }}>
              <span className={'kind-dot ' + dot.cls} role="img" aria-label={dot.label} title={dot.label} />
              {inputPaused(paneId) && !memoryPaused(paneId) && !isEditor && <span role="status" className="pane-paused">Input paused</span>}
              {mobile && meta?.slot && <span className="pane-slot">#{meta.slot}</span>}
              <span className="pane-title">{mobile && meta?.slot ? meta.title.replace(/^#\d+ /, '') : meta?.title ?? paneId}</span>
              {header.showMemory && meta?.rssKb !== undefined &&
                <span className={'mem-tag' + (meta.growing ? ' growing' : '')}
                  title={meta.growing ? 'memory climbing (possible leak)' : 'child process memory'}>
                  {meta.growing ? '▲ ' : ''}{fmtMem(meta.rssKb)}
                </span>}
              {header.state && (
                <span className={`pane-state-badge ${header.state.kind}`} title={header.state.title}>
                  <Icon name={header.state.label === 'Paused' ? 'pause' : header.state.kind === 'zoomed' ? 'restore' : header.state.kind === 'attention' ? 'reload' : 'snowflake'} size={12} />
                  {header.state.label}{header.state.kind === 'zoomed' ? ` · ${chordLabel('zoom')}` : ''}
                </span>
              )}
              {meta?.isProtected === true && dead === undefined && (
                <span className="pane-state-badge protected" title="Protected from automatic suspension — the guardians will never park this pane">
                  <Icon name="preserve" size={12} />
                  Protected
                </span>
              )}
              <div className="pane-actions">
                {(!mobile || isZoomedPane) && piChatAvailable(meta, dead) &&
                  <button className="pane-view-toggle" aria-label={isPiGui ? 'Show Pi terminal' : 'Show Pi chat'}
                    title={isPiGui ? 'Switch to Terminal' : 'Switch to graphical Chat'}
                    onClick={() => props.onPiView(paneId, isPiGui ? 'terminal' : 'gui')}>
                    {isPiGui ? 'Terminal' : 'Chat'}
                  </button>}
                {!noTerm && dead === undefined && !isFrozen && props.hasPresetInputs && props.onPresetInputs &&
                  <button className="icon-btn pane-presets" aria-label="insert preset input" title="Insert preset input"
                    onClick={() => props.onPresetInputs?.(paneId)}><Icon name="preset" /></button>}
                <button className="icon-btn pane-move" aria-label="move pane" title="Drag to move pane"
                  onPointerDown={startPaneDrag(paneId)} style={{ cursor: 'grab', touchAction: 'none' }}><Icon name="move" /></button>
                <button className="icon-btn pane-more" aria-label="pane actions" title="Pane actions"
                  aria-haspopup="menu" aria-expanded={menu?.paneId === paneId}
                  onClick={(e) => openPaneMenu(paneId, e.currentTarget)}><Icon name="more" /></button>
              </div>
            </div>
            <div className="pane-body" ref={(el) => { if (el) bodyEls.current.set(paneId, el); else bodyEls.current.delete(paneId) }}>
              {isPiGui
                ? <PiPane session={paneId} portEpoch={props.portEpoch} paused={props.connected === false || memoryPaused(paneId)} />
                : isEditor
                ? (() => {
                    if (window.amber?.nativeTools === false) return <div className="editor-unavailable" role="note">
                      Open the Amber desktop app to view or edit this file. The pane stays in your layout.
                    </div>
                    const e = props.editors[paneId] ?? { path: null }
                    return <Suspense fallback={<div className="editor-loading">loading editor…</div>}>
                      <Editor paneId={paneId} path={e.path}
                        view={e.view ?? 'code'} outline={e.outline ?? false}
                        wrap={e.wrap ?? true}
                        active={props.active && !hidden} fontSize={props.fontSize}
                        onChangePath={props.onEditorPath}
                        onChangeViewState={props.onEditorViewState}
                        onDirtyChange={props.onEditorDirty}
                        onReady={props.onEditorReady}
                        onTitle={props.onPaneTitle} />
                    </Suspense>
                  })()
                : <Pane key={`${paneId}:${rebuild[paneId] ?? 0}`} session={paneId} kind={meta?.kind ?? 'shell'} epoch={props.epoch} portEpoch={props.portEpoch} activateSeq={activateSeq}
                    fontSize={props.fontSize} cwd={meta?.cwd ?? ''} onTitle={titleCbFor(paneId)} onSearchReady={searchReadyFor(paneId)}
                    readerMode={props.readerMode === true && props.active && focused === paneId && !hidden}
                    inputActive={props.active && !hidden && (!mobile || isZoomedPane)}
                    focusOnMount={props.active && !hidden && !isFrozen && initialPane === paneId && (!mobile || isZoomedPane)}
                    terminalLabel={[meta?.title || paneId, meta?.cwd].filter(Boolean).join(' · ')}
                    terminalRegistry={props.terminalRegistry} paused={inputPaused(paneId)} onInputReady={inputReadyFor(paneId)} runState={meta?.runState}
                    // A phone tile SCALES; only a zoomed pane reflows the
                    // shared pty (spec §2.4). Desktop always fits.
                    fitMode={mobile && props.zoomedPane !== paneId ? 'scale' : 'fit'} />}
              {!noTerm && findPane === paneId && !isFrozen && searchApis.current.get(paneId) &&
                <FindBar api={searchApis.current.get(paneId)!} focusSeq={findSeq} initialQuery={findInitial}
                  onClose={() => { setFindPane(null); setFindInitial(undefined); focusPane(paneId) }} />}
              {dead !== undefined &&
                <div className="dead-overlay">
                  <div className={'dead-badge ' + (dead === 0 ? 'ok' : 'err')}>
                    exited · code {dead}
                  </div>
                  <button className="dead-close" onClick={() => props.onClose(paneId)}>close session</button>
                </div>}
              {/* Inline freeze-note prompt (context-menu path). Above the terminal;
                  commits/cancels back into App's sidecar state. */}
              {notePane === paneId && !isFrozen &&
                <FreezeNoteInput noun={surfaceNoun}
                  onCommit={(note) => { freeze(paneId, note); setNotePane(null) }}
                  onCancel={() => setNotePane(null)} />}
              {/* Provider-specific resume confirmation. */}
              {reloadPane === paneId && meta && isAgentKind(meta.kind) && !isFrozen && (() => {
                const visibility = reloadAgentVisibility(agentOf(meta.kind), meta.claudeId ?? null)
                return (
                <div className="reload-claude-prompt" role="dialog" aria-label={`reload ${agentOf(meta.kind)}`}>
                  <div className="reload-claude-title">Reload {agentOf(meta.kind)} in this pane?</div>
                  <div className="reload-claude-sub">Clears the current line, then runs <code>{
                    meta.kind === 'codex' ? 'codex resume'
                      : meta.kind === 'opencode' ? 'opencode -s'
                        : meta.kind === 'hermes' ? 'hermes --resume'
                        : meta.kind === 'pi' ? 'pi --session'
                        : meta.kind === 'muse' ? 'muse resume'
                        : `${agentOf(meta.kind)} --resume`
                  }</code>.</div>
                  <div className="reload-claude-actions">
                    {visibility.resumeSaved && meta.claudeId && <button className="btn btn-accent" onClick={() => reloadClaude(paneId, meta.claudeId ?? null, meta.kind)}>
                      Resume saved <span className="reload-id">{meta.claudeId.slice(0, 8)}…</span>
                    </button>}
                    {visibility.pickSession && <button className="btn" onClick={() => reloadClaude(paneId, null, meta.kind)}
                      title={
                        meta.kind === 'grok' ? "resumes the most recent conversation in this folder"
                          : meta.kind === 'codex' ? "opens codex's session picker"
                            : meta.kind === 'opencode' ? "starts a fresh OpenCode session"
                              : meta.kind === 'hermes' ? "starts a fresh Hermes session"
                              : meta.kind === 'pi' ? "opens Pi's session picker"
                              : meta.kind === 'muse' ? "starts a fresh Muse session"
                              : "opens claude's own session list"
                      }>
                      Pick session…
                    </button>}
                    <button className="btn btn-ghost" onClick={() => setReloadPane(null)}>Cancel</button>
                  </div>
                </div>
                )})()}
              {/* Frozen (parked) overlay — reuses the dead-overlay visual language.
                  Intercepts ALL pointer events, so the terminal underneath is
                  unclickable (it stays MOUNTED and streaming). Suppressed when the
                  session has EXITED: death takes precedence (same z-index would
                  otherwise hide the exit code + close button under the note). The
                  header frozen badge still marks the pane as parked. */}
              {meta?.paused && dead === undefined &&
                <PausedOverlay key={meta.paused.since} info={meta.paused}
                  onResolve={(action, since) => props.onResolvePause?.(paneId, action, since)} />}
              {props.guardNotices?.[paneId] && !meta?.paused && dead === undefined &&
                <GuardNotice event={props.guardNotices[paneId]!} kind={meta?.kind ?? 'shell'} runState={meta?.runState}
                  onRaise={props.onSetMemoryLimit && ((mb) => props.onSetMemoryLimit?.(paneId, mb))}
                  onDismiss={() => props.onDismissNotice?.(paneId)} />}
              {isFrozen && !meta?.paused && dead === undefined &&
                <div className="frozen-overlay">
                  <div className="frozen-badge-lg" role="img" aria-label={`frozen ${surfaceNoun}`}><Icon name="snowflake" size={30} /></div>
                  <div className="frozen-note-text">{frozenEntry.note?.trim() || 'Frozen by you'}</div>
                  <button className="frozen-unfreeze btn-with-icon" aria-label={`unfreeze ${surfaceNoun}`}
                    onClick={() => props.onUnfreeze(paneId)}><Icon name="play" size={14} /> Unfreeze {surfaceNoun}</button>
                </div>}
              {parkedText && !isFrozen && !meta?.paused && dead === undefined &&
                <ParkedOverlay text={parkedText} active={props.active}
                  onResume={() => props.onPaneFocus(paneId)} />}
            </div>
          </div>
        )
      })}
      {/* No dividers or drop targets while a pane is zoomed — the others are hidden. */}
      {!zoomActive && hs.map((h, i) => (
        <div key={i} onPointerDown={startDrag(h.path, h.dir)}
          role="separator" tabIndex={0} aria-label="Resize panes"
          title="Resize with arrow keys. Enter equalizes. Home or End gives one side two thirds."
          aria-orientation={h.dir === 'h' ? 'vertical' : 'horizontal'}
          aria-valuemin={5} aria-valuemax={95}
          aria-valuenow={Math.round(100 * (ratioAt(props.tree, h.path) ?? .5))}
          onKeyDown={(e) => {
            const ratio = ratioAt(props.tree, h.path) ?? .5
            const next = e.key === 'Enter' ? .5 : e.key === 'Home' ? 1 / 3 : e.key === 'End' ? 2 / 3
              : e.key === (h.dir === 'h' ? 'ArrowLeft' : 'ArrowUp') ? ratio - .05
              : e.key === (h.dir === 'h' ? 'ArrowRight' : 'ArrowDown') ? ratio + .05 : null
            if (next === null) return
            e.preventDefault()
            e.stopPropagation()
            props.onSetRatio(h.path, next)
          }}
          className={'split-handle ' + h.dir}
          style={{ left: h.rect.x, top: h.rect.y, width: h.rect.w, height: h.rect.h }} />
      ))}
      {!zoomActive && hoverRect &&
        <div className="drop-zone"
          style={{ left: hoverRect.x, top: hoverRect.y, width: hoverRect.w, height: hoverRect.h }} />}
      {menu && (() => {
        // Clamp the menu box (approx dims) inside the stage so it never spills off.
        const MW = 236, MH = 400
        const x = Math.max(0, Math.min(menu.x, size.w - MW))
        const y = Math.max(0, Math.min(menu.y, size.h - MH))
        const paneId = menu.paneId
        const close = (): void => setMenu(null)
        const run = (fn: () => void) => (): void => { fn(); close() }
        const isZoomed = props.zoomedPane === paneId
        const isFrozen = props.frozen[paneId] !== undefined
        // Editor panes have no terminal, so no terminal refresh or selection.
        const menuMeta = props.meta[paneId]
        const menuKind = menuMeta?.kind
        const menuPiGui = menuKind === 'pi' && props.piViews[paneId] === 'gui'
        const menuHasTerm = menuKind !== 'editor' && !menuPiGui
        const menuNoun = menuKind === 'editor' ? 'pane' : 'session'
        const reload = menuMeta && isAgentKind(menuMeta.kind)
          ? reloadAgentVisibility(agentOf(menuMeta.kind), menuMeta.claudeId ?? null)
          : null
        if (menu.move) return (
          <div className="ctx-menu" role="menu" aria-label="Move to" style={{ left: x, top: y }}>
            {props.moveOptions?.map(({ label, target }, i) => (
              <button key={i} className="ctx-item" role="menuitem" disabled={props.connected === false}
                onClick={run(() => props.onMoveTo(paneId, target))}>{label}</button>
            ))}
          </div>
        )
        // Kind picker variant: every pane kind, for the requested direction.
        if (menu.split) {
          const dir = menu.split
          return (
            <div className="ctx-menu" role="menu" aria-label={dir === 'h' ? 'split right as' : 'split down as'}
              style={{ left: x, top: y }} onMouseDown={(e) => e.stopPropagation()}>
              {PANE_KIND_OPTIONS.filter((option) => window.amber?.nativeTools !== false || option.kind !== 'editor').map((option) => (
                <button key={option.kind} className="ctx-item ctx-kind" role="menuitem"
                  onClick={run(() => props.onSplit(paneId, dir, option.kind))}>
                  <span className={`kind-dot ${option.kind}`} />{option.label}
                </button>
              ))}
            </div>
          )
        }
        return (
          <div className="ctx-menu pane-menu" role="menu" aria-label="Pane actions" style={{ left: x, top: y }}
            onMouseDown={(e) => e.stopPropagation()}>
            {piChatAvailable(menuMeta, props.deadCodes[paneId]) && <button className="ctx-item" role="menuitem"
              onClick={run(() => props.onPiView(paneId, menuPiGui ? 'terminal' : 'gui'))}>
              <span>{menuPiGui ? 'Open terminal view' : 'Open graphical view'}</span>
            </button>}
            {menuHasTerm && <button className="ctx-item" role="menuitem" onClick={run(() =>
              setRebuild((value) => ({ ...value, [paneId]: (value[paneId] ?? 0) + 1 })))}>
              <Icon name="refresh" /><span>Refresh terminal</span>
            </button>}
            {menuHasTerm && reload?.show && menuMeta && <button className="ctx-item" role="menuitem" onClick={run(() => setReloadPane(paneId))}>
              <Icon name="reload" /><span>Reload {agentOf(menuMeta.kind)}…</span>
            </button>}
            <button className="ctx-item" role="menuitem" onClick={run(() => props.onSetTitle(paneId))}>
              <Icon name="edit" /><span>{menuMeta?.friendlyTitle ? 'Edit friendly title…' : 'Set friendly title…'}</span>
            </button>
            {props.moveOptions && (menuKind !== 'editor' || window.amber.nativeTools !== false) &&
              <button className="ctx-item" role="menuitem" disabled={props.connected === false}
                onClick={() => setMenu({ ...menu, move: true })}>
                <Icon name="move" /><span>Move to…</span>
              </button>}
            {menuHasTerm && <div className="ctx-sep" />}
            <button className="ctx-item" role="menuitem"
              onClick={() => setMenu({ paneId, x: menu.x, y: menu.y, split: 'h' })}>
              <Icon name="split-right" /><span>Split right…</span>
            </button>
            <button className="ctx-item" role="menuitem"
              onClick={() => setMenu({ paneId, x: menu.x, y: menu.y, split: 'v' })}>
              <Icon name="split-down" /><span>Split down…</span>
            </button>
            <div className="ctx-sep" />
            <button className="ctx-item" role="menuitem" onClick={run(() => props.onToggleZoom(paneId))}>
              <Icon name={isZoomed ? 'restore' : 'maximize'} /><span>{isZoomed ? 'Restore pane' : 'Zoom pane'}</span>
            </button>
            {/* Touch copy/paste (spec §8). A phone has no copy chord and
                xterm's own touch selection is not good enough to build on, so
                the long-press menu — which is already the touch gesture for
                this pane — carries them. Mobile-only: the desktop has chords
                and a real selection, and these rows would be clutter. */}
            {mobile && menuHasTerm && (() => {
              const api = searchApis.current.get(paneId)
              if (!api) return null
              return (
                <>
                  <div className="ctx-sep" />
                  <button className="ctx-item" role="menuitem" onClick={run(() => {
                    const sel = api.copySelection()
                    if (sel) window.amber.clipboardWrite(sel)
                  })}>Copy selection</button>
                  <button className="ctx-item" role="menuitem" onClick={run(() => {
                    // Reads the system clipboard through the same bridge the
                    // paste chord uses; on the web build that is
                    // navigator.clipboard, which needs this user gesture.
                    if (api.pasteClipboard) void api.pasteClipboard()
                    else void window.amber.clipboardRead().then((t) => { if (t) api.paste(t) }).catch(() => {})
                  })}>Paste</button>
                </>
              )
            })()}
            {menuHasTerm && <>
              <div className="ctx-sep" />
              {props.onPresetInputs && props.deadCodes[paneId] === undefined && !isFrozen && <button className="ctx-item" role="menuitem"
                onClick={run(() => props.onPresetInputs?.(paneId))}><span>Insert preset input…</span></button>}
              {props.onBookmark && <button className="ctx-item" role="menuitem" onClick={run(() => {
                const excerpt = searchApis.current.get(paneId)?.captureBookmark() ?? ''
                props.onBookmark?.(paneId, excerpt)
              })}><span>Bookmark position</span></button>}
              {props.onExportHandoff && <button className="ctx-item" role="menuitem" onClick={run(() => props.onExportHandoff?.(paneId))}>
                <span>Export handoff…</span>
              </button>}
            </>}
            {isFrozen
              ? <button className="ctx-item" role="menuitem" onClick={run(() => props.onUnfreeze(paneId))}>
                  <Icon name="play" /><span>Unfreeze {menuNoun}</span>
                </button>
              : <button className="ctx-item" role="menuitem" onClick={run(() => setNotePane(paneId))}>
                  <Icon name="snowflake" /><span>Freeze {menuNoun}…</span>
                </button>}
            {menuMeta && menuKind !== 'editor' && menuKind !== 'browser' && props.onProtect && props.onUnprotect && (
              menuMeta.isProtected
                ? <button className="ctx-item" role="menuitem" onClick={run(() => props.onUnprotect?.(paneId))}>
                    <Icon name="preserve" /><span>Unprotect {menuNoun}</span>
                  </button>
                : <button className="ctx-item" role="menuitem" onClick={run(() => props.onProtect?.(paneId))}>
                    <Icon name="preserve" /><span>Protect {menuNoun}</span>
                  </button>
            )}
            {menuMeta && menuKind !== 'editor' && props.onMemoryLimit && props.deadCodes[paneId] === undefined &&
              <button className="ctx-item" role="menuitem" disabled={props.connected === false}
                onClick={run(() => props.onMemoryLimit?.(paneId))}>
                <Icon name="memory" /><span>Memory limit…</span>
              </button>}
            <button className="ctx-item" role="menuitem"
              onClick={run(() => {
                // Swallow a rejection (clipboard perms) — no unhandled promise rejection.
                navigator.clipboard?.writeText(props.meta[paneId]?.cwd ?? '').catch(() => {})
              })}><Icon name="folder" /><span>Copy working directory</span></button>
            <div className="ctx-sep" />
            <button className="ctx-item danger" role="menuitem" onClick={run(() => props.onClose(paneId))}>
              <Icon name="close" /><span>Close {menuNoun}</span>
            </button>
          </div>
        )
      })()}
    </div>
  )
}
