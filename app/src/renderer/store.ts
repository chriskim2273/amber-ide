import type { PauseInfo, SessionInfo } from '../shared/proto'
import type { WsLayout } from '../shared/layoutFile'
import { parseName } from '../shared/names'
import { memoryLabel } from './memoryLabel'

export interface AppState {
  sessions: SessionInfo[]
  dead: Record<string, number>
  error: string | null
  // Background-activity tracking. `seq` is a monotonic event counter (no wall
  // clock needed — arrival order is all that matters). `lastActivity[name]` is
  // the `seq` of a session's most recent output Activity; `lastSeen[name]` is
  // the `seq` up to which its tab was last visible/active. A pane has UNSEEN
  // activity when lastActivity > lastSeen.
  lastActivity: Record<string, number>
  lastSeen: Record<string, number>
  seq: number
  // Per-session memory from the daemon monitor (Slice 1): KiB + a
  // sustained-growth flag. The KiB source varies by host (see memoryLabel)
  // and is not identified here. Keyed by session name; pruned with the live
  // set. Display-only — never affects lifecycle.
  mem: Record<string, { rssKb: number; growing: boolean }>
  pressure: null | {
    level: 'normal' | 'warning' | 'critical'
    currentKb: number
    budgetKb: number
    blocked: boolean
  }
  // Host-level PSI pressure is independent from Amber's aggregate memory
  // telemetry above: both remain visible while a daemon reports them.
  resourcePressure: ResourcePressure | null
}
export type ResourcePressureCause = 'cpu' | 'io' | 'memory'
export interface ResourcePressure {
  level: 'normal' | 'critical'
  causes: ResourcePressureCause[]
  blocked: boolean
}
export type DaemonEvent =
  | { kind: 'Sessions'; sessions: SessionInfo[] }
  | { kind: 'SessionsChanged'; added: SessionInfo[]; removed: string[] }
  | { kind: 'Exit'; name: string; code: number }
  | { kind: 'Error'; msg: string }
  // Daemon: a session produced output (rate-limited to ~2/s/session).
  | { kind: 'Activity'; name: string }
  // Daemon: periodic per-session memory reading (child-tree RSS KiB + growth).
  | { kind: 'Memory'; name: string; rssKb: number; growing: boolean }
  | { kind: 'MemoryPressure'; level: 'normal' | 'warning' | 'critical'; currentKb: number; budgetKb: number; blocked: boolean }
  | { kind: 'ClearMemoryPressure' }
  | { kind: 'ResourcePressure'; level: 'normal' | 'critical'; causes: ResourcePressureCause[]; blocked: boolean }
  // Connection boundary: an older daemon cannot send either pressure event.
  | { kind: 'ClearPressure' }
  // UI-originated: the visible tab's panes have been seen (active tab/ws change,
  // or activity for the already-visible tab) — mark their activity as seen.
  | { kind: 'MarkSeen'; names: string[] }
  // UI-originated: the user dismissed the daemon-error banner.
  | { kind: 'ClearError' }
  // Daemon: persisted friendly title for an existing session (TitleSet ack).
  | { kind: 'TitleSet'; name: string; title: string | null }
export interface PaneModel {
  name: string
  cwd: string
  kind: string
  alive: boolean
  ord: number
  deadCode: number | null
  /** Daemon-owned title, or an app-local sidecar title. */
  title?: string | undefined
  runState?: string | undefined
  claudeId?: string | undefined
  slot?: number | undefined
  /** Manual user protection from automatic suspension (daemon-owned). */
  isProtected?: boolean | undefined
  /** Set while the pane is paused because the machine is low on memory. */
  paused?: PauseInfo | undefined
  /** Git branch of `cwd`; what separates two panes in one repository. */
  branch?: string | undefined
}
export interface TabModel { tab: number; panes: PaneModel[] }
export interface WorkspaceModel { ws: number; tabs: TabModel[] }

export function initialState(): AppState {
  return { sessions: [], dead: {}, error: null, lastActivity: {}, lastSeen: {}, seq: 0, mem: {}, pressure: null, resourcePressure: null }
}

// Keep only the keys present in `live` (prunes per-session state for removed
// sessions so the maps don't grow without bound in a long-lived renderer).
function incomingFriendlyTitle(session: SessionInfo): string | undefined {
  return typeof session.title === 'string' && session.title.trim() !== '' ? session.title : undefined
}

function withoutTitle(session: SessionInfo): SessionInfo {
  const rest = { ...session }
  delete rest.title
  return rest
}

/** A metadata-only SessionsChanged (run_state, geometry) may omit `title`.
 *  That must not erase a rename the user already landed. TitleSet is how a
 *  title is cleared. */
function keepFriendlyTitle(prev: SessionInfo | undefined, next: SessionInfo): SessionInfo {
  const incoming = incomingFriendlyTitle(next)
  if (incoming !== undefined) return { ...next, title: incoming }
  if (prev?.title) return { ...next, title: prev.title }
  if (!('title' in next) || next.title) return next
  return withoutTitle(next)
}

function sameSessionChrome(state: AppState, next: SessionInfo[]): boolean {
  if (state.error !== null || state.sessions.length !== next.length) return false
  const live = new Set<string>()
  for (let i = 0; i < next.length; i++) {
    const prev = state.sessions[i]
    const session = next[i]!
    if (!prev || prev.name !== session.name || prev.cwd !== session.cwd || prev.kind !== session.kind
      || prev.alive !== session.alive || prev.title !== session.title || prev.branch !== session.branch || prev.run_state !== session.run_state
      || (prev.slot ?? 0) !== (session.slot ?? 0) || prev.claude_id !== session.claude_id
      || (prev.protected ?? false) !== (session.protected ?? false)
      || (prev.memory_limit_kb ?? 0) !== (session.memory_limit_kb ?? 0)
      || (prev.memory_limit_custom ?? false) !== (session.memory_limit_custom ?? false)
      || JSON.stringify(prev.paused) !== JSON.stringify(session.paused)) return false
    if (session.alive && state.dead[session.name] !== undefined) return false
    live.add(session.name)
  }
  const covers = (map: object): boolean => {
    for (const name of Object.keys(map)) if (!live.has(name)) return false
    return true
  }
  return covers(state.dead) && covers(state.lastActivity) && covers(state.lastSeen) && covers(state.mem)
}

function keepLive<T>(map: Record<string, T>, live: Set<string>): Record<string, T> {
  // Copy-on-write: a delta that prunes nothing keeps the previous map's
  // identity, so memoized readers keyed on it do not re-render.
  let out = map
  for (const n of Object.keys(map)) {
    if (live.has(n)) continue
    if (out === map) out = { ...map }
    delete out[n]
  }
  return out
}

/** Drop `names` from a per-session map, copying only if something is
 *  present, so previous states stay immutable. */
function dropKeys<T>(map: Record<string, T>, names: Iterable<string>): Record<string, T> {
  let out = map
  for (const n of names) {
    if (!(n in out)) continue
    if (out === map) out = { ...map }
    delete out[n]
  }
  return out
}

export function reduce(state: AppState, ev: DaemonEvent): AppState {
  switch (ev.kind) {
    case 'Sessions': {
      // The geometry poll hands the web client a fresh array about once a
      // second. Replacing state when the chrome fields did not change re-renders
      // the whole tree (and, on amber web, every open pane socket was already
      // ignoring this frame). `cols`/`rows`/`updated` are intentionally not
      // compared: nothing in the chrome reads them, and a winsize twitch must
      // not repaint the workspace.
      if (sameSessionChrome(state, ev.sessions)) return state
      const names = new Set(ev.sessions.map((x) => x.name))
      const prevNames = new Set(state.sessions.map((x) => x.name))
      // A name absent from the previous snapshot is a new incarnation (or a
      // reuse after close): telemetry recorded for an earlier session of the
      // same name — e.g. a late sample that arrived while it was gone — must
      // not attach to it. Readings repeat every few seconds, so dropping a
      // stale entry costs at most one sample interval.
      const fresh = ev.sessions.filter((x) => !prevNames.has(x.name)).map((x) => x.name)
      // Exit is delivered before the next authoritative session snapshot. A
      // restored/live session with the same name clears that transient code;
      // otherwise a stale Exit would hide the Pi Chat toggle forever after a
      // daemon reconnect.
      let dead = keepLive(state.dead, names)
      for (const session of ev.sessions) {
        if (session.alive && dead[session.name] !== undefined) {
          if (dead === state.dead) dead = { ...dead }
          delete dead[session.name]
        }
      }
      return {
        ...state,
        sessions: [...ev.sessions],
        dead,
        error: null,
        lastActivity: dropKeys(keepLive(state.lastActivity, names), fresh),
        lastSeen: dropKeys(keepLive(state.lastSeen, names), fresh),
        mem: dropKeys(keepLive(state.mem, names), fresh),
      }
    }
    case 'SessionsChanged': {
      const removed = new Set(ev.removed)
      const prevNames = new Set(state.sessions.map((x) => x.name))
      const byName = new Map<string, SessionInfo>()
      for (const x of state.sessions) if (!removed.has(x.name)) byName.set(x.name, x)
      for (const x of ev.added) byName.set(x.name, keepFriendlyTitle(byName.get(x.name), x))
      const live = new Set(byName.keys())
      // Names not in the previous session set are new incarnations; drop any
      // telemetry a previous session of the same name left behind (see the
      // `Sessions` case). Upserts of a listed name keep their readings.
      const fresh = ev.added.filter((x) => !prevNames.has(x.name)).map((x) => x.name)
      let dead = keepLive(state.dead, live)
      // SessionsChanged is a delta. Cached entries are still authoritative
      // until a matching added record arrives; otherwise an unrelated create
      // could erase an Exit marker before the daemon re-sends that session.
      for (const session of ev.added) {
        if (session.alive && dead[session.name] !== undefined) {
          if (dead === state.dead) dead = { ...dead }
          delete dead[session.name]
        }
      }
      return {
        ...state,
        sessions: [...byName.values()],
        dead,
        lastActivity: dropKeys(keepLive(state.lastActivity, live), fresh),
        lastSeen: dropKeys(keepLive(state.lastSeen, live), fresh),
        mem: dropKeys(keepLive(state.mem, live), fresh),
      }
    }
    case 'Activity': {
      // One unseen flag is the whole UI signal. A busy pane emits this ~2/s;
      // folding the repeats into new state re-rendered amber web several times
      // a second. The next activity after MarkSeen still lights the dot.
      const prev = state.lastActivity[ev.name] ?? 0
      if (prev > (state.lastSeen[ev.name] ?? 0)) return state
      const seq = state.seq + 1
      return { ...state, seq, lastActivity: { ...state.lastActivity, [ev.name]: seq } }
    }
    case 'Memory': {
      const prev = state.mem[ev.name]
      // No-op identical readings, and readings that format to the same header
      // label. The monitor emits a new KiB value for every live pane every few
      // seconds; the header only shows rounded MB/GB.
      if (prev && prev.growing === ev.growing
        && (prev.rssKb === ev.rssKb || memoryLabel(prev.rssKb) === memoryLabel(ev.rssKb))) return state
      return { ...state, mem: { ...state.mem, [ev.name]: { rssKb: ev.rssKb, growing: ev.growing } } }
    }
    case 'MemoryPressure': {
      const pressure = { level: ev.level, currentKb: ev.currentKb, budgetKb: ev.budgetKb, blocked: ev.blocked }
      const prev = state.pressure
      if (prev && prev.level === pressure.level && prev.budgetKb === pressure.budgetKb && prev.blocked === pressure.blocked
        && (pressure.level === 'critical' || memoryLabel(prev.currentKb) === memoryLabel(pressure.currentKb))) return state
      return { ...state, pressure }
    }
    case 'ClearMemoryPressure':
      return state.pressure === null ? state : { ...state, pressure: null }
    case 'ResourcePressure': {
      const resourcePressure: ResourcePressure = { level: ev.level, causes: [...ev.causes], blocked: ev.blocked }
      const prev = state.resourcePressure
      if (prev && prev.level === resourcePressure.level && prev.blocked === resourcePressure.blocked
        && prev.causes.length === resourcePressure.causes.length
        && prev.causes.every((cause, i) => cause === resourcePressure.causes[i])) return state
      return { ...state, resourcePressure }
    }
    case 'ClearPressure':
      return state.pressure === null && state.resourcePressure === null
        ? state
        : { ...state, pressure: null, resourcePressure: null }
    case 'MarkSeen': {
      let changed = false
      const lastSeen = { ...state.lastSeen }
      for (const n of ev.names) if (lastSeen[n] !== state.seq) { lastSeen[n] = state.seq; changed = true }
      return changed ? { ...state, lastSeen } : state
    }
    case 'Exit':
      return state.dead[ev.name] === ev.code
        ? state
        : { ...state, dead: { ...state.dead, [ev.name]: ev.code } }
    case 'Error':
      return { ...state, error: ev.msg }
    case 'ClearError':
      return state.error === null ? state : { ...state, error: null }
    case 'TitleSet': {
      const at = state.sessions.findIndex((session) => session.name === ev.name)
      if (at < 0) return state
      const session = state.sessions[at]!
      const nextTitle = ev.title ?? undefined
      if (session.title === nextTitle) return state
      const sessions = state.sessions.slice()
      if (nextTitle === undefined) {
        sessions[at] = withoutTitle(session)
      } else {
        sessions[at] = { ...session, title: nextTitle }
      }
      return { ...state, sessions }
    }
  }
}

export interface KindDot { cls: string; label: string }

/** The Chat affordance follows daemon kind and liveness, not title text or
 * process guesses. `deadCode` is a short-lived Exit event marker; `alive` is
 * the authoritative SessionInfo value carried through PaneMeta. */
export function piChatAvailable(meta: { kind?: string | undefined; alive?: boolean | undefined } | undefined, deadCode?: number): boolean {
  return meta?.kind === 'pi' && meta.alive !== false && deadCode === undefined
}

// A supervised coding-agent pane — one whose daemon session runs `amber run`
// and reports a run_state. The daemon's `SessionKind::is_agent`, mirrored: all
// agents share every run_state behaviour (dots, freeze/suspend, tab label), and
// the run_state vocabulary stays spelled `claude*` for all of them because it
// names the supervision phase, not the binary.
export function isAgentKind(kind: string): boolean {
  return kind === 'claude' || kind === 'grok' || kind === 'codex' || kind === 'opencode' || kind === 'hermes' || kind === 'pi' || kind === 'muse'
}

// Daemon Focus is a recent-use hint, so only a real interaction in the active
// terminal earns one. Callers separately identify an xterm target.
export function shouldHintTerminalFocus(active: boolean, terminalTarget: boolean, userArmed: boolean): boolean {
  return active && terminalTarget && userArmed
}

// A memory-parked overlay may resume on real keyboard/pointer focus, but never
// because React/xterm restored focus during mount or keep-alive activation.
// `directTarget` excludes focus bubbling from the explicit Resume button,
// whose click remains its own single Focus request.
export function shouldResumeParkedPane(active: boolean, trusted: boolean): boolean {
  return active && trusted
}

export function shouldResumeMemoryParked(
  active: boolean,
  directTarget: boolean,
  userArmed: boolean,
  alreadySent = false,
): boolean {
  return directTarget && !alreadySent && shouldResumeParkedPane(active, userArmed)
}

export function parkedOverlayText(runState: string | undefined): string | null {
  if (runState === 'resource-suspended') return 'Parked to protect system resources'
  if (runState === 'memory-suspended') return 'Parked to protect system memory'
  return null
}

export function resourcePressureMessage(pressure: ResourcePressure): string {
  const labels = pressure.causes.map((cause) => ({ cpu: 'CPU', io: 'I/O', memory: 'memory' })[cause])
  const namedCauses = labels.length === 0 ? 'system resource'
    : labels.length === 1 ? labels[0]!
      : labels.length === 2 ? `${labels[0]} and ${labels[1]}`
        : `${labels.slice(0, -1).join(', ')}, and ${labels.at(-1)}`
  return pressure.blocked
    ? `Amber ${namedCauses} pressure is critical, but no idle resumable agent pane can be parked. Close or freeze active work.`
    : `Amber ${namedCauses} pressure is critical. Idle agent panes may be parked.`
}

// A pane's kind-dot appearance + tooltip, from its kind and agent run_state.
// Shared by the pane header and the tab bar so they downgrade identically:
// amber = claude, pulsing amber = claude-retrying, gray = shell-fallback.
export function paneDot(kind: string, runState: string | undefined): KindDot {
  if (kind === 'editor') return { cls: 'editor', label: 'editor' }
  if (!isAgentKind(kind)) return { cls: 'shell', label: 'shell' }
  switch (runState) {
    case 'claude-retrying': return { cls: `${kind}-retrying`, label: `${kind} (retrying)` }
    case 'shell-fallback': return { cls: 'shell-fallback', label: `shell (${kind} exited)` }
    case 'memory-suspended': return { cls: 'memory-suspended', label: `${kind} (parked for memory)` }
    case 'resource-suspended': return { cls: 'memory-suspended', label: `${kind} (parked for system resources)` }
    // Slice 3: parked by a freeze grace — the agent killed to free RAM, resumable.
    case 'suspended': return { cls: 'suspended', label: 'suspended (RAM freed)' }
    default: return { cls: kind, label: kind }
  }
}

// The tab bar's dot, aggregated over a tab's panes: no agent → shell; any
// retrying agent → retrying (most attention-worthy); every agent fallen back
// to a shell → shell-fallback (gray); otherwise → the agent. A tab whose agents
// are all the same kind uses that kind; a mixed tab is labelled "claude".
export function tabDot(panes: PaneModel[]): KindDot {
  const agents = panes.filter((p) => isAgentKind(p.kind))
  if (agents.length === 0) return { cls: 'shell', label: 'shell' }
  const kinds = new Set(agents.map((p) => p.kind))
  const k = kinds.size === 1 ? agents[0]!.kind : 'claude'
  if (agents.some((p) => p.runState === 'claude-retrying')) return { cls: `${k}-retrying`, label: `${k} (retrying)` }
  if (agents.every((p) => p.runState === 'shell-fallback')) return { cls: 'shell-fallback', label: `shell (${k} exited)` }
  if (agents.some((p) => p.runState === 'resource-suspended')
    && agents.every((p) => (p.runState === 'resource-suspended' || p.runState === 'shell-fallback'))) {
    return { cls: 'memory-suspended', label: `${k} (parked for system resources)` }
  }
  if (agents.some((p) => p.runState === 'memory-suspended')
    && agents.every((p) => (p.runState === 'memory-suspended' || p.runState === 'shell-fallback'))) {
    return { cls: 'memory-suspended', label: `${k} (parked for memory)` }
  }
  return { cls: k, label: k }
}

// True if any of `panes` has output activity newer than it was last seen —
// drives the tab-bar activity dot on non-active tabs. A frozen (parked) pane
// is excluded: its activity must never light the dot (that's the point of
// parking). The reducer stays pure — the frozen set is app-owned (sidecar) and
// passed in from main.tsx.
export function hasActivity(state: AppState, panes: PaneModel[], frozen?: Set<string>): boolean {
  return panes.some((p) => !frozen?.has(p.name) && (state.lastActivity[p.name] ?? 0) > (state.lastSeen[p.name] ?? 0))
}

export function mergeBrowserRailTabs(workspaces: WorkspaceModel[], layouts: Record<string, WsLayout>): WorkspaceModel[] {
  const wsMap = new Map(workspaces.map((workspace) => [workspace.ws, new Map(workspace.tabs.map((tab) => [tab.tab, tab]))]))
  let changed = false
  for (const [wsKey, workspace] of Object.entries(layouts)) {
    const ws = Number(wsKey)
    if (!Number.isSafeInteger(ws)) continue
    for (const [tabKey, tabLayout] of Object.entries(workspace.tabs)) {
      if (!tabLayout.browser) continue
      const tab = Number(tabKey)
      if (!Number.isSafeInteger(tab)) continue
      if (!wsMap.has(ws)) { wsMap.set(ws, new Map()); changed = true }
      if (!wsMap.get(ws)!.has(tab)) { wsMap.get(ws)!.set(tab, { tab, panes: [] }); changed = true }
    }
  }
  if (!changed) return workspaces
  return [...wsMap.entries()].sort((a, b) => a[0] - b[0]).map(([ws, tabs]) => ({ ws, tabs: [...tabs.values()].sort((a, b) => a.tab - b.tab) }))
}

// Editor panes are app-local, sidecar-owned, and have no daemon session.
// `cwd` carries the file's directory so the
// pane header/title can show something useful; an unsaved scratch pane has none.
export function mergeEditors(
  workspaces: WorkspaceModel[],
  editors: Record<string, { ws: number; tab: number; ord: number; path: string | null }>,
  titles?: Record<string, string>,
): WorkspaceModel[] {
  return mergeLocalPanes(workspaces, editors, 'editor', titles)
}

// Fold editor panes into the grouped
// model so they flow through deriveTab exactly like a daemon pane. Such a pane's
// {ws,tab} may be a grouping with no daemon session at all, so ws/tab entries are
// created on demand. Result stays sorted by ord.
function mergeLocalPanes(
  workspaces: WorkspaceModel[],
  entriesMap: Record<string, { ws: number; tab: number; ord: number; path?: string | null }>,
  kind: string,
  titles?: Record<string, string>,
): WorkspaceModel[] {
  const entries = Object.entries(entriesMap)
  if (entries.length === 0) return workspaces
  const wsMap = new Map<number, Map<number, PaneModel[]>>()
  for (const w of workspaces) {
    const tabs = new Map<number, PaneModel[]>()
    for (const t of w.tabs) tabs.set(t.tab, [...t.panes])
    wsMap.set(w.ws, tabs)
  }
  for (const [name, b] of entries) {
    if (!wsMap.has(b.ws)) wsMap.set(b.ws, new Map())
    const tabs = wsMap.get(b.ws)!
    if (!tabs.has(b.tab)) tabs.set(b.tab, [])
    const cwd = typeof b.path === 'string' ? b.path.slice(0, b.path.lastIndexOf('/') + 1) : ''
    const title = titles?.[name]
    tabs.get(b.tab)!.push({
      name, cwd, kind, alive: true, ord: b.ord, deadCode: null,
      ...(title ? { title } : {}),
    })
  }
  return [...wsMap.entries()].sort((a, b) => a[0] - b[0]).map(([ws, tabs]) => ({
    ws,
    tabs: [...tabs.entries()].sort((a, b) => a[0] - b[0]).map(([tab, panes]) => ({
      tab, panes: panes.sort((a, b) => a.ord - b.ord),
    })),
  }))
}

export function groupSessions(state: AppState): WorkspaceModel[] {
  const wsMap = new Map<number, Map<number, PaneModel[]>>()
  for (const sess of state.sessions) {
    const p = parseName(sess.name)
    if (!p) continue
    const pane: PaneModel = {
      name: sess.name, cwd: sess.cwd, kind: sess.kind, alive: sess.alive,
      ord: p.ord, deadCode: sess.name in state.dead ? state.dead[sess.name]! : null,
      title: sess.title, runState: sess.run_state, claudeId: sess.claude_id, slot: sess.slot,
      isProtected: sess.protected ?? false,
      paused: sess.paused,
      branch: sess.branch,
    }
    if (!wsMap.has(p.ws)) wsMap.set(p.ws, new Map())
    const tabs = wsMap.get(p.ws)!
    if (!tabs.has(p.tab)) tabs.set(p.tab, [])
    tabs.get(p.tab)!.push(pane)
  }
  return [...wsMap.entries()].sort((a, b) => a[0] - b[0]).map(([ws, tabs]) => ({
    ws,
    tabs: [...tabs.entries()].sort((a, b) => a[0] - b[0]).map(([tab, panes]) => ({
      tab, panes: panes.sort((a, b) => a.ord - b.ord),
    })),
  }))
}
