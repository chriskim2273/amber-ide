import { useRef, useState } from 'react'
import { Icon } from './Icon'
import { fmtMem } from './SplitView'
import type { MemoryDetailsReport } from '../shared/proto'
import type { ResourceRow, ResourceSortMode } from './resourceManager'
import {
  MEMORY_HEAVY_THRESHOLD_KIB,
  applyMemoryDetails,
  indexResourceRows,
  isRepeatActivationKey,
  memoryDetailBreakdown,
  memoryFigure,
  memorySampleAgeLabel,
  memorySourceLabel,
  planReviewFreeze,
  resourceGroupLabel,
  reviewExclusionLabel,
  reviewMemoryHeavy,
  reviewSelectionKey,
  sortResourceRows,
} from './resourceManager'

const FIGURE_CELL_LABEL = { charge: 'charge', rss: 'RSS', streamed: 'measured', unknown: 'unavailable' } as const

export function ResourceManager({ rows, readOnly, memoryDetails, memoryDetailsLoading, nowMs, onClose, onFreeze, onUnfreeze, onProtect, onUnprotect, onKill, onFreezeTab, onUnfreezeTab }: {
  rows: ResourceRow[]
  readOnly?: boolean
  /** Solicited detailed-memory snapshot, already matched to live rows by
   *  name+slot. Absent = legacy daemon: the streamed readings stand alone. */
  memoryDetails?: MemoryDetailsReport | null
  memoryDetailsLoading?: boolean
  /** Clock for the detailed sample's age; defaults to the render time. */
  nowMs?: number
  onClose: () => void
  onFreeze: (name: string) => void
  onUnfreeze: (name: string) => void
  onProtect?: (name: string) => void
  onUnprotect?: (name: string) => void
  onKill: (names: string[]) => void
  onFreezeTab: (names: string[]) => void
  onUnfreezeTab: (names: string[]) => void
}): JSX.Element {
  const [sortMode, setSortMode] = useState<ResourceSortMode>('memory')
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set())
  // Keys already acted on in this dialog mount. Guards against a held
  // key / double activation firing the same target twice; the row's
  // own state change normally removes it from the review anyway.
  const firedKeys = useRef<Set<string>>(new Set())
  // Peers, frozen state, totals and workspace/tab groups are indexed
  // once per render instead of re-derived (find/filter) for every row.
  // A detailed snapshot attaches its readings (no streamed fallback);
  // the sort select then orders rows within each group only, so
  // figures of different kinds are never compared against each other.
  const baseRows = memoryDetails ? applyMemoryDetails(rows, memoryDetails) : rows
  const index = indexResourceRows(baseRows)
  const { summary } = index
  // The summary leads with the same per-kind figures the groups and
  // rows show — never the streamed-only subtotal alone, which reads
  // "Unmeasured" for a session only the detailed report measured.
  const hasDetailedFigure = summary.figures.some((figure) => figure.kind === 'charge' || figure.kind === 'rss')
  const summaryPartial = summary.partial || (memoryDetails?.partial ?? false)
  const sessionWord = rows.length === 1 ? 'session' : 'sessions'
  const review = reviewMemoryHeavy(baseRows)
  const selectedCount = review.candidates.filter((row) => selected.has(reviewSelectionKey(row))).length
  const exclusionCounts = new Map<string, number>()
  for (const exclusion of review.excluded) {
    const label = reviewExclusionLabel(exclusion.reason)
    exclusionCounts.set(label, (exclusionCounts.get(label) ?? 0) + 1)
  }
  const freezeSelected = (): void => {
    // Stale connection: a read-only dialog never fires a multi-freeze.
    if (readOnly) return
    // Revalidate against the rows as they are now: a selection made
    // for a session that has since exited, been protected/frozen, or
    // been replaced under a reused slot/incarnation is dropped, never
    // acted on.
    const targets = planReviewFreeze(baseRows, selected, firedKeys.current, MEMORY_HEAVY_THRESHOLD_KIB, { readOnly })
    if (targets.length === 0) return
    for (const target of targets) {
      firedKeys.current.add(target.key)
      onFreeze(target.name)
    }
    setSelected((prev) => {
      const next = new Set(prev)
      for (const target of targets) next.delete(target.key)
      return next
    })
  }
  return (
    <div className="help-overlay" onClick={onClose}>
      <div className="help-card dialog-card sessions-card resource-card" role="dialog" aria-modal="true" aria-label="Resource manager"
        style={{ colorScheme: 'dark' }}
        onKeyDown={(event) => {
          // A held Enter/Space repeats keydown (and button clicks);
          // swallow repeats aimed at a button so one press fires once.
          if (!isRepeatActivationKey(event)) return
          if ((event.target as HTMLElement).closest?.('button')) event.preventDefault()
        }}
        onClick={(event) => event.stopPropagation()}>
        <div className="help-head">
          <span className="help-title">Resource manager ({rows.length})</span>
          <button className="icon-btn" aria-label="close" title="close" onClick={onClose}><Icon name="close" /></button>
        </div>
        <div className="dialog-body">
          <p className="dialog-text">
            Live sessions on this machine, grouped by workspace and tab. Freeze parks an agent and blocks a shell.
            Kill ends the pty. Tab actions cover every daemon session in that tab.
          </p>
          <div className="activity-summary" aria-label="resource summary">
            <span><strong>{rows.length}</strong> {sessionWord}</span>
            <span title="Totals are per measurement kind; charge, process-tree RSS and streamed readings are never added together. Sessions with no trustworthy reading are excluded.">
              {summary.figures.length > 0 ? (
                <>
                  {summary.figures.map((figure, figureIndex) => (
                    <span key={figure.kind}>
                      {figureIndex > 0 ? ' · ' : ''}<strong>{fmtMem(figure.kib)}</strong> {figure.label}
                      {summaryPartial && ` (partial — ${figure.count} of ${rows.length} ${sessionWord})`}
                    </span>
                  ))}
                  {summary.unknownCount > 0 && ` · ${summary.unknownCount} unavailable`}
                </>
              ) : (
                <><strong>Unmeasured</strong> memory</>
              )}
            </span>
            <span><strong>{summary.frozenCount}</strong> frozen</span>
            {memoryDetails ? (
              hasDetailedFigure ? (
                <span title="Detailed per-session memory measured by the daemon for this dialog. Counters the daemon could not read are omitted, never shown as zero.">
                  {memorySampleAgeLabel(memoryDetails.sampled_at_ms, nowMs ?? Date.now())}
                </span>
              ) : (
                <span title="Detailed per-session memory measured by the daemon for this dialog. Counters the daemon could not read are omitted, never shown as zero.">
                  detailed: {memorySourceLabel(memoryDetails.source)}
                  {memoryDetails.partial ? ' · partial' : ''}
                  {' · '}{memorySampleAgeLabel(memoryDetails.sampled_at_ms, nowMs ?? Date.now())}
                </span>
              )
            ) : memoryDetailsLoading ? (
              <span>loading detailed memory…</span>
            ) : null}
          </div>
          <p className="dialog-text">
            <label>
              Sort within workspace/tab{' '}
              <select
                aria-label="Sort sessions within workspace and tab"
                style={{ colorScheme: 'inherit' }}
                value={sortMode}
                onChange={(event) => setSortMode(event.target.value as ResourceSortMode)}
              >
                <option value="memory">Memory, heaviest first</option>
                <option value="stable">Workspace, tab, slot</option>
              </select>
            </label>
          </p>
          {review.candidates.length > 0 && (
            <div className="activity-summary" aria-label="memory-heavy review">
              <p className="dialog-text">
                <strong>Review memory-heavy sessions.</strong> Supervised running agents with a measured figure
                of at least {fmtMem(MEMORY_HEAVY_THRESHOLD_KIB)}. Tick only the sessions you choose to freeze;
                nothing here acts automatically. Freezing parks the agent process: transient in-pane work is
                discarded, and the recorded conversation resumes when unfrozen. A figure is the last measured
                reading, not a promise of how much freezing would free.
              </p>
              <ul className="session-list">
                {review.candidates.map((row) => {
                  const key = reviewSelectionKey(row)
                  const figure = memoryFigure(row)
                  return (
                    <li key={key} className="session-row">
                      <input
                        type="checkbox"
                        checked={selected.has(key)}
                        disabled={readOnly}
                        aria-label={`Review ${row.title} for freezing`}
                        onChange={() => setSelected((prev) => {
                          const next = new Set(prev)
                          if (next.has(key)) next.delete(key)
                          else next.add(key)
                          return next
                        })}
                      />
                      <span className="session-main">
                        <span className="session-name">{row.title}<span className="session-slot"> #{row.slot || '—'}</span></span>
                        <span className="session-sub">
                          {row.kind} · {figure.label} {figure.kib !== null ? fmtMem(figure.kib) : 'unavailable'} · {row.stateLabel}
                        </span>
                      </span>
                    </li>
                  )
                })}
              </ul>
              {exclusionCounts.size > 0 && (
                <p className="dialog-text">
                  Not in this review: {[...exclusionCounts.entries()].map(([label, count]) => `${count} ${label}`).join(' · ')}
                </p>
              )}
              <button disabled={readOnly || selectedCount === 0} className="btn btn-ghost" onClick={freezeSelected}>
                Freeze reviewed selections ({selectedCount})
              </button>
            </div>
          )}
          {rows.length === 0 && <div className="session-empty">No sessions.</div>}
          {index.groups.map((group) => (
            <section key={group.key} aria-label={resourceGroupLabel(group)}>
              <div className="session-sub" title="Subtotals are per measurement kind; charge, process-tree RSS and unidentified streamed readings are never added together.">
                <strong>{resourceGroupLabel(group)}</strong>
                {' — '}
                {group.figures.length > 0
                  ? group.figures.map((figure) => `${figure.label} ${fmtMem(figure.kib)} (${figure.count} of ${group.rows.length} ${group.rows.length === 1 ? 'session' : 'sessions'})`).join(' · ')
                  : 'memory unavailable'}
                {group.unknownCount > 0 && ` · ${group.unknownCount} unavailable`}
                {group.partial && ' · partial'}
              </div>
              <ul className="session-list">
                {sortResourceRows(group.rows, sortMode).map((row) => {
                  const peers = index.peersByName.get(row.name) ?? [row.name]
                  const tabFrozen = index.tabFrozenByName.get(row.name) ?? false
                  const userFrozen = index.userFrozenByName.get(row.name) ?? false
                  const detail = row.memoryDetail
                  const figure = memoryFigure(row)
                  // The lead figure already shows in the memory cell;
                  // the breakdown lists only the other counters.
                  const primaryKey = figure.kind === 'charge' ? 'charged' : figure.kind === 'rss' ? 'rss' : null
                  const breakdown = detail
                    ? memoryDetailBreakdown(detail).filter((entry) => entry.key !== primaryKey)
                    : []
                  const breakdownText = breakdown.map((entry) => `${entry.label} ${fmtMem(entry.kib)}`).join(' · ')
                  return (
                    <li key={row.name} className="session-row resource-row">
                      <span className="session-slot">{row.slot ? `#${row.slot}` : '—'}</span>
                      <span className="session-main">
                        <span className="session-name">
                          {row.title}
                          {!row.alive && <span className="session-tag dead"> exited</span>}
                        </span>
                        <span className="session-sub">
                          {row.kind} · {row.stateLabel}
                          {row.ws !== null ? ` · ws ${row.ws} tab ${row.tab}` : ''}
                          {' · '}{row.cwd}
                          {row.protected && <span className="session-tag protected"> protected</span>}
                          {row.limitUnavailable && <span className="session-tag" title="This system can't limit the memory of this pane"> limit unavailable</span>}
                        </span>
                        {(breakdown.length > 0 || detail?.partial) && (
                          <span className="session-sub" title={breakdownText}>
                            {breakdownText}
                            {(detail?.partial || memoryDetails?.partial) && <span className="session-tag"> partial</span>}
                          </span>
                        )}
                      </span>
                      <span
                        className="resource-mem"
                        title={figure.kib === null ? 'No trustworthy memory reading for this session' : `${figure.label} — last measured reading`}
                      >
                        {figure.kib !== null ? fmtMem(figure.kib) : '—'}
                        {figure.kib !== null && <span className="session-tag"> {FIGURE_CELL_LABEL[figure.kind]}</span>}
                      </span>
                      <span className="resource-actions">
                        {row.alive && (userFrozen
                          ? <button disabled={readOnly} className="btn btn-ghost" onClick={() => onUnfreeze(row.name)}>Unfreeze</button>
                          : <button disabled={readOnly} className="btn btn-ghost" onClick={() => onFreeze(row.name)}>Freeze</button>)}
                        {row.alive && onProtect && onUnprotect && (row.protected
                          ? <button disabled={readOnly} className="btn btn-ghost" title="Allow automatic suspension again" onClick={() => onUnprotect(row.name)}>Unprotect</button>
                          : <button disabled={readOnly} className="btn btn-ghost" title="Never park this session automatically" onClick={() => onProtect(row.name)}>Protect</button>)}
                        {row.ws !== null && peers.length > 0 && (tabFrozen
                          ? <button disabled={readOnly} className="btn btn-ghost" onClick={() => onUnfreezeTab([...peers])}>Unfreeze tab</button>
                          : <button disabled={readOnly} className="btn btn-ghost" onClick={() => onFreezeTab([...peers])}>Freeze tab</button>)}
                        <button disabled={readOnly} className="btn btn-ghost" onClick={() => onKill([row.name])}>Kill</button>
                      </span>
                    </li>
                  )
                })}
              </ul>
            </section>
          ))}
        </div>
      </div>
    </div>
  )
}
