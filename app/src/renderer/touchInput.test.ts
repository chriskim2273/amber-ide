import { describe, it, expect } from 'vitest'
import {
  arrowSeq, keyBytes, KEY_BAR, takeWholeLines, altScrollKeys, MAX_ALT_KEYS, touchAxisLock,
} from './touchInput'

describe('arrowSeq', () => {
  it('uses CSI in normal mode and SS3 in application mode', () => {
    // A TUI sets application cursor mode; the wrong form types literal junk
    // into the prompt instead of moving the cursor.
    expect(arrowSeq('up', false)).toBe('\x1b[A')
    expect(arrowSeq('up', true)).toBe('\x1bOA')
    expect(arrowSeq('left', false)).toBe('\x1b[D')
    expect(arrowSeq('right', true)).toBe('\x1bOC')
  })

  it('uses the CSI modifier form for ctrl+arrow in either mode', () => {
    expect(arrowSeq('down', true, true)).toBe('\x1b[1;5B')
    expect(arrowSeq('down', false, true)).toBe('\x1b[1;5B')
  })
})

describe('keyBytes', () => {
  it('sends the plain control keys', () => {
    expect(keyBytes('esc', false, false)).toBe('\x1b')
    expect(keyBytes('tab', false, false)).toBe('\t')
    expect(keyBytes('enter', false, false)).toBe('\r')
    expect(keyBytes('slash', false, false)).toBe('/')
    expect(keyBytes('ctrl-c', false, false)).toBe('\x03')
  })

  it('sends CSI Z for shift-tab', () => {
    // claude's mode cycle. A key bar without this fails the primary use case.
    expect(keyBytes('shift-tab', false, false)).toBe('\x1b[Z')
  })

  it('turns a letter into its control code under sticky ctrl', () => {
    expect(keyBytes('c', false, true)).toBe('\x03')
    expect(keyBytes('d', false, true)).toBe('\x04')
    expect(keyBytes(' ', false, true)).toBe('\x00')
    expect(keyBytes('?', false, true)).toBe('\x7f')
    expect(keyBytes('c', false, false)).toBe('c')
  })

  it('sends nothing for the modifier itself', () => {
    expect(keyBytes('ctrl', false, false)).toBe('')
    expect(keyBytes('shift', false, false)).toBe('')
    expect(keyBytes('paste', false, false)).toBe('')
  })

  it('applies sticky shift to tab, arrows, paging and slash', () => {
    expect(keyBytes('tab', false, false, true)).toBe('\x1b[Z')
    expect(keyBytes('tab', false, false, false)).toBe('\t')
    expect(keyBytes('up', true, false, true)).toBe('\x1b[1;2A')
    expect(keyBytes('down', false, true, true)).toBe('\x1b[1;6B')
    expect(keyBytes('page-up', false, false, true)).toBe('\x1b[5;2~')
    expect(keyBytes('page-down', false, true, false)).toBe('\x1b[6;5~')
    expect(keyBytes('slash', false, false, true)).toBe('?')
    expect(keyBytes('a', false, false, true)).toBe('A')
    // Ctrl still wins for letters (control code), shift does not double-apply.
    expect(keyBytes('c', false, true, true)).toBe('\x03')
  })
})

describe('KEY_BAR', () => {
  it('carries every key a TUI session needs from a thumb', () => {
    const keys = KEY_BAR.map((k) => k.key)
    for (const need of ['esc', 'tab', 'shift-tab', 'ctrl', 'shift', 'paste', 'up', 'down', 'left', 'right', 'enter', 'slash', 'ctrl-c']) {
      expect(keys).toContain(need)
    }
  })

  it('keeps interrupt and enter ahead of the scrollable arrow cluster', () => {
    const keys = KEY_BAR.map((k) => k.key)
    expect(keys.indexOf('ctrl-c')).toBeLessThan(keys.indexOf('left'))
    expect(keys.indexOf('enter')).toBeLessThan(keys.indexOf('left'))
  })
})

describe('takeWholeLines', () => {
  it('carries the remainder so a slow drag still moves eventually', () => {
    expect(takeWholeLines(0.6)).toEqual({ whole: 0, rest: 0.6 })
    expect(takeWholeLines(1.4)).toEqual({ whole: 1, rest: expect.closeTo(0.4) })
  })

  it('rounds towards zero in both directions', () => {
    expect(takeWholeLines(-1.4).whole).toBe(-1)
    expect(takeWholeLines(-0.4).whole).toBe(0)
  })
})

describe('touchAxisLock', () => {
  it('stays undecided within the lock threshold in either axis', () => {
    expect(touchAxisLock(0, 0)).toBeNull()
    expect(touchAxisLock(6, 0)).toBeNull()
    expect(touchAxisLock(0, -6)).toBeNull()
    expect(touchAxisLock(-6, 6)).toBeNull()
  })

  it('locks vertical for a mostly-vertical drag past the threshold', () => {
    expect(touchAxisLock(0, 7)).toBe('y')
    expect(touchAxisLock(3, -7)).toBe('y')
    expect(touchAxisLock(-2, 100)).toBe('y')
  })

  it('locks horizontal for a mostly-horizontal drag, ties included', () => {
    // A tie must not scroll the terminal: horizontal stays a native pan.
    expect(touchAxisLock(7, 0)).toBe('x')
    expect(touchAxisLock(7, 7)).toBe('x')
    expect(touchAxisLock(-100, 2)).toBe('x')
  })
})

describe('altScrollKeys', () => {
  it('sends one arrow per line, in the direction of travel', () => {
    expect(altScrollKeys(3, false)).toBe('\x1b[B'.repeat(3))
    expect(altScrollKeys(-2, false)).toBe('\x1b[A'.repeat(2))
    expect(altScrollKeys(2, true)).toBe('\x1bOB'.repeat(2))
  })

  it('caps one gesture so a flick cannot spray hundreds of keys at a TUI', () => {
    expect(altScrollKeys(500, false)).toBe('\x1b[B'.repeat(MAX_ALT_KEYS))
  })

  it('sends nothing for no movement', () => {
    expect(altScrollKeys(0, false)).toBe('')
  })
})
