import { useRef, useState } from 'react'
import { fmtMem } from './SplitView'
import {
  MEMORY_HEAVY_THRESHOLD_KIB,
  memoryFigure,
  planReviewFreeze,
  reviewExclusionLabel,
  reviewMemoryHeavy,
  reviewSelectionKey,
  type ResourceRow,
} from './resourceManager'

/** Agents that use a lot of memory, to pick from. Nothing happens by itself. */
export function MemoryReview({ rows, readOnly, onFreeze }: {
  rows: readonly ResourceRow[]
  readOnly: boolean
  onFreeze: (name: string) => void
}): JSX.Element | null {
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set())
  // Keys already acted on in this dialog mount. Guards against a held
  // key / double activation firing the same target twice; the row's
  // own state change normally removes it from the review anyway.
  const firedKeys = useRef<Set<string>>(new Set())
  const review = reviewMemoryHeavy(rows)
  if (review.candidates.length === 0) return null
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
    const targets = planReviewFreeze(rows, selected, firedKeys.current, MEMORY_HEAVY_THRESHOLD_KIB, { readOnly })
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
    <details className="task-review" aria-label="memory-heavy review">
      <summary>Review memory-heavy sessions ({review.candidates.length})</summary>
      <p className="dialog-text">
        Supervised running agents with a measured figure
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
    </details>
  )
}
