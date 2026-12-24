import { useEffect, useRef, useState } from 'react'

const KEY = 'amberPocketSheet'

interface BackWindow {
  history: Pick<History, 'state' | 'pushState' | 'replaceState' | 'go'>
  addEventListener: (type: 'popstate', listener: (event: PopStateEvent) => void) => void
}

export interface BackLevels {
  /** Adds a level on top. Returns what to call when the app itself closes it. */
  open: (close: () => void) => () => void
  /** Closes every level, then goes on once the browser is back below them. */
  closeAll: (then: () => void) => void
}

const levelOf = (state: unknown): number => Number((state as Record<string, unknown> | null)?.[KEY] ?? 0)

/** One history entry for each sheet and question that is open on a phone, so
 *  that the platform's back gesture closes the top one. Entries are only added
 *  when something opens, which takes a tap: browsers skip those a page adds by
 *  itself. */
export function createBackLevels(win: BackWindow): BackLevels {
  const levels: Array<{ close: () => void }> = []
  let entries = 0
  /** Where we sent the browser, until it gets there. */
  let goingTo: number | null = null
  let after: (() => void) | null = null

  // Left over from before the page was reloaded.
  if (levelOf(win.history.state) > 0) win.history.replaceState({ ...(win.history.state as object), [KEY]: undefined }, '')

  const closeAbove = (count: number): void => {
    while (levels.length > count) levels.pop()!.close()
  }
  const goTo = (count: number): boolean => {
    const steps = entries - count
    // Somebody else's entry is on top: leave it alone.
    if (levelOf(win.history.state) === 0) {
      entries = count
      return false
    }
    goingTo = count
    win.history.go(-steps)
    return true
  }
  const settle = (): void => {
    if (goingTo !== null) return
    while (entries < levels.length) {
      entries += 1
      win.history.pushState({ ...(win.history.state as object | null), [KEY]: entries }, '')
    }
    if (entries > levels.length) goTo(levels.length)
  }
  const finish = (): void => {
    closeAbove(0)
    const then = after
    after = null
    then?.()
  }

  win.addEventListener('popstate', (event) => {
    // Also after the forward gesture or a reload, when nothing is open for an
    // entry any more: `settle` leaves it again.
    entries = levelOf(event.state)
    // By now there may be a new level on top, which isn't meant.
    if (entries !== goingTo) closeAbove(entries)
    goingTo = null
    if (after && (entries === 0 || !goTo(0))) finish()
    settle()
  })

  return {
    open: (close) => {
      const level = { close }
      levels.push(level)
      // One level may replace another in the same update.
      queueMicrotask(settle)
      return () => {
        const at = levels.indexOf(level)
        if (at < 0) return
        levels.splice(at, 1)
        queueMicrotask(settle)
      }
    },
    closeAll: (then) => {
      after = then
      if (goingTo === null && (entries === 0 || !goTo(0))) finish()
    },
  }
}

let shared: { win: Window; levels: BackLevels } | null = null

export function backLevels(): BackLevels {
  if (shared?.win !== window) shared = { win: window, levels: createBackLevels(window) }
  return shared.levels
}

export function useBackLevel(open: boolean, close: () => void): void {
  const latest = useRef(close)
  latest.current = close
  // Another sheet may open in the update that closes this one, and `open`
  // stays true. It needs a level of its own.
  const [closed, setClosed] = useState(0)
  useEffect(() => open ? backLevels().open(() => {
    setClosed((times) => times + 1)
    latest.current()
  }) : undefined, [open, closed])
}
