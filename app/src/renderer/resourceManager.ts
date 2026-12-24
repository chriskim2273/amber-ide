import { parseName } from '../shared/names'
import { MEMORY_SOURCE_CGROUP2, MEMORY_SOURCE_PROCESS_TREE_RSS, MEMORY_SOURCE_UNAVAILABLE, type MemoryDetail, type MemoryDetailsReport, type PauseInfo } from '../shared/proto'
import { isAgentKind } from './store'

export interface ResourceSession {
  name: string
  cwd: string
  kind: string
  alive: boolean
  slot?: number | undefined
  title?: string | undefined
  run_state?: string | null | undefined
  protected?: boolean | undefined
  memory_limit_kb?: number | undefined
  paused?: PauseInfo | undefined
}

export interface ResourceRow {
  name: string
  slot: number
  title: string
  kind: string
  cwd: string
  alive: boolean
  rssKb: number | null
  runState: string | null
  frozen: boolean
  protected: boolean
  ws: number | null
  tab: number | null
  stateLabel: string
  /** Runs without a memory limit although the daemon sets them. */
  limitUnavailable?: boolean | undefined
  /** 0 or absent when nothing limits it. */
  memoryLimitKb?: number | undefined
  pausedForMemory?: boolean | undefined
  /** Matched detailed-memory row (see `applyMemoryDetails`); absent on the
   *  legacy path, where only the streamed `rssKb` reading exists. */
  memoryDetail?: MemoryDetail | undefined
}

export function resourceStateLabel(row: {
  alive: boolean
  frozen: boolean
  kind: string
  runState: string | null
  paused?: boolean
}): string {
  if (!row.alive) return 'Exited'
  if (row.paused) return 'Paused: low memory'
  if (row.runState === 'resource-suspended') return 'Parked for resources'
  if (row.runState === 'memory-suspended') return 'Parked for memory'
  if (row.runState === 'shell-fallback') return 'Shell fallback'
  if (row.runState === 'claude-retrying') return 'Retrying'
  if (row.runState === 'suspended' || row.frozen) return 'Frozen by you'
  if (row.runState === 'suspend-failed') return 'Suspend failed'
  if (!isAgentKind(row.kind)) return 'Running'
  return 'Running'
}

/**
 * Task-manager rows. Memory-desc, then slot, so the heaviest live session is
 * first. Unknown memory sorts after every measured session.
 */
export function resourceRows(
  sessions: readonly ResourceSession[],
  mem: Readonly<Record<string, { rssKb: number } | undefined>>,
  frozen: ReadonlySet<string>,
  titles: Readonly<Record<string, string | undefined>>,
  /** Whether the daemon limits the memory of panes. */
  limits = false,
): ResourceRow[] {
  return sessions.map((session): ResourceRow => {
    const parsed = parseName(session.name)
    const rssKb = mem[session.name]?.rssKb ?? null
    const runState = session.run_state ?? null
    const rowFrozen = frozen.has(session.name)
    return {
      name: session.name,
      slot: session.slot ?? 0,
      title: session.title || titles[session.name] || session.cwd,
      kind: session.kind,
      cwd: session.cwd,
      alive: session.alive,
      rssKb,
      runState,
      frozen: rowFrozen,
      protected: session.protected ?? false,
      ws: parsed ? parsed.ws : null,
      tab: parsed ? parsed.tab : null,
      stateLabel: resourceStateLabel({ alive: session.alive, frozen: rowFrozen, kind: session.kind, runState, paused: session.paused !== undefined }),
      limitUnavailable: limits && session.alive && !session.memory_limit_kb,
      memoryLimitKb: session.memory_limit_kb,
      pausedForMemory: session.paused !== undefined,
    }
  }).sort((a, b) => {
    const am = a.rssKb ?? -1
    const bm = b.rssKb ?? -1
    if (am !== bm) return bm - am
    const as = a.slot || Number.MAX_SAFE_INTEGER
    const bs = b.slot || Number.MAX_SAFE_INTEGER
    if (as !== bs) return as - bs
    return a.name.localeCompare(b.name)
  })
}

/** A row the user froze themselves (sidecar frozen set or daemon
 *  `suspended` run_state), as opposed to a pressure park. Only this state
 *  flips the Freeze/Unfreeze buttons. */
export function isUserFrozenRow(row: Pick<ResourceRow, 'frozen' | 'runState'>): boolean {
  return row.frozen || row.runState === 'suspended'
}

export interface ResourceSummary {
  /** Sum of the streamed readings only (the legacy path). Detailed
   *  readings live in `figures` — the two samples are never added. */
  measuredKb: number
  measuredCount: number
  unmeasuredCount: number
  frozenCount: number
  /** Some row's lead figure is unknown, or a detailed reading is
   *  partial, so every subtotal understates its kind's total. */
  partial: boolean
  /** Per-kind lead-figure subtotals across all rows (charge /
   *  process-tree RSS / streamed), in display order. Kinds are never
   *  summed across one another. This is the summary the dialog shows:
   *  a session measured only by a detailed report counts here even
   *  when it has no streamed reading. */
  figures: ResourceGroupFigure[]
  /** Rows whose lead figure is unknown (no trustworthy reading). */
  unknownCount: number
}

export interface ResourceIndex {
  byName: ReadonlyMap<string, ResourceRow>
  /** Tab peers per row name, in row order; `[name]` when the name encodes
   *  no workspace/tab. Grouped tabs list live peers only — an exited row
   *  still maps to its live peers, or `[]` when none live. Arrays are
   *  shared between tab-mates — copy before handing one to a caller that
   *  might mutate it. */
  peersByName: ReadonlyMap<string, readonly string[]>
  userFrozenByName: ReadonlyMap<string, boolean>
  /** True when at least one live peer exists and every live peer is
   *  user-frozen. */
  tabFrozenByName: ReadonlyMap<string, boolean>
  summary: ResourceSummary
  /** Workspace/tab groups in stable workspace-then-tab order (the
   *  unassigned group trails). Built in the same single pass as the
   *  rest of the index. */
  groups: ResourceGroup[]
}

export type ResourceGroupFigureKind = Exclude<MemoryFigureKind, 'unknown'>

export interface ResourceGroupFigure {
  kind: ResourceGroupFigureKind
  label: string
  /** Subtotal of this one figure kind only — kinds are never summed
   *  across charge/RSS/streamed. */
  kib: number
  count: number
}

export interface ResourceGroup {
  /** `${ws}\0${tab}`, or `unassigned` when the name encodes neither. */
  key: string
  ws: number | null
  tab: number | null
  rows: ResourceRow[]
  figures: ResourceGroupFigure[]
  /** Rows whose lead figure is unknown (no trustworthy reading). */
  unknownCount: number
  /** Some row in the group is unknown, or carries a partial reading. */
  partial: boolean
}

export function resourceGroupLabel(group: Pick<ResourceGroup, 'ws' | 'tab'>): string {
  return group.ws !== null && group.tab !== null
    ? `Workspace ${group.ws} · Tab ${group.tab}`
    : 'No workspace/tab in name'
}

const UNASSIGNED_GROUP_KEY = 'unassigned'

function compareGroups(a: ResourceGroup, b: ResourceGroup): number {
  const aws = a.ws ?? Number.MAX_SAFE_INTEGER
  const bws = b.ws ?? Number.MAX_SAFE_INTEGER
  if (aws !== bws) return aws - bws
  const atab = a.tab ?? Number.MAX_SAFE_INTEGER
  const btab = b.tab ?? Number.MAX_SAFE_INTEGER
  return atab - btab
}

/**
 * One pass over `rows` indexing everything the resource manager derives per
 * row — tab peers, user-frozen state, tab-frozen state and summary totals —
 * so a render costs O(rows) instead of a find/filter per row. First row
 * wins for duplicate names, matching the old `rows.find(...)` lookups.
 */
export function indexResourceRows(rows: readonly ResourceRow[]): ResourceIndex {
  const byName = new Map<string, ResourceRow>()
  const userFrozenByName = new Map<string, boolean>()
  const tabGroups = new Map<string, string[]>()
  const displayGroups = new Map<string, {
    ws: number | null
    tab: number | null
    rows: ResourceRow[]
    figuresByKind: Map<ResourceGroupFigureKind, { label: string; kib: number; count: number }>
    unknownCount: number
    partial: boolean
  }>()
  let measuredKb = 0
  let measuredCount = 0
  let frozenCount = 0
  const summaryFiguresByKind = new Map<ResourceGroupFigureKind, { label: string; kib: number; count: number }>()
  let summaryUnknownCount = 0
  let anyDetailPartial = false
  for (const row of rows) {
    if (!byName.has(row.name)) {
      byName.set(row.name, row)
      userFrozenByName.set(row.name, isUserFrozenRow(row))
    }
    if (row.rssKb !== null) {
      measuredKb += row.rssKb
      measuredCount++
    }
    if (isUserFrozenRow(row)) frozenCount++
    const groupKey = row.ws !== null && row.tab !== null ? `${row.ws}\0${row.tab}` : UNASSIGNED_GROUP_KEY
    if (row.ws !== null && row.tab !== null && row.alive) {
      const group = tabGroups.get(groupKey)
      if (group) group.push(row.name)
      else tabGroups.set(groupKey, [row.name])
    }
    let displayGroup = displayGroups.get(groupKey)
    if (!displayGroup) {
      displayGroup = {
        ws: row.ws !== null && row.tab !== null ? row.ws : null,
        tab: row.ws !== null && row.tab !== null ? row.tab : null,
        rows: [],
        figuresByKind: new Map(),
        unknownCount: 0,
        partial: false,
      }
      displayGroups.set(groupKey, displayGroup)
    }
    displayGroup.rows.push(row)
    const figure = memoryFigure(row)
    if (row.memoryDetail?.partial) anyDetailPartial = true
    if (figure.kib !== null && figure.kind !== 'unknown') {
      const summarySubtotal = summaryFiguresByKind.get(figure.kind)
      if (summarySubtotal) {
        summarySubtotal.kib += figure.kib
        summarySubtotal.count++
      } else {
        summaryFiguresByKind.set(figure.kind, { label: figure.label, kib: figure.kib, count: 1 })
      }
    } else {
      summaryUnknownCount++
    }
    if (figure.kib !== null && figure.kind !== 'unknown') {
      const subtotal = displayGroup.figuresByKind.get(figure.kind)
      if (subtotal) {
        subtotal.kib += figure.kib
        subtotal.count++
      } else {
        displayGroup.figuresByKind.set(figure.kind, { label: figure.label, kib: figure.kib, count: 1 })
      }
    } else {
      displayGroup.unknownCount++
    }
    if (figure.kind === 'unknown' || row.memoryDetail?.partial) displayGroup.partial = true
  }
  const peersByName = new Map<string, readonly string[]>()
  const tabFrozenByName = new Map<string, boolean>()
  for (const row of rows) {
    if (peersByName.has(row.name)) continue
    const peers = row.ws !== null && row.tab !== null
      ? tabGroups.get(`${row.ws}\0${row.tab}`) ?? []
      : [row.name]
    peersByName.set(row.name, peers)
    tabFrozenByName.set(row.name, peers.length > 0 && peers.every((name) => userFrozenByName.get(name) ?? false))
  }
  const groups: ResourceGroup[] = [...displayGroups.entries()].map(([key, group]) => ({
    key,
    ws: group.ws,
    tab: group.tab,
    rows: group.rows,
    figures: [...group.figuresByKind.entries()]
      .map(([kind, subtotal]) => ({ kind, label: subtotal.label, kib: subtotal.kib, count: subtotal.count }))
      .sort((a, b) => MEMORY_FIGURE_KIND_RANK[a.kind] - MEMORY_FIGURE_KIND_RANK[b.kind]),
    unknownCount: group.unknownCount,
    partial: group.partial,
  })).sort(compareGroups)
  return {
    byName,
    peersByName,
    userFrozenByName,
    tabFrozenByName,
    summary: {
      measuredKb,
      measuredCount,
      unmeasuredCount: rows.length - measuredCount,
      frozenCount,
      partial: summaryUnknownCount > 0 || anyDetailPartial,
      figures: [...summaryFiguresByKind.entries()]
        .map(([kind, subtotal]) => ({ kind, label: subtotal.label, kib: subtotal.kib, count: subtotal.count }))
        .sort((a, b) => MEMORY_FIGURE_KIND_RANK[a.kind] - MEMORY_FIGURE_KIND_RANK[b.kind]),
      unknownCount: summaryUnknownCount,
    },
    groups,
  }
}

/** Human label for a detailed-memory report source. Unknown sources are
 *  never echoed verbatim. */
export function memorySourceLabel(source: string): string {
  if (source === MEMORY_SOURCE_CGROUP2) return 'cgroup charge'
  if (source === MEMORY_SOURCE_PROCESS_TREE_RSS) return 'process-tree RSS'
  if (source === MEMORY_SOURCE_UNAVAILABLE) return 'unavailable'
  return 'detailed memory'
}

export interface MemoryBreakdownEntry {
  key: 'charged' | 'anon' | 'file' | 'kernel' | 'swap' | 'rss'
  label: string
  kib: number
}

type MemoryCounters = Pick<MemoryDetail, 'charged_kib' | 'anon_kib' | 'file_kib' | 'kernel_kib' | 'swap_kib' | 'rss_kib'>

/** Present counters only, in display order: an absent field is unknown and
 *  is omitted — never rendered as a false zero. A measured 0 stays. */
export function memoryDetailBreakdown(counters: MemoryCounters): MemoryBreakdownEntry[] {
  const fields: ReadonlyArray<readonly [MemoryBreakdownEntry['key'], string, number | undefined]> = [
    ['charged', 'charged', counters.charged_kib],
    ['anon', 'anon', counters.anon_kib],
    ['file', 'file', counters.file_kib],
    ['kernel', 'kernel', counters.kernel_kib],
    ['swap', 'swap', counters.swap_kib],
    ['rss', 'rss', counters.rss_kib],
  ]
  const entries: MemoryBreakdownEntry[] = []
  for (const [key, label, kib] of fields) {
    if (kib !== undefined) entries.push({ key, label, kib })
  }
  return entries
}

/** The one number a detailed row leads with: the cgroup charge when the
 *  daemon measured it, else process-tree RSS, else unknown. */
export function memoryDetailPrimaryKb(detail: Pick<MemoryDetail, 'charged_kib' | 'rss_kib'> | null | undefined): number | null {
  if (!detail) return null
  return detail.charged_kib ?? detail.rss_kib ?? null
}

/** What kind of quantity a row's lead memory figure is. Figures of
 *  different kinds are never compared, summed or substituted for one
 *  another: a cgroup charge is not RSS, and a streamed reading is
 *  neither (this connection does not identify its source). */
export type MemoryFigureKind = 'charge' | 'rss' | 'streamed' | 'unknown'

export interface MemoryFigure {
  kind: MemoryFigureKind
  label: string
  kib: number | null
}

const MEMORY_FIGURE_LABELS: Record<MemoryFigureKind, string> = {
  charge: 'charge',
  rss: 'process-tree RSS',
  streamed: 'measured',
  unknown: 'unavailable',
}

/** Display ranking of figure kinds. This only orders the partitions in
 *  output; values are never compared across kinds. Detailed-sample
 *  kinds lead because they are timestamped; unknown always trails. */
const MEMORY_FIGURE_KIND_RANK: Record<MemoryFigureKind, number> = {
  charge: 0,
  rss: 1,
  streamed: 2,
  unknown: 3,
}

/**
 * The trustworthy lead figure for a row. A matched detailed reading
 * speaks for itself: charge when measured, else RSS, else unknown —
 * it never falls back to the streamed reading, which is a different
 * sample from a different (unidentified) source. Only rows with no
 * detailed reading at all use the streamed figure, labelled
 * `measured`, never `RSS` or `resident`.
 */
export function memoryFigure(row: Pick<ResourceRow, 'memoryDetail' | 'rssKb'>): MemoryFigure {
  const detail = row.memoryDetail
  if (detail) {
    if (detail.charged_kib !== undefined) return { kind: 'charge', label: MEMORY_FIGURE_LABELS.charge, kib: detail.charged_kib }
    if (detail.rss_kib !== undefined) return { kind: 'rss', label: MEMORY_FIGURE_LABELS.rss, kib: detail.rss_kib }
    return { kind: 'unknown', label: MEMORY_FIGURE_LABELS.unknown, kib: null }
  }
  if (row.rssKb !== null) return { kind: 'streamed', label: MEMORY_FIGURE_LABELS.streamed, kib: row.rssKb }
  return { kind: 'unknown', label: MEMORY_FIGURE_LABELS.unknown, kib: null }
}

export type ResourceSortMode = 'memory' | 'stable'

function compareSlotThenName(a: ResourceRow, b: ResourceRow): number {
  const as = a.slot || Number.MAX_SAFE_INTEGER
  const bs = b.slot || Number.MAX_SAFE_INTEGER
  if (as !== bs) return as - bs
  return a.name.localeCompare(b.name)
}

/**
 * Deterministic row ordering. `stable` is workspace, then tab, then
 * slot, then name (unencoded workspace/tab and unknown slot trail) —
 * a total order on the stable name/slot keys, immune to duplicate
 * titles and directories. `memory` orders heaviest-first only within
 * one figure kind (charge, RSS, streamed, unknown partitions, in that
 * display order); unknown figures trail. Returns a new array.
 */
export function sortResourceRows(rows: readonly ResourceRow[], mode: ResourceSortMode): ResourceRow[] {
  if (mode === 'stable') {
    return [...rows].sort((a, b) => {
      const aws = a.ws ?? Number.MAX_SAFE_INTEGER
      const bws = b.ws ?? Number.MAX_SAFE_INTEGER
      if (aws !== bws) return aws - bws
      const atab = a.tab ?? Number.MAX_SAFE_INTEGER
      const btab = b.tab ?? Number.MAX_SAFE_INTEGER
      if (atab !== btab) return atab - btab
      return compareSlotThenName(a, b)
    })
  }
  const figures = new Map<ResourceRow, MemoryFigure>()
  for (const row of rows) figures.set(row, memoryFigure(row))
  return [...rows].sort((a, b) => {
    const af = figures.get(a)!
    const bf = figures.get(b)!
    const rank = MEMORY_FIGURE_KIND_RANK[af.kind] - MEMORY_FIGURE_KIND_RANK[bf.kind]
    if (rank !== 0) return rank
    const am = af.kib ?? -1
    const bm = bf.kib ?? -1
    if (am !== bm) return bm - am
    return compareSlotThenName(a, b)
  })
}

/** Plain-language age of a detailed sample. A missing/invalid stamp, or
 *  one ahead of this clock, is reported as unknown — never clamped
 *  into a reassuring "just now". */
export function memorySampleAgeLabel(sampledAtMs: number, nowMs: number): string {
  if (!Number.isFinite(sampledAtMs) || !Number.isFinite(nowMs) || sampledAtMs <= 0) return 'sample age unknown'
  if (sampledAtMs > nowMs) return 'sample time ahead of this clock — age unknown'
  const ageMs = nowMs - sampledAtMs
  if (ageMs < 5000) return 'sampled just now'
  const seconds = Math.floor(ageMs / 1000)
  if (seconds < 60) return `sampled ${seconds}s ago`
  const minutes = Math.floor(seconds / 60)
  if (minutes < 60) return `sampled ${minutes}m ago`
  const hours = Math.floor(minutes / 60)
  if (hours < 48) return `sampled ${hours}h ago`
  return `sampled ${Math.floor(hours / 24)}d ago`
}

/**
 * Match a solicited `MemoryDetails` report onto live sessions by name AND
 * slot. A detail whose name matches but whose known slot differs is a
 * different incarnation (the slot was reused) and is dropped; a detail for
 * a name no live session has is dropped too. A 0 slot on either side means
 * "unknown" (older daemon) and does not veto a name match. The report's
 * incarnation ids are never surfaced.
 */
export function matchMemoryDetails(
  sessions: readonly { name: string; slot?: number | undefined }[],
  report: MemoryDetailsReport | null | undefined,
): Map<string, MemoryDetail> {
  const matched = new Map<string, MemoryDetail>()
  if (!report || report.source === MEMORY_SOURCE_UNAVAILABLE) return matched
  const byName = new Map<string, { name: string; slot?: number | undefined }>()
  for (const session of sessions) {
    if (!byName.has(session.name)) byName.set(session.name, session)
  }
  for (const detail of report.sessions) {
    // A row whose own source is unavailable carries no trustworthy
    // reading, whatever source the report as a whole claims.
    if (detail.source === MEMORY_SOURCE_UNAVAILABLE) continue
    const session = byName.get(detail.name)
    if (!session || matched.has(detail.name)) continue
    const detailSlot = detail.slot || 0
    const sessionSlot = session.slot ?? 0
    if (detailSlot !== 0 && sessionSlot !== 0 && detailSlot !== sessionSlot) continue
    matched.set(detail.name, detail)
  }
  return matched
}

/**
 * Attach matched details to rows and order them with the memory sort
 * (heaviest first within each figure kind — a streamed reading never
 * outranks or substitutes for a detailed charge/RSS figure). With no
 * matches the rows pass through untouched — the legacy display keeps
 * its order and its readings, never a zero invented from an absent
 * counter.
 */
export function applyMemoryDetails(rows: readonly ResourceRow[], report: MemoryDetailsReport | null | undefined): ResourceRow[] {
  const matched = matchMemoryDetails(rows, report)
  if (matched.size === 0) return rows as ResourceRow[]
  return sortResourceRows(
    rows.map((row): ResourceRow => ({ ...row, memoryDetail: matched.get(row.name) ?? undefined })),
    'memory',
  )
}

/** Other daemon sessions that share this row's workspace and tab. */
export function tabPeerNames(rows: readonly ResourceRow[], name: string): string[] {
  return [...(indexResourceRows(rows).peersByName.get(name) ?? [name])]
}

/** A measured figure at or above this size is worth a human look in
 *  the review list. A plain-language cutoff for attention — it is not
 *  an estimate of what freezing would save. */
export const MEMORY_HEAVY_THRESHOLD_KIB = 256 * 1024

export type ReviewExclusionReason =
  | 'exited'
  | 'protected'
  | 'frozen-by-you'
  | 'parked-for-pressure'
  | 'shell-fallback'
  | 'shell'
  | 'unsupervised'
  | 'memory-unavailable'
  | 'incomplete-reading'
  | 'unbound'
  | 'below-threshold'

export function reviewExclusionLabel(reason: ReviewExclusionReason): string {
  switch (reason) {
    case 'exited': return 'exited'
    case 'protected': return 'protected'
    case 'frozen-by-you': return 'frozen by you'
    case 'parked-for-pressure': return 'parked for resources/memory'
    case 'shell-fallback': return 'shell fallback'
    case 'shell': return 'shell'
    case 'unsupervised': return 'not supervised'
    case 'memory-unavailable': return 'memory unavailable'
    case 'incomplete-reading': return 'incomplete reading'
    case 'unbound': return 'unbound reading'
    case 'below-threshold': return 'below review threshold'
  }
}

export interface ReviewExclusion {
  name: string
  slot: number
  reason: ReviewExclusionReason
}

export interface MemoryHeavyReview {
  /** Eligible for explicit human review, heaviest-first within each
   *  figure kind. Eligibility only means "a supervised, running agent
   *  with a trustworthy heavy reading" — never that it is idle, safe
   *  to stop, or would save a particular amount. */
  candidates: ResourceRow[]
  excluded: ReviewExclusion[]
}

/** Stable selection identity: the session name plus its slot plus the
 *  detailed reading's incarnation, so a reused name/slot under a new
 *  incarnation is a different (unselected) target — a selection made
 *  against one incarnation can never fire on its replacement. Rows
 *  with no detailed reading carry an empty incarnation segment. */
export function reviewSelectionKey(row: Pick<ResourceRow, 'name' | 'slot' | 'memoryDetail'>): string {
  return `${row.name}\0${row.slot || 0}\0${row.memoryDetail?.incarnation ?? ''}`
}

/** True when the row's detailed reading is bound to this exact live
 *  incarnation: a known incarnation (not the older-daemon `0`/empty
 *  placeholder) read for the row's known slot. Name+slot alone do not
 *  bind an incarnation — slots are reused — so streamed-only rows and
 *  `0`-incarnation details are unbound and never join the multi-freeze
 *  review. Their live per-row Freeze buttons are unaffected. */
export function hasBoundIncarnation(row: Pick<ResourceRow, 'slot' | 'memoryDetail'>): boolean {
  const detail = row.memoryDetail
  if (!detail) return false
  if (!detail.incarnation || detail.incarnation === '0') return false
  return row.slot !== 0 && detail.slot === row.slot
}

function reviewExclusionReason(row: ResourceRow, thresholdKib: number): ReviewExclusionReason | null {
  if (!row.alive) return 'exited'
  if (row.protected) return 'protected'
  if (isUserFrozenRow(row)) return 'frozen-by-you'
  if (row.runState === 'resource-suspended' || row.runState === 'memory-suspended') return 'parked-for-pressure'
  if (row.runState === 'shell-fallback') return 'shell-fallback'
  if (!isAgentKind(row.kind)) return 'shell'
  // Fail closed: only the two known supervised-running phases qualify.
  // A null/absent phase (hand-started agent, older daemon), a failed
  // transition, or any future phase string is unsupervised here.
  if (row.runState !== 'claude' && row.runState !== 'claude-retrying') return 'unsupervised'
  const figure = memoryFigure(row)
  if (figure.kib === null) return 'memory-unavailable'
  if (row.memoryDetail?.partial) return 'incomplete-reading'
  if (figure.kib < thresholdKib) return 'below-threshold'
  // Bound multi-freeze only: the reviewed figure must belong to this
  // exact incarnation. Unbound rows keep their live individual
  // Freeze button in the main list.
  if (!hasBoundIncarnation(row)) return 'unbound'
  return null
}

/**
 * Partition rows into explicit-review candidates and exclusions with
 * the first matching reason, in row order. Duplicate name/slot keys
 * are considered once (first row wins, as in `indexResourceRows`).
 */
export function reviewMemoryHeavy(
  rows: readonly ResourceRow[],
  thresholdKib: number = MEMORY_HEAVY_THRESHOLD_KIB,
): MemoryHeavyReview {
  const candidates: ResourceRow[] = []
  const excluded: ReviewExclusion[] = []
  const seen = new Set<string>()
  for (const row of rows) {
    const key = reviewSelectionKey(row)
    if (seen.has(key)) continue
    seen.add(key)
    const reason = reviewExclusionReason(row, thresholdKib)
    if (reason) excluded.push({ name: row.name, slot: row.slot, reason })
    else candidates.push(row)
  }
  return { candidates: sortResourceRows(candidates, 'memory'), excluded }
}

export interface ReviewFreezeTarget {
  name: string
  slot: number
  key: string
}

/**
 * The exact freeze targets to act on now: currently eligible
 * candidates the user explicitly selected, minus anything already
 * fired. Recomputed from the rows passed in, so a target that exited,
 * was protected/frozen meanwhile, or now sits in a reused slot
 * (different key) is dropped instead of acted on stale.
 */
export function planReviewFreeze(
  rows: readonly ResourceRow[],
  selectedKeys: ReadonlySet<string>,
  firedKeys: ReadonlySet<string>,
  thresholdKib: number = MEMORY_HEAVY_THRESHOLD_KIB,
  opts?: { readOnly?: boolean | undefined },
): ReviewFreezeTarget[] {
  // A stale connection (dialog read-only while disconnected) never
  // fires a multi-freeze, however fresh the selection looks.
  if (opts?.readOnly) return []
  const targets: ReviewFreezeTarget[] = []
  for (const row of reviewMemoryHeavy(rows, thresholdKib).candidates) {
    const key = reviewSelectionKey(row)
    if (selectedKeys.has(key) && !firedKeys.has(key)) {
      targets.push({ name: row.name, slot: row.slot, key })
    }
  }
  return targets
}

/** True for a held-key repeat of an activation key (Enter/Space).
 *  Repeat keydowns must never re-activate a button: the first press
 *  already fired, and `planReviewFreeze`'s fired-key set only covers
 *  the multi-freeze path. */
export function isRepeatActivationKey(event: { key?: string; repeat?: boolean }): boolean {
  return event.repeat === true && (event.key === 'Enter' || event.key === ' ' || event.key === 'Spacebar')
}
