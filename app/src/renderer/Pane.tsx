import { memo, useEffect, useRef, useState } from 'react'
import { Terminal } from '@xterm/xterm'
import { FitAddon } from '@xterm/addon-fit'
import { WebglAddon } from '@xterm/addon-webgl'
import { altScrollKeys, takeWholeLines, touchAxisLock, FLICK_DECAY, FLICK_MIN_LINES, MAX_ALT_KEYS } from './touchInput'
import { keyboardInset, keyboardOpen, terminalLift } from './keyboardViewport'
import { SearchAddon } from '@xterm/addon-search'
import '@xterm/xterm/css/xterm.css'
import { appChord } from './keys'
import { takeReplay } from './replay'
import { decodeOsc52Payload } from './osc'
import { KeyboardInputModeTracker, shiftEnterSequence } from './terminalKeys'
import { ReplayQueue } from './replayQueue'
import { installTerminalUnicode } from './terminalUnicode'
import { loadOptionalWebgl } from './terminalRenderer'
import { installTerminalImages, trimLeadingPartialGraphics } from './terminalImages'
import { installTerminalClipboard } from './terminalClipboard'
import { isLiveTuiRunState, settleReplayedModes } from '../shared/terminalModes'
import { externalHttpUrl } from '../shared/externalLink'
import { settleReplayForRunState } from './terminalModes'

// Imperative scrollback-search handle handed to the chrome (the find bar in
// SplitView) via `onSearchReady`. Search execution stays outside React — the
// bar only calls these; the addon owns match state + decorations.
export interface SearchApi {
  // `incremental` (findNext only) expands the current match while typing so the
  // view doesn't jump to the NEXT match on every keystroke; Enter/buttons omit it.
  findNext(q: string, opts?: { incremental?: boolean }): boolean
  findPrevious(q: string): boolean
  clear(): void
  onResults(cb: (r: { resultIndex: number; resultCount: number }) => void): void
  // Type raw text into the pane's pty (as if the user typed it). Used by the
  // skip-permissions chord in SplitView. No-op until the port is wired.
  insert(text: string): void
  // The current terminal selection (empty string if nothing selected) — for the
  // copy chord.
  excerpt?(): string
  copySelection(): string
  // Selected text, or a small semantic anchor around the live cursor.
  captureBookmark(): string
  // Paste through xterm's onData → port, honoring negotiated paste mode and
  // protecting Pi pastes even when its startup mode was evicted from backlog.
  paste(text: string): void
  /** Read image or text data through the pane's clipboard policy. */
  pasteClipboard?(): Promise<void>
}

/**
 * Imperative input handle for the on-screen key bar (spec §5). The bar lives in
 * `SplitView` chrome, outside this component, and must reach the SAME port
 * `term.onData` writes to — never a second transport.
 */
/**
 * How a pane reacts to its container's size.
 *
 * `'fit'` — reflow the pty to the container (every desktop pane, and a phone
 * pane the user has zoomed to full screen).
 *
 * `'scale'` — keep the pty's current grid and CSS-scale the rendered terminal
 * into the container. This exists because a pty's winsize is SHARED with the
 * desktop and every other client: an unzoomed mosaic tile on a 390px phone is
 * ~180px wide, and fitting it reflowed a real session to **13 columns** —
 * measured, not hypothetical — which wrecks an agent TUI for whoever is
 * sitting at the desk. A tile is for looking at; only a zoomed pane earns the
 * right to reflow (spec §2.4).
 */
export type FitMode = 'fit' | 'scale'

export interface InputApi {
  send(data: string): void
  /** Application cursor-key mode: decides SS3 vs CSI arrows. */
  ownsInput?(element: EventTarget | null): boolean
  appMode(): boolean
  focus(): void
  /** Paste the remote clipboard (image or text) into this pane. */
  paste?: () => void
  /** Bytes for Shift+Enter in this pane's negotiated keyboard encoding. */
  shiftEnter?: () => string
}

// Search decoration colors. Like XTERM_THEME, the addon can't read CSS vars, so
// these MIRROR theme.css tokens (--accent #7c6cff and a lighter active variant).
// Colors must be 6-digit #RRGGBB (the addon rejects alpha) — the match fill is a
// muted violet that keeps the glyph legible; the active match is the full accent.
const SEARCH_DECORATIONS = {
  matchBackground: '#3d3563',
  matchBorder: '#7c6cff',
  matchOverviewRuler: '#7c6cff',
  activeMatchBackground: '#7c6cff',
  activeMatchBorder: '#b3a8ff',
  activeMatchColorOverviewRuler: '#b3a8ff',
}

// xterm palette — kept in sync with theme.css tokens (Terminal can't read CSS
// vars at construction). background matches --bg so the pane body blends with
// the header/chrome; cursor + selection use the violet accent.
const FONT_STACK =
  "'JetBrains Mono','SF Mono','Menlo','Monaco','DejaVu Sans Mono','Consolas',monospace"
const XTERM_THEME = {
  background: '#0c0c0f',
  foreground: '#e6e6ec',
  cursor: '#7c6cff',
  cursorAccent: '#0c0c0f',
  selectionBackground: 'rgba(124,108,255,0.30)',
  black: '#1b1b22',
  red: '#ff5c5c',
  green: '#52d273',
  yellow: '#ffb454',
  blue: '#4d9fff',
  magenta: '#7c6cff',
  cyan: '#4dd6c8',
  white: '#c8c8d2',
  brightBlack: '#64646f',
  brightRed: '#ff7b7b',
  brightGreen: '#78e094',
  brightYellow: '#ffc879',
  brightBlue: '#78b6ff',
  brightMagenta: '#9d90ff',
  brightCyan: '#79e2d6',
  brightWhite: '#f4f4f8',
}

// Memoized: SplitView re-renders on every drag-hover mousemove. `session`/
// `epoch` are primitives, so memo keeps a drag from reconciling every terminal
// (honors "xterm instances live outside React reconciliation").
// Focus is tracked by SplitView via `focusin` on the wrapper; nothing here.
export const Pane = memo(function Pane(
  {
    session, kind, terminalRegistry, readerMode = false, inputActive = true, focusOnMount = true,
    terminalLabel, paused = false, runState, epoch, portEpoch, activateSeq, fontSize, cwd,
    onTitle, onSearchReady, onInputReady, fitMode = 'fit',
  }: {
    session: string
    kind: string
    terminalRegistry?: Map<string, SearchApi> | undefined
    terminalLabel?: string
    readerMode?: boolean
    inputActive?: boolean
    focusOnMount?: boolean
    paused?: boolean
    runState?: string | undefined
    epoch: number
    portEpoch: number
    activateSeq: number
    fontSize: number
    cwd: string
    onTitle?: (title: string) => void
    onSearchReady?: (api: SearchApi) => void
    onInputReady?: (api: InputApi) => void
    fitMode?: FitMode
  },
): JSX.Element {
  const containerRef = useRef<HTMLDivElement>(null)
  const hostRef = useRef<HTMLDivElement>(null)
  // Floating "Open" button state: shown when the current selection resolves to a
  // real path (main-process stat). `path` is the abs path revealed on click.
  const [openBtn, setOpenBtn] = useState<{ x: number; y: number; path: string } | null>(null)
  const [reviewing, setReviewing] = useState(false)
  const [touchPaste, setTouchPaste] = useState<{ left: number; top: number; paste: () => Promise<void> } | null>(null)
  const pasteButton = useRef<HTMLButtonElement>(null)
  useEffect(() => {
    if (!touchPaste) return
    const dismiss = (): void => setTouchPaste(null)
    const outside = (e: PointerEvent): void => {
      if (e.target !== pasteButton.current) dismiss()
    }
    const escape = (e: KeyboardEvent): void => {
      if (e.key !== 'Escape') return
      e.preventDefault()
      e.stopPropagation()
      dismiss()
    }
    window.addEventListener('pointerdown', outside, true)
    window.addEventListener('keydown', escape, true)
    window.addEventListener('blur', dismiss)
    window.addEventListener('resize', dismiss)
    return () => {
      window.removeEventListener('pointerdown', outside, true)
      window.removeEventListener('keydown', escape, true)
      window.removeEventListener('blur', dismiss)
      window.removeEventListener('resize', dismiss)
    }
  }, [touchPaste])
  useEffect(() => setTouchPaste(null), [session, paused, portEpoch, inputActive, runState])
  const [clipboardError, setClipboardError] = useState<string | null>(null)
  // Latest pointer position (container-relative) from the selection's mouseup —
  // where the button anchors. cwd (for relative-path resolution) lives in a ref
  // so it stays fresh without re-running the once-only [session] mount effect.
  const ptrRef = useRef<{ x: number; y: number }>({ x: 0, y: 0 })
  const cwdRef = useRef(cwd)
  cwdRef.current = cwd
  const termRef = useRef<Terminal | null>(null)
  const inputGeneration = useRef(0)
  const refit = useRef<() => void>(() => {})
  const pausedRef = useRef(paused)
  pausedRef.current = paused
  useEffect(() => {
    inputGeneration.current++
    if (termRef.current) termRef.current.options.disableStdin = paused
    if (!paused) refit.current()
  }, [paused, portEpoch])
  useEffect(() => { inputGeneration.current++ }, [inputActive])
  useEffect(() => {
    // The terminal owns its accessibility tree. Only the selected foreground
    // pane opts in, so background tabs never compete for announcements.
    const term = termRef.current
    if (!term) return
    if (term.options.screenReaderMode !== readerMode) term.options.screenReaderMode = readerMode
    term.textarea?.setAttribute?.('aria-label', 'Terminal ' + (terminalLabel || session))
  }, [session, readerMode, terminalLabel])
  const fitRef = useRef<FitAddon | null>(null)
  const portRef = useRef<MessagePort | null>(null)
  // Latest values read inside the once-registered mount effect without making
  // them effect deps (which would recreate the terminal). `fontSize` seeds the
  // constructor; `onTitle` receives OSC-2 title changes; `onSearchReady` receives
  // the imperative search handle once the addon is loaded.
  const fontSizeRef = useRef(fontSize)
  fontSizeRef.current = fontSize
  const onTitleRef = useRef(onTitle)
  onTitleRef.current = onTitle
  const onSearchReadyRef = useRef(onSearchReady)
  onSearchReadyRef.current = onSearchReady
  const onInputReadyRef = useRef(onInputReady)
  onInputReadyRef.current = onInputReady
  const hostGrid = useRef<{ cols: number; rows: number }>()
  const rescale = useRef<() => void>(() => {})
  const fitModeRef = useRef(fitMode)
  fitModeRef.current = fitMode
  const kindRef = useRef(kind)
  kindRef.current = kind
  // The daemon's fallback state can change without replacing this terminal.
  const piClipboardRef = useRef(false)
  piClipboardRef.current = kind === 'pi' && runState !== 'shell-fallback'
  // Every terminal can receive a host file path, including shells and agent
  // fallbacks. Never queue input into a suspended supervisor. The server also
  // verifies that the target daemon session is still alive.
  const imagePasteRef = useRef(false)
  imagePasteRef.current = !paused && runState !== 'suspended'
  // The backlog handler reads the current supervision phase after replay.
  const runStateRef = useRef(runState)
  runStateRef.current = runState
  // True once this Pane has consumed one Attach backlog. A LATER backlog is a
  // RE-attach replay of history the terminal already shows, so it must clear
  // first — see the `term.reset()` in the port handler. Deliberately not armed
  // for the first attach of the pane's life: a `.amberws` load stages replay
  // bytes into the terminal BEFORE the port is wired, and clearing would wipe
  // exactly the history that load exists to restore.
  const attachedOnceRef = useRef(false)
  // Re-acquire the pane's MessagePort. Points at the live mount-effect closure;
  // called when the client utilityProcess restarts (portEpoch) and the old port
  // is dead.
  const acquireRef = useRef<() => void>(() => {})
  // The mount effect's ReplayQueue, shared with the run-state transition
  // effect below so a transition settle can be ordered behind an
  // in-flight sliced replay instead of landing mid-write.
  const replayQueueRef = useRef<ReplayQueue | null>(null)

  useEffect(() => {
    const host = hostRef.current
    if (!host) return
    const term = new Terminal({
      convertEol: false,
      fontFamily: FONT_STACK,
      fontSize: fontSizeRef.current,
      lineHeight: 1.15,
      theme: XTERM_THEME,
      cursorBlink: true,
      disableStdin: pausedRef.current,
      screenReaderMode: readerMode,
      allowProposedApi: true,
      // xterm's default OSC 8 handler opens a BLANK window and navigates it
      // afterwards, so the host never sees the url at open time. Open with the
      // url instead: Electron's main process routes it to the default browser,
      // a real browser opens a tab. Same confirm prompt as xterm's default (a
      // hyperlink's text can hide its target).
      linkHandler: {
        activate: (_event, uri) => {
          const url = externalHttpUrl(uri)
          if (!url) return
          if (!confirm(`Do you want to navigate to ${url}?\n\nWARNING: This link could potentially be dangerous`)) return
          window.open(url, '_blank', 'noopener,noreferrer')
        },
      },
    })
    const fit = new FitAddon()
    installTerminalUnicode(term)
    term.open(host)
    // Inline images (Kitty graphics): what Codex's image preview draws with.
    const images = installTerminalImages(term)
    term.textarea?.setAttribute?.('aria-label', 'Terminal ' + (terminalLabel || session))
    // Web-only: `pasteImage` is absent on desktop, where Ctrl-V reaches the
    // agent natively. `sendRaw` is the `^V` fallback when a remote clipboard
    // read fails — same `port` binding every keystroke uses (closure runs
    // after `port` below is initialized, like `insert`).
    const uploadImage = window.amber.pasteImage
    const clipboard = installTerminalClipboard(term, host, {
      isPi: () => piClipboardRef.current,
      isImagePasteTarget: () => imagePasteRef.current,
      ...(uploadImage ? { pasteImage: (file: File) => uploadImage(session, file) } : {}),
      // Web only: mobile browsers often deny the async clipboard read; the
      // prompt accepts a native long-press paste instead (legacy phone UI).
      ...(uploadImage ? { promptForText: () => window.prompt('Paste text to send:') } : {}),
      sendRaw: (data) => port?.postMessage({ data: new TextEncoder().encode(data) }),
      readText: () => window.amber.clipboardRead(),
      generation: () => inputGeneration.current,
      onError: setClipboardError,
    })
    term.loadAddon(fit)
    // WebGL is the fast path on hardware GL, but pathologically slow on
    // SwiftShader — under software GL, use xterm's default DOM renderer.
    if (!window.amber.softwareGl) {
      const webgl = new WebglAddon()
      webgl.onContextLoss(() => webgl.dispose())
      loadOptionalWebgl(term, webgl)
    }
    // Scrollback search. Decorations are passed on EVERY call (not just for the
    // highlight): the addon fires onDidChangeResults only when decorations are
    // enabled, so the ordinal would go stale otherwise. The handle is imperative
    // — the find bar (React chrome) drives it without touching the Terminal.
    const search = new SearchAddon()
    term.loadAddon(search)
    let resultsCb: ((r: { resultIndex: number; resultCount: number }) => void) | null = null
    const resultsSub = search.onDidChangeResults((r) => resultsCb?.(r))
    const terminalApi: SearchApi = {
      findNext: (q, opts) => search.findNext(q, { decorations: SEARCH_DECORATIONS, incremental: opts?.incremental ?? false }),
      findPrevious: (q) => search.findPrevious(q, { decorations: SEARCH_DECORATIONS }),
      clear: () => search.clearDecorations(),
      onResults: (cb) => { resultsCb = cb },
      // Reads the live `port` binding (reassigned on wire/re-acquire), same as
      // term.onData below — so it targets the current pty even after a reconnect.
      insert: (text) => port?.postMessage({ data: new TextEncoder().encode(text) }),
      copySelection: clipboard.copySelection,
      excerpt: () => {
        const selected = term.getSelection()
        if (selected) return selected.slice(0, 16000)
        const buffer = term.buffer.active
        const lines: string[] = []
        const end = Math.min(buffer.viewportY + term.rows, buffer.length)
        for (let i = Math.max(0, end - 100); i < end; i++) {
          lines.push(buffer.getLine(i)?.translateToString(true) ?? '')
        }
        return lines.join('\n').trimEnd().slice(-16000)
      },
      captureBookmark: () => {
        const selection = term.getSelection().trim()
        if (selection) return selection.slice(0, 500)
        const buffer = term.buffer.active
        const cursor = buffer.baseY + buffer.cursorY
        const lines: string[] = []
        for (let row = Math.max(0, cursor - 2); row <= cursor; row += 1) {
          const text = buffer.getLine(row)?.translateToString(true).trimEnd()
          if (text) lines.push(text)
        }
        return lines.join('\n').slice(0, 500)
      },
      paste: clipboard.paste,
      pasteClipboard: clipboard.pasteClipboard,
    }
    onSearchReadyRef.current?.(terminalApi)
    terminalRegistry?.set(session, terminalApi)

    // OSC 52 clipboard writes: a TUI sets the system clipboard by emitting
    // ESC ] 52 ; <sel> ; <base64> BEL. Claude Code's select-to-copy uses this.
    // xterm.js ignores OSC 52 by default, so route it to the same clipboard
    // bridge as the copy chord. decodeOsc52Payload returns null for a "?" READ
    // request (denied — no clipboard exfiltration) or malformed data. We own
    // OSC 52, so always return true (consume it). Disposed with the Terminal.
    term.parser.registerOscHandler(52, (data) => {
      const text = decodeOsc52Payload(data)
      if (text) window.amber.clipboardWrite(text)
      return true
    })

    // Keep xterm's initial 80 × 24 until the first host geometry arrives.
    // Fitting a tile on mount wrapped its replay at as few as six columns.
    if (fitModeRef.current === 'fit') fit.fit()
    termRef.current = term
    fitRef.current = fit

    // Workspace-load scrollback replay (single-shot). A freshly created session
    // has empty daemon backlog, so writing the saved history here — before the
    // live port is wired — yields display-correct ordering (history, then live
    // output). Settle the replayed modes (same hazard as an Attach backlog):
    // this terminal is brand-new, so no live TUI can own them yet.
    const replay = takeReplay(session)
    if (replay) { term.write(replay); settleReplayedModes(term, undefined) }

    let port: MessagePort | null = null
    let wired = false
    const keyboardMode = new KeyboardInputModeTracker()
    // All port output funnels through one ordered queue: replay frames are
    // sliced and parsed one write callback at a time, live output waits
    // behind them, and a tagged delivery is acknowledged to the router only
    // after xterm has parsed its last slice (never after disposal).
    const replayQueue = new ReplayQueue(
      {
        write: (data, done) => term.write(data, done),
        feedKeys: (data) => keyboardMode.feed(data),
        resetTerminal: () => {
          term.reset()
          images?.reset()
          keyboardMode.reset()
        },
        settle: () => settleReplayForRunState(term, runStateRef.current),
      },
      {
        trimLeadingGraphics: trimLeadingPartialGraphics,
        onParsed: (generation, deliveryId) => port?.postMessage({ generation, deliveryId, parsed: true }),
      },
    )
    replayQueueRef.current = replayQueue

    // App chords (Cmd on mac / Ctrl+Shift on Linux) must not be sent to the
    // pty — return false so xterm neither renders nor forwards them; the event
    // still bubbles to the window handlers in App/SplitView.
    // Preserve the browser's Shift modifier. A supervised Pi pane is known by
    // kind; a Pi launched later from a shell pane is detected from the live
    // Kitty/modifyOtherKeys negotiation it writes to the terminal.
    term.attachCustomKeyEventHandler((e) => {
      if (pausedRef.current) return false
      // Checked BEFORE the keydown gate and preventDefault'd: returning false
      // only skips xterm's keydown path, it does not stop the event, so the
      // browser's follow-up keypress would make xterm emit a bare CR right after
      // our custom sequence — newline inserted, then submitted anyway.
      if (e.key === 'Enter' && e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey) {
        if (e.type === 'keydown') port?.postMessage({
          data: new TextEncoder().encode(shiftEnterSequence(kind, keyboardMode.current)),
        })
        e.preventDefault()
        return false
      }
      // Remote image paste (web agent panes): consume Ctrl-V so xterm neither
      // forwards a bare `^V` nor lets the browser fire a second paste — the
      // handler reads the remote clipboard itself.
      if (clipboard.handleKeyDown(e)) {
        e.preventDefault()
        return false
      }
      if (e.type !== 'keydown') return true
      if (e.key === 'Escape') setOpenBtn(null) // dismiss the Open button; still goes to pty
      if (appChord(e)) return false
      return true
    })

    /**
     * Scale mode: fit the terminal's RENDERED pixels into the host with a CSS
     * transform, leaving the pty's grid alone. Measured cause for this
     * existing: an unzoomed mosaic tile on a 390px phone is ~180px wide, and
     * fitting it reflowed a live session to 13 columns — and a pty's winsize
     * is shared with the desktop, so that lands on whoever is at the desk.
     */
    const applyScale = (): void => {
      const el = term.element
      if (!el) return
      if (fitModeRef.current !== 'scale') {
        el.style.transform = ''
        el.style.transformOrigin = ''
        el.style.width = ''
        return
      }
      const grid = hostGrid.current
      if (grid && (term.cols !== grid.cols || term.rows !== grid.rows)) term.resize(grid.cols, grid.rows)
      const screen = el.querySelector('.xterm-screen') as HTMLElement | null
      const w = screen?.offsetWidth || el.scrollWidth
      const h = screen?.offsetHeight || el.scrollHeight
      if (w === 0 || h === 0 || host.clientWidth === 0 || host.clientHeight === 0) return
      el.style.width = w + 'px'
      const k = Math.min(host.clientWidth / w, host.clientHeight / h, 1)
      el.style.transformOrigin = 'top left'
      el.style.transform = `scale(${k})`
    }

    rescale.current = applyScale

    /**
     * Is the soft keyboard (or any other browser-owned overlay) currently
     * eating part of the viewport?
     *
     * `visualViewport.height` shrinks when the on-screen keyboard opens while
     * `innerHeight` does not, so the difference is the discriminator. A real
     * orientation change moves BOTH, which is why it still re-fits.
     */
    const isKeyboardOpen = (): boolean => {
      const viewport = window.visualViewport
      return keyboardOpen(
        window.innerHeight,
        viewport?.height ?? null,
        viewport?.offsetTop ?? 0,
        viewport?.scale ?? 1,
      )
    }

    const sendResize = (): void => {
      // A collapsed host (window crushed below the chrome's own height) makes
      // FitAddon clamp to its 2x1 floor; posting that would SIGWINCH every pty
      // to 1 row and make each program repaint its whole screen. The size is
      // not real — skip it and let the next non-degenerate fire carry the truth.
      if (host.clientWidth === 0 || host.clientHeight === 0) return
      // Scale mode never touches the shared pty geometry.
      if (fitModeRef.current === 'scale') {
        applyScale()
        return
      }
      // Spec §3: opening the soft keyboard must NEVER re-fit the pty. The
      // naive path (bind height to visualViewport) flaps the grid every time
      // the keyboard opens or closes, and on an agent TUI that is a full
      // repaint each way — plus, with a borrow active, a Resize over the wire
      // each way. Keep the rows we have; the container scrolls the cursor row
      // above the keyboard instead.
      if (isKeyboardOpen()) return
      try { fit.fit() } catch { /* host has zero size mid-layout; ignore */ }
      port?.postMessage({ resize: { cols: term.cols, rows: term.rows } })
    }
    const ro = new ResizeObserver(() => sendResize())
    ro.observe(host)

    // With rows pinned (above), the keyboard would otherwise cover the prompt.
    // Move the already-rendered terminal pixels just far enough to keep xterm's
    // cursor above BOTH the keyboard and the key bar. A transform is
    // load-bearing here: unlike the old paddingBottom implementation it changes
    // no observed box size, so keyboard close cannot trigger FitAddon and send
    // a fake PTY Resize.
    const onViewport = (): void => {
      if (fitModeRef.current === 'scale') return
      const viewport = window.visualViewport
      if (!viewport) return
      const inset = keyboardInset(window.innerHeight, viewport.height, viewport.offsetTop, viewport.scale)
      if (inset === 0) {
        host.style.transform = ''
        host.classList.remove('keyboard-lifted')
        return
      }
      if (term.buffer.active.viewportY < term.buffer.active.baseY) {
        host.style.transform = ''
        return
      }
      const screen = term.element?.querySelector('.xterm-screen') as HTMLElement | null
      const cellHeight = (screen?.offsetHeight ?? 0) / Math.max(1, term.rows)
      const dockHeight = document.querySelector<HTMLElement>('.key-bar-dock')?.offsetHeight ?? 0
      const hostTop = containerRef.current?.getBoundingClientRect().top ?? host.getBoundingClientRect().top
      const lift = terminalLift({
        hostTop,
        cursorRow: term.buffer.active.cursorY,
        cellHeight,
        visibleBottom: viewport.offsetTop + viewport.height,
        dockHeight,
      })
      host.style.transform = lift > 0 ? `translate3d(0, -${lift}px, 0)` : ''
      host.classList.toggle('keyboard-lifted', lift > 0)
    }
    window.visualViewport?.addEventListener('resize', onViewport)
    window.visualViewport?.addEventListener('scroll', onViewport)
    onViewport()
    const focus = (): void => term.focus()

    // Input goes to whatever the CURRENT port is. Registered ONCE — re-running it
    // per (re)acquire would stack handlers and double-send every keystroke.
    let refreshingKeyboard = false
    term.onData((s) => {
      // A local keyboard refresh isn't a change of terminal focus for the TUI.
      if (refreshingKeyboard && (s === '\x1b[O' || s === '\x1b[I')) return
      if (!pausedRef.current) port?.postMessage({ data: new TextEncoder().encode(s) })
    })

    // Key-bar handle: the same `port` every keystroke uses, so a bar press is
    // indistinguishable from a keyboard press downstream.
    onInputReadyRef.current?.({
      ownsInput: (element) => element === term.textarea,
      send: (data) => { if (!pausedRef.current) port?.postMessage({ data: new TextEncoder().encode(data) }) },
      appMode: () => term.modes.applicationCursorKeysMode,
      focus: () => term.focus(),
      paste: () => { void clipboard.pasteClipboard() },
      shiftEnter: () => shiftEnterSequence(kindRef.current, keyboardMode.current),
    })

    // ---- touch scrolling (spec §5) --------------------------------------
    //
    // Capability-gated, not host-gated — a touch laptop gets it too.
    const coarse = window.matchMedia?.('(pointer: coarse)').matches ?? false
    let touch: { fingers: number; x: number; y: number; last: number; acc: number; axis: 'x' | 'y' | null; t: number; v: number } | null = null
    let flick = 0
    let flickAcc = 0
    let flickTimer: number | null = null

    const cellPx = (): number => {
      const scr = term.element?.querySelector('.xterm-screen') as HTMLElement | null
      return (scr?.getBoundingClientRect().height ?? 0) / term.rows
    }
    const onAltScreen = (): boolean => term.buffer.active.type === 'alternate'
    const claudeFullscreen = (): boolean => kindRef.current === 'claude' && onAltScreen()
    const reportsWheel = (): boolean => {
      const mode = term.modes.mouseTrackingMode
      return mode === 'vt200' || mode === 'drag' || mode === 'any'
    }
    // Positive `lines` scrolls DOWN (towards newer output), matching wheel sign.
    const scrollLines = (lines: number, point?: Pick<Touch, 'clientX' | 'clientY'>): void => {
      if (!lines) return
      if (!onAltScreen()) {
        term.scrollLines(lines)
        return
      }
      const claude = kindRef.current === 'claude'
      if (point && (claude || touch?.fingers === 2) && reportsWheel()) {
        // Fullscreen agents can use wheel reports to scroll their transcripts.
        // Let xterm encode the reports in the negotiated mouse mode.
        const element = term.element
        const count = Math.min(Math.abs(lines), MAX_ALT_KEYS)
        for (let i = 0; i < count; i++) {
          element?.dispatchEvent(new WheelEvent('wheel', {
            clientX: point.clientX, clientY: point.clientY,
            deltaMode: WheelEvent.DOM_DELTA_LINE, deltaY: Math.sign(lines), cancelable: true,
          }))
        }
        return
      }
      // Claude uses arrows for prompt history. PgUp/PgDn cover mouse-disabled mode.
      if (claude) return
      const keys = altScrollKeys(lines, term.modes.applicationCursorKeysMode)
      if (keys) port?.postMessage({ data: new TextEncoder().encode(keys) })
    }
    const stopFlick = (): void => {
      if (flickTimer !== null) cancelAnimationFrame(flickTimer)
      flickTimer = null
      flick = 0
      flickAcc = 0
    }
    const runFlick = (): void => {
      flickTimer = null
      if (Math.abs(flick) < FLICK_MIN_LINES) {
        flick = 0
        flickAcc = 0
        return
      }
      flickAcc += flick
      const { whole, rest } = takeWholeLines(flickAcc)
      flickAcc = rest
      if (whole) scrollLines(whole)
      flick *= FLICK_DECAY
      flickTimer = requestAnimationFrame(runFlick)
    }
    // Use the midpoint so changes in distance between the fingers don't move
    // the terminal. Both contacts must have started in this pane.
    const touchPoint = (touches: TouchList): Pick<Touch, 'clientX' | 'clientY'> | null => {
      const first = touches[0]
      if (!first || !host.contains(first.target as Node)) return null
      if (touches.length === 1) return first
      const second = touches[1]
      if (touches.length !== 2 || !second || !host.contains(second.target as Node)) return null
      return { clientX: (first.clientX + second.clientX) / 2, clientY: (first.clientY + second.clientY) / 2 }
    }
    // iOS does not reliably fire contextmenu on terminal output. A hold
    // offers Paste, but only a separate tap can read the device clipboard.
    const webTouch = window.amber.nativeTools === false && (coarse || navigator.maxTouchPoints > 0)
    let composing = false
    const onComposition = (ev: CompositionEvent): void => { composing = ev.type === 'compositionstart' }
    const focusFromTap = (): void => {
      const field = term.textarea
      if (!field || field.readOnly || composing || !imagePasteRef.current) return
      if (document.activeElement !== field) {
        term.focus()
      } else if (!isKeyboardOpen()) {
        // Dismissing the software keyboard can leave xterm's textarea focused.
        // Renew focus synchronously while the tap is still a user gesture.
        refreshingKeyboard = true
        try {
          field.blur()
          term.focus()
        } finally {
          refreshingKeyboard = false
        }
      }
    }
    let holdTimer: number | undefined
    let tapGeneration = 0
    let held = false
    const cancelHold = (): void => {
      if (holdTimer === undefined) return
      window.clearTimeout(holdTimer)
      holdTimer = undefined
      window.removeEventListener('touchstart', cancelHold, true)
    }
    const onContextMenu = (ev: MouseEvent): void => {
      if (holdTimer !== undefined || held) {
        ev.preventDefault()
        ev.stopPropagation()
      }
    }
    const onTouchStart = (ev: TouchEvent): void => {
      held = false
      stopFlick()
      const point = touchPoint(ev.touches)
      touch = point && {
        fingers: ev.touches.length, x: point.clientX, y: point.clientY,
        last: point.clientY, acc: 0, axis: null, t: Date.now(), v: 0,
      }
      if (touch?.fingers === 2 && ev.cancelable) ev.preventDefault()
      if (webTouch && touch?.fingers === 1 && imagePasteRef.current) {
        tapGeneration = inputGeneration.current
        // A second contact can start outside this pane.
        window.addEventListener('touchstart', cancelHold, true)
        holdTimer = window.setTimeout(() => {
          cancelHold()
          if (!touch || touch.axis || tapGeneration !== inputGeneration.current || !imagePasteRef.current) return
          const rect = containerRef.current?.getBoundingClientRect()
          if (!rect?.width || !rect.height) return
          held = true
          const x = touch.x - rect.left
          const y = touch.y - rect.top
          setTouchPaste({
            left: Math.max(4, Math.min(x - 44, rect.width - 92)),
            top: Math.max(4, Math.min(y >= 64 ? y - 60 : y + 12, rect.height - 52)),
            paste: clipboard.pasteClipboard,
          })
        }, 500)
      }
    }
    const onTouchMove = (ev: TouchEvent): void => {
      if (!touch) return
      // A change in contacts ends Amber's ownership of this sequence.
      if (ev.touches.length !== touch.fingers) { touch = null; return }
      const t = touchPoint(ev.touches)
      if (!t) return
      // Amber owns a gesture that started in this pane. Stop the move here,
      // ahead of xterm's document-level gesture handler, so it cannot also
      // translate the drag (arrows or wheel reports) on top of scrollLines.
      // stopPropagation alone leaves taps, selection and browser panning be.
      ev.stopPropagation()
      const dx = t.clientX - touch.x
      const dy = t.clientY - touch.y
      // Lock the axis once so a horizontal drag doesn't scroll the terminal.
      if (touch.axis === null) {
        const locked = touchAxisLock(dx, dy)
        if (locked) {
          cancelHold()
          if (held) setTouchPaste(null)
          touch.axis = locked
        }
      }
      if (touch.axis !== 'y') return
      const cell = cellPx()
      if (!cell) return
      if (ev.cancelable) ev.preventDefault() // don't also rubber-band the page
      const step = t.clientY - touch.last
      touch.last = t.clientY
      const now = Date.now()
      const dt = Math.max(1, now - touch.t)
      touch.t = now
      touch.v = ((-step / cell) / dt) * 16 // lines per frame, for the flick
      // Dragging content DOWN reveals older output -> scroll up.
      touch.acc += -step / cell
      const { whole, rest } = takeWholeLines(touch.acc)
      touch.acc = rest
      if (whole) scrollLines(whole, t)
    }
    const onTouchEnd = (ev: TouchEvent): void => {
      // A locked gesture is Amber's: keep xterm from adding inertia arrows
      // after touchend. An unlocked tap still reaches it (and TUI clicks).
      if (touch?.axis) ev.stopPropagation()
      // Only a short, stationary, single-finger tap still has a pending hold.
      // Some browsers omit the later mouse events. Keep them for TUI clicks.
      const tap = holdTimer !== undefined && ev.touches.length === 0 && tapGeneration === inputGeneration.current
      cancelHold()
      if (tap) focusFromTap()
      // Suppress the compatibility mouse click (including TUI mouse input).
      if (held && ev.cancelable) ev.preventDefault()
      held = false
      if (!claudeFullscreen() && touch?.fingers === 1 && touch.axis === 'y' && Math.abs(touch.v) > FLICK_MIN_LINES) {
        flick = touch.v
        flickTimer = requestAnimationFrame(runFlick)
      }
      touch = null
    }
    const onTouchCancel = (ev: TouchEvent): void => {
      if (touch?.axis) ev.stopPropagation()
      cancelHold()
      if (held) setTouchPaste(null)
      held = false
      touch = null
      stopFlick()
    }
    // Losing the window mid-gesture releases ownership like a cancel.
    const onWindowBlur = (): void => {
      cancelHold()
      held = false
      touch = null
      stopFlick()
    }
    if (coarse || webTouch) {
      if (webTouch) {
        host.addEventListener('contextmenu', onContextMenu, true)
        host.addEventListener('compositionstart', onComposition, true)
        host.addEventListener('compositionend', onComposition, true)
      }
      if (coarse) term.attachCustomWheelEventHandler(() => !claudeFullscreen() || reportsWheel())
      term.onBinary((s) => port?.postMessage({ data: Uint8Array.from(s, (c) => c.charCodeAt(0)) }))
      host.addEventListener('touchstart', onTouchStart, { passive: false })
      host.addEventListener('touchmove', onTouchMove, { passive: false })
      host.addEventListener('touchend', onTouchEnd, { passive: false })
      host.addEventListener('touchcancel', onTouchCancel, { passive: true })
      window.addEventListener('blur', onWindowBlur)
    }

    // OSC 2 title changes (e.g. shell PROMPT_COMMAND). Registered once; the
    // latest consumer lives in a ref so a stable prop identity isn't required
    // to keep the callback fresh. Fires only on title sequences, not per byte.
    term.onTitleChange((title) => onTitleRef.current?.(title))

    // Floating "Open" button: on a text selection that resolves to a real path
    // (relative to this pane's cwd), pop a button anchored at the selection's
    // mouseup. Resolution/stat happens in main (renderer is sandboxed); the
    // button only appears for paths that exist, so plain-prose selections are
    // silently ignored. Anchored at the last pointer position, not selection
    // cell coords (those need xterm private APIs).
    const onMouseUp = (e: MouseEvent): void => {
      const b = containerRef.current?.getBoundingClientRect()
      if (b) ptrRef.current = { x: e.clientX - b.left, y: e.clientY - b.top }
    }
    host.addEventListener('mouseup', onMouseUp)
    let selSeq = 0
    term.onSelectionChange(() => {
      const sel = term.getSelection().trim()
      if (!sel || sel.length > 512 || sel.includes('\n')) { setOpenBtn(null); return }
      const seq = ++selSeq
      const { x, y } = ptrRef.current
      void window.amber.resolvePath(cwdRef.current, sel).then((abs) => {
        // Drop stale resolves: selection changed while the stat was in flight.
        if (seq !== selSeq) return
        setOpenBtn(abs ? { x, y, path: abs } : null)
      })
    })
    let awayFromBottom = false
    term.onScroll(() => {
      setOpenBtn(null)
      const buffer = term.buffer.active
      const away = buffer.type === 'normal' && buffer.viewportY < buffer.baseY
      if (away !== awayFromBottom) { awayFromBottom = away; setReviewing(away) }
    })

    // Recompute from current geometry after a link returns. Never replay
    // stale resize messages accumulated during an outage.
    refit.current = sendResize
    const onPortMsg = (e: MessageEvent): void => {
      const d = e.data as { amberPanePort?: boolean; session?: string; mode?: string }
      if (!d?.amberPanePort || d.session !== session || (d.mode ?? 'terminal') !== 'terminal' || !e.ports[0]) return
      window.removeEventListener('message', onPortMsg)
      if (wired) { e.ports[0].close(); return }
      wired = true
      port?.close() // drop the previous (now-dead) port on a re-acquire
      port = e.ports[0]
      portRef.current = port
      // A freshly wired port belongs to a new router lineage (its generation
      // numbering restarts) and its fresh attach answers with a full replay,
      // so anything still queued from the dead port is superseded, never
      // acknowledged to the new router.
      replayQueue.invalidatePending()
      port.onmessage = (ev) => {
        const m = ev.data as {
          data?: Uint8Array
          backlog?: boolean
          hostGrid?: { cols: number; rows: number }
          generation?: unknown
          deliveryId?: unknown
        }
        if (m.hostGrid) {
          hostGrid.current = m.hostGrid
          if (fitModeRef.current === 'scale') applyScale()
          return
        }
        if (!m.data) return
        // `backlog` is set by the client (router.ts) on the first Data frame
        // after an Attach — the daemon's one-frame scrollback replay. It is NOT
        // inferred here: "the first message after a reconnect" races the frame
        // itself, and a reset that lands on a later frame wipes a live pane
        // instead of de-duplicating it (observed on a real daemon restart —
        // the pane went blank while the daemon still held the history).
        //
        // The queue preserves the frame as one logical delivery: a re-attach
        // replay resets terminal, images and key modes ONCE before its first
        // slice (skipped for the pane's FIRST backlog: a `.amberws` load
        // stages replay bytes before the port is wired, and clearing would
        // wipe exactly the history that load exists to restore; also skipped
        // for an EMPTY replay, which must not blank a live pane but still
        // consumes the arm and acknowledges). Modes settle exactly once,
        // after the backlog's last slice has parsed. Untagged legacy frames
        // (web/old peers) flow through the same queue with no ack.
        const isBacklog = m.backlog === true
        const reset = isBacklog && m.data.length > 0 && attachedOnceRef.current
        if (isBacklog) attachedOnceRef.current = true
        replayQueue.enqueue({
          data: m.data, // xterm.write accepts Uint8Array (UTF-8)
          backlog: isBacklog,
          reset,
          generation: typeof m.generation === 'number' && Number.isSafeInteger(m.generation) ? m.generation : undefined,
          deliveryId: typeof m.deliveryId === 'number' && Number.isSafeInteger(m.deliveryId) ? m.deliveryId : undefined,
        })
      }
      // Port delivery and reattachment can finish in any order. Only the
      // workspace or a user gesture may transfer focus between live panes.
      port.start()
      sendResize()
    }

    // (Re)acquire a pane port from main: arm the listener and ask for a port.
    const acquire = (): void => {
      wired = false
      window.addEventListener('message', onPortMsg)
      window.amber.openPane(session)
    }
    acquireRef.current = acquire

    host.addEventListener('click', focus)
    if (focusOnMount) term.focus()
    acquire()

    return () => {
      window.removeEventListener('message', onPortMsg)
      host.removeEventListener('click', focus)
      host.removeEventListener('mouseup', onMouseUp)
      window.visualViewport?.removeEventListener('resize', onViewport)
      window.visualViewport?.removeEventListener('scroll', onViewport)
      if (coarse || webTouch) {
        cancelHold()
        host.removeEventListener('contextmenu', onContextMenu, true)
        host.removeEventListener('compositionstart', onComposition, true)
        host.removeEventListener('compositionend', onComposition, true)
        stopFlick()
        host.removeEventListener('touchstart', onTouchStart)
        host.removeEventListener('touchmove', onTouchMove)
        host.removeEventListener('touchend', onTouchEnd)
        host.removeEventListener('touchcancel', onTouchCancel)
        window.removeEventListener('blur', onWindowBlur)
      }
      ro.disconnect()
      if (terminalRegistry?.get(session) === terminalApi) terminalRegistry.delete(session)
      resultsSub.dispose()
      clipboard.dispose()
      if (replayQueueRef.current === replayQueue) replayQueueRef.current = null
      replayQueue.dispose() // a disposed terminal never acknowledges a delivery (nor runs a queued settle)
      port?.close()
      // Release the CLIENT side too. Closing our end alone left the
      // utilityProcess holding its half forever (its port map is keyed by
      // session name, which is never reused), and left the daemon streaming
      // this pane's output into a port with no reader. React runs every
      // unmount cleanup in a commit before any mount effect, so on a ⟳ rebuild
      // (key change) this Detach still precedes the new Pane's Attach.
      window.amber.closePane(session)
      term.dispose()
      termRef.current = null
      fitRef.current = null
      portRef.current = null
    }
  }, [session])

  // Client utilityProcess restarted (portEpoch): the old MessagePort is dead —
  // re-request a fresh one from the new child. The terminal (and its scrollback)
  // is preserved; the daemon replays backlog on the re-Attach.
  //
  // Fire only when portEpoch CHANGES after mount — the ref is seeded with the
  // mount-time value, so a pane created while childEpoch is already > 0 does
  // NOT re-acquire here (the [session] effect's single acquire() covers the
  // fresh mount; a second openPane would broker a port pair nobody wires,
  // leaking it).
  //
  // Narrow race (accepted): if a restart lands while the INITIAL open is still
  // in flight, the pre-restart port can arrive after re-acquire re-arms the
  // listener and get wired even though its child is gone — a dead pane until
  // the next restart bumps portEpoch again and re-acquires (self-heals).
  const prevPortEpochRef = useRef(portEpoch)
  useEffect(() => {
    if (portEpoch === prevPortEpochRef.current) return
    prevPortEpochRef.current = portEpoch
    acquireRef.current()
  }, [portEpoch])

  // On reconnect (epoch increments): nudge a resize so an alt-screen TUI
  // (claude — whose screen isn't in scrollback) repaints. Staggered because
  // claude may still be re-resuming when the socket comes back.
  //
  // This nudge must NOT touch the terminal's modes. It used to write the mouse
  // reset here, which disarmed the live application's wheel handling on every
  // daemon reconnect: Pi negotiates its mouse protocol once, at TUI start, and
  // a later reset is never re-asserted. What the replay needs is applied by the
  // client's backlog tag (exact, frame-scoped) and the daemon's mode preamble.
  useEffect(() => {
    if (epoch === 0) return
    const nudge = (): void => {
      const term = termRef.current, fit = fitRef.current, port = portRef.current
      if (!term || !port) return
      // In scale mode this pane is a tile whose pixels are CSS-scaled, and
      // fitting it would reflow the shared pty to tile size.
      if (fitModeRef.current === 'scale') return
      try { fit?.fit() } catch { /* ignore */ }
      port.postMessage({ resize: { cols: term.cols, rows: term.rows } })
    }
    const t1 = setTimeout(nudge, 600)
    const t2 = setTimeout(nudge, 2000)
    return () => { clearTimeout(t1); clearTimeout(t2) }
  }, [epoch])

  // Tab became visible again (keep-alive: switching to an already-visited tab
  // does NOT remount this Pane). A backgrounded terminal was display:none, so its
  // renderer may hold a stale/blank frame — force a full repaint. SplitView owns
  // re-focusing the right pane; this only repaints. Skips the seed value (0).
  useEffect(() => {
    if (activateSeq === 0) return
    const term = termRef.current
    if (!term) return
    try { fitRef.current?.fit() } catch { /* host mid-layout; ignore */ }
    term.refresh(0, Math.max(0, term.rows - 1))
  }, [activateSeq])

  // Supervision transitions out of live (running -> fallback/suspended/
  // retrying) mean the agent TUI just died while this terminal stays attached:
  // no backlog will ever re-settle it, so settle the modes it may have left
  // behind (a relaunch re-enables what it needs). Transitions INTO live never
  // settle — the TUI owns the modes from its own startup output.
  //
  // The settle is queued as a barrier behind the logical write currently
  // being sliced/parsed, never fired synchronously mid-write: remaining
  // replay slices could otherwise re-enable the stale alt screen/mouse
  // modes after the settle (or the settle could read a half-parsed
  // buffer). When the barrier executes it re-reads the LATEST run state
  // and buffer, so a transition back to live in the meantime preserves a
  // live TUI's modes; supersession, port re-acquire and disposal drop
  // the barrier instead of settling stale state.
  const prevRunStateRef = useRef(runState)
  useEffect(() => {
    const prev = prevRunStateRef.current
    prevRunStateRef.current = runState
    if (!isLiveTuiRunState(prev) || isLiveTuiRunState(runState)) return
    replayQueueRef.current?.enqueueBarrier(() => {
      const term = termRef.current
      if (term) settleReplayForRunState(term, runStateRef.current)
    })
  }, [runState])

  // Font-size changes (chord). memo re-renders on the new `fontSize` prop but the
  // [session] effect doesn't re-run, so the Terminal instance persists — we just
  // retune its options and refit (cell size changed → new cols/rows → SIGWINCH
  // the pty). Skips a degenerate 0-size host (see sendResize).
  // Switching between tile (scale) and full-screen (fit) on a phone: entering
  // `fit` reflows the pty to the phone — that is the borrow (spec §2.2);
  // leaving it drops back to scaling and lets the server hand the grid back.
  useEffect(() => {
    const term = termRef.current
    const el = term?.element
    const host = hostRef.current
    if (!term || !el || !host) return
    rescale.current()
    if (fitMode === 'scale') return
    if (host.clientWidth === 0 || host.clientHeight === 0) return
    try { fitRef.current?.fit() } catch { /* mid-layout */ }
    portRef.current?.postMessage({ resize: { cols: term.cols, rows: term.rows } })
  }, [fitMode])

  useEffect(() => {
    const term = termRef.current
    if (!term || term.options.fontSize === fontSize) return
    term.options.fontSize = fontSize
    const host = hostRef.current
    if (host && (host.clientWidth === 0 || host.clientHeight === 0)) return
    // Scale mode must not touch the SHARED pty geometry — measured: this
    // effect fires on the phone's 13→14px default flip, and fitting an
    // unzoomed ~180px tile reflowed a live session to a phone grid, exactly
    // what `fitMode` exists to prevent. Rescale instead.
    if (fitMode === 'scale') { rescale.current(); return }
    try { fitRef.current?.fit() } catch { /* host has zero size mid-layout; ignore */ }
    portRef.current?.postMessage({ resize: { cols: term.cols, rows: term.rows } })
  }, [fontSize, fitMode])

  // Clamp the button inside the pane so it never spills past the right/bottom
  // edge (approx button box: 84×26). translate keeps a right-edge selection's
  // button visible.
  const btnStyle = openBtn
    ? {
        left: Math.max(2, Math.min(openBtn.x, (containerRef.current?.clientWidth ?? 9999) - 90)),
        top: Math.max(2, Math.min(openBtn.y + 6, (containerRef.current?.clientHeight ?? 9999) - 30)),
      }
    : undefined
  return (
    <div ref={containerRef} style={{ position: 'relative', width: '100%', height: '100%', background: 'var(--bg)' }}>
      <div ref={hostRef} className="terminal-host" style={{ width: '100%', height: '100%',
        WebkitTouchCallout: window.amber.nativeTools === false ? 'none' : undefined }} />
      {touchPaste && <button type="button" className="btn" ref={pasteButton}
        style={{ position: 'absolute', zIndex: 1, left: touchPaste.left, top: touchPaste.top,
          width: 88, height: 48, fontSize: 15, color: 'var(--text)', boxShadow: 'var(--shadow-2)' }}
        // Canceling pointerdown suppresses the subsequent tap in WebKit.
        onMouseDown={e => e.preventDefault()}
        onClick={() => { setTouchPaste(null); void touchPaste.paste() }}>Paste</button>}
      {clipboardError && <div role="alert" style={{ position: 'absolute', bottom: 4, left: 4, right: 4, zIndex: 2, background: 'var(--bg)' }}>
        {clipboardError} <button onClick={() => setClipboardError(null)} aria-label="Dismiss paste error">Dismiss</button>
      </div>}
      {reviewing && <button type="button" className="btn return-latest"
        onPointerDown={e => e.preventDefault()} onClick={() => termRef.current?.scrollToBottom()}>
        ↓ Latest
      </button>}
      {openBtn &&
        <button
          className="open-path-btn"
          style={btnStyle}
          title={'Reveal in file manager: ' + openBtn.path}
          // preventDefault on mousedown: don't steal focus / clear the selection
          // before the click lands.
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => { window.amber.revealPath(openBtn.path); setOpenBtn(null) }}>
          ↗ Open
        </button>}
    </div>
  )
})
