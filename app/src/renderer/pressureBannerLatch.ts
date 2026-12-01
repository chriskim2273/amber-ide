import { useEffect, useRef, useState } from 'react'
import { memoryLabel } from './memoryLabel'

export { memoryLabel as memoryBannerLabel }

/** A one-sample PSI or memory blip must not mount the banner. */
export const PRESSURE_BANNER_SHOW_AFTER_MS = 8_000
/** Once shown, keep the last snapshot through brief dips so the pane stage does not flap. */
export const PRESSURE_BANNER_HIDE_AFTER_MS = 20_000

export interface BannerLatch<T> {
  shown: T | null
  activeSince: number | null
  clearSince: number | null
  latest: T | null
}

export function initialBannerLatch<T>(): BannerLatch<T> {
  return { shown: null, activeSince: null, clearSince: null, latest: null }
}

/**
 * Show `active` only after it stays non-null for `showAfter`. Keep the last
 * shown value for `hideAfter` after it goes null, so a 1s critical sample
 * never mounts and a short recovery never unmounts. Re-activation during the
 * hide window cancels the clear. `same` keeps an unchanged display payload
 * referentially stable (a critical banner ignores kilobyte jitter).
 */
export function stepBannerLatch<T>(
  latch: BannerLatch<T>,
  active: T | null,
  now: number,
  showAfter = PRESSURE_BANNER_SHOW_AFTER_MS,
  hideAfter = PRESSURE_BANNER_HIDE_AFTER_MS,
  same: (a: T, b: T) => boolean = Object.is,
): BannerLatch<T> {
  if (active !== null) {
    const activeSince = latch.activeSince ?? now
    const latest = latch.latest !== null && same(latch.latest, active) ? latch.latest : active
    let shown = latch.shown
    if (shown !== null) shown = same(shown, active) ? shown : active
    else if (now - activeSince >= showAfter) shown = latest
    if (shown === latch.shown && activeSince === latch.activeSince && latch.clearSince === null && latest === latch.latest) {
      return latch
    }
    return { shown, activeSince, clearSince: null, latest }
  }
  if (latch.shown === null) {
    if (latch.activeSince === null && latch.clearSince === null && latch.latest === null) return latch
    return initialBannerLatch()
  }
  const clearSince = latch.clearSince ?? now
  if (now - clearSince >= hideAfter) return initialBannerLatch()
  if (clearSince === latch.clearSince && latch.activeSince === null) return latch
  return { ...latch, activeSince: null, clearSince }
}

/** Display key for the aggregate memory banner. Matches `fmtMem` rounding. */
export function sameMemoryBanner(
  a: { level: string; currentKb: number; budgetKb: number; blocked: boolean },
  b: { level: string; currentKb: number; budgetKb: number; blocked: boolean },
): boolean {
  if (a.level !== b.level || a.blocked !== b.blocked || a.budgetKb !== b.budgetKb) return false
  if (a.level === 'critical') return true
  return memoryLabel(a.currentKb) === memoryLabel(b.currentKb)
}

export function sameResourceBanner(
  a: { level: string; blocked: boolean; causes: readonly string[] },
  b: { level: string; blocked: boolean; causes: readonly string[] },
): boolean {
  return a.level === b.level && a.blocked === b.blocked
    && a.causes.length === b.causes.length && a.causes.every((cause, i) => cause === b.causes[i])
}

/**
 * Poll the latch so a sustained signal can appear without a fresh daemon
 * event, and a clear can finish after the signal has already gone quiet.
 * The interval does not restart when the payload changes.
 */
export function usePressureBanner<T>(active: T | null, same: (a: T, b: T) => boolean): T | null {
  const latch = useRef(initialBannerLatch<T>())
  const activeRef = useRef(active)
  const sameRef = useRef(same)
  activeRef.current = active
  sameRef.current = same
  const [shown, setShown] = useState<T | null>(null)
  useEffect(() => {
    const tick = (): void => {
      const next = stepBannerLatch(latch.current, activeRef.current, Date.now(), PRESSURE_BANNER_SHOW_AFTER_MS, PRESSURE_BANNER_HIDE_AFTER_MS, sameRef.current)
      latch.current = next
      setShown((prev) => {
        if (Object.is(prev, next.shown)) return prev
        if (prev && next.shown && sameRef.current(prev, next.shown)) return prev
        return next.shown
      })
    }
    tick()
    const id = setInterval(tick, 500)
    return () => clearInterval(id)
  }, [])
  return shown
}
