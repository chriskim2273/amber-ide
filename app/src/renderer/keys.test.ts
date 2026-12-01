import { describe, it, expect, afterEach, vi } from 'vitest'
import { appChord, chordLabel, CHORD_TABLE, findBarPassthrough, modLabel } from './keys'

// keys.ts branches on navigator.platform (mac -> Cmd, else -> Ctrl+Shift). The
// tests stub the global per case; Node ships a read-only `navigator`, so use
// vi.stubGlobal (defineProperty under the hood) and restore after each test.
afterEach(() => { vi.unstubAllGlobals() })

function setPlatform(platform: string): void {
  vi.stubGlobal('navigator', { platform })
}

interface KeyInit { key: string; meta?: boolean; ctrl?: boolean; shift?: boolean; alt?: boolean }
const key = (i: KeyInit): { key: string; metaKey: boolean; ctrlKey: boolean; shiftKey: boolean; altKey: boolean } => ({
  key: i.key, metaKey: !!i.meta, ctrlKey: !!i.ctrl, shiftKey: !!i.shift, altKey: !!i.alt,
})

describe('appChord (mac / Cmd modifier)', () => {
  const mac = 'MacIntel'
  it('maps every chord under Cmd', () => {
    setPlatform(mac)
    expect(appChord(key({ key: 't', meta: true }))).toEqual({ type: 'new-tab' })
    expect(appChord(key({ key: 'Enter', meta: true }))).toEqual({ type: 'new-pane' })
    expect(appChord(key({ key: 'w', meta: true }))).toEqual({ type: 'close' })
    expect(appChord(key({ key: '[', meta: true }))).toEqual({ type: 'prev-tab' })
    expect(appChord(key({ key: ']', meta: true }))).toEqual({ type: 'next-tab' })
    expect(appChord(key({ key: '1', meta: true }))).toEqual({ type: 'tab', n: 1 })
    expect(appChord(key({ key: '9', meta: true }))).toEqual({ type: 'tab', n: 9 })
  })
  it('is case-insensitive on the key', () => {
    setPlatform(mac)
    expect(appChord(key({ key: 'T', meta: true }))).toEqual({ type: 'new-tab' })
    expect(appChord(key({ key: 'W', meta: true }))).toEqual({ type: 'close' })
  })
  it('requires Cmd and rejects Cmd+Ctrl combos', () => {
    setPlatform(mac)
    expect(appChord(key({ key: 't' }))).toBeNull()
    expect(appChord(key({ key: 't', ctrl: true, shift: true }))).toBeNull()
    expect(appChord(key({ key: 't', meta: true, ctrl: true }))).toBeNull()
  })
})

describe('appChord (non-mac / Ctrl+Shift modifier)', () => {
  const linux = 'Linux x86_64'
  it('maps chords only under Ctrl+Shift', () => {
    setPlatform(linux)
    expect(appChord(key({ key: 't', ctrl: true, shift: true }))).toEqual({ type: 'new-tab' })
    expect(appChord(key({ key: 'enter', ctrl: true, shift: true }))).toEqual({ type: 'new-pane' })
    expect(appChord(key({ key: 'w', ctrl: true, shift: true }))).toEqual({ type: 'close' })
    expect(appChord(key({ key: '[', ctrl: true, shift: true }))).toEqual({ type: 'prev-tab' })
    expect(appChord(key({ key: ']', ctrl: true, shift: true }))).toEqual({ type: 'next-tab' })
    expect(appChord(key({ key: '3', ctrl: true, shift: true }))).toEqual({ type: 'tab', n: 3 })
  })
  it('rejects bare Ctrl (no Shift) and Cmd on linux', () => {
    setPlatform(linux)
    expect(appChord(key({ key: 't', ctrl: true }))).toBeNull()
    expect(appChord(key({ key: 't', meta: true }))).toBeNull()
    expect(appChord(key({ key: 't', ctrl: true, shift: true, meta: true }))).toBeNull()
  })
})

describe('appChord (shared edge cases)', () => {
  it('Alt always disqualifies a chord', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: 't', meta: true, alt: true }))).toBeNull()
    setPlatform('Linux x86_64')
    expect(appChord(key({ key: 't', ctrl: true, shift: true, alt: true }))).toBeNull()
  })
  it('unmapped keys under the right modifier return null', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: 'q', meta: true }))).toBeNull()
    expect(appChord(key({ key: 'Tab', meta: true }))).toBeNull()
  })
})

describe('appChord (font size)', () => {
  it('maps Cmd += / - / 0 on mac (and shift-alias forms)', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: '=', meta: true }))).toEqual({ type: 'font-bigger' })
    expect(appChord(key({ key: '+', meta: true }))).toEqual({ type: 'font-bigger' })
    expect(appChord(key({ key: '-', meta: true }))).toEqual({ type: 'font-smaller' })
    expect(appChord(key({ key: '_', meta: true }))).toEqual({ type: 'font-smaller' })
    expect(appChord(key({ key: '0', meta: true }))).toEqual({ type: 'font-reset' })
    expect(appChord(key({ key: ')', meta: true }))).toEqual({ type: 'font-reset' })
  })
  it('maps Ctrl+Shift chords (shift renames the key) on linux', () => {
    setPlatform('Linux x86_64')
    // Shift is held for the modifier, so '=' arrives as '+', '-' as '_', '0' as ')'.
    expect(appChord(key({ key: '+', ctrl: true, shift: true }))).toEqual({ type: 'font-bigger' })
    expect(appChord(key({ key: '_', ctrl: true, shift: true }))).toEqual({ type: 'font-smaller' })
    expect(appChord(key({ key: ')', ctrl: true, shift: true }))).toEqual({ type: 'font-reset' })
  })
  it('renders labels matching the brief', () => {
    setPlatform('MacIntel')
    expect(chordLabel('font-bigger')).toBe('⌘=')
    expect(chordLabel('font-smaller')).toBe('⌘-')
    expect(chordLabel('font-reset')).toBe('⌘0')
    setPlatform('Linux x86_64')
    expect(chordLabel('font-bigger')).toBe('Ctrl+Shift+=')
    expect(chordLabel('font-smaller')).toBe('Ctrl+Shift+-')
    expect(chordLabel('font-reset')).toBe('Ctrl+Shift+0')
  })
})

describe('appChord (directional focus)', () => {
  it('maps Cmd+Arrow to focus chords on mac', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: 'ArrowLeft', meta: true }))).toEqual({ type: 'focus-left' })
    expect(appChord(key({ key: 'ArrowRight', meta: true }))).toEqual({ type: 'focus-right' })
    expect(appChord(key({ key: 'ArrowUp', meta: true }))).toEqual({ type: 'focus-up' })
    expect(appChord(key({ key: 'ArrowDown', meta: true }))).toEqual({ type: 'focus-down' })
  })
  it('maps Ctrl+Shift+Arrow to focus chords on linux', () => {
    setPlatform('Linux x86_64')
    expect(appChord(key({ key: 'ArrowLeft', ctrl: true, shift: true }))).toEqual({ type: 'focus-left' })
    expect(appChord(key({ key: 'ArrowDown', ctrl: true, shift: true }))).toEqual({ type: 'focus-down' })
  })
})

describe('appChord (find)', () => {
  it('maps Cmd+F (and Cmd+Shift+F form) to find on mac', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: 'f', meta: true }))).toEqual({ type: 'find' })
    expect(appChord(key({ key: 'F', meta: true, shift: true }))).toEqual({ type: 'find' })
  })
  it('maps Ctrl+Shift+F to find on linux', () => {
    setPlatform('Linux x86_64')
    expect(appChord(key({ key: 'f', ctrl: true, shift: true }))).toEqual({ type: 'find' })
    expect(appChord(key({ key: 'F', ctrl: true, shift: true }))).toEqual({ type: 'find' })
  })
  it('renders the find label per platform', () => {
    setPlatform('MacIntel')
    expect(chordLabel('find')).toBe('⌘F')
    setPlatform('Linux x86_64')
    expect(chordLabel('find')).toBe('Ctrl+Shift+F')
  })
})

describe('appChord (help)', () => {
  it('maps Cmd+/ (and Cmd+Shift+? form) on mac', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: '/', meta: true }))).toEqual({ type: 'help' })
    expect(appChord(key({ key: '?', meta: true }))).toEqual({ type: 'help' })
  })
  it('maps Ctrl+Shift+/ (arriving as ?) on linux', () => {
    setPlatform('Linux x86_64')
    expect(appChord(key({ key: '?', ctrl: true, shift: true }))).toEqual({ type: 'help' })
    expect(appChord(key({ key: '/', ctrl: true, shift: true }))).toEqual({ type: 'help' })
  })
})

describe('appChord (zoom — mac needs Shift to dodge the Cmd+M Minimize accelerator)', () => {
  it('requires Cmd+Shift+M on mac; plain Cmd+M does NOT zoom', () => {
    setPlatform('MacIntel')
    // e.key for Cmd+Shift+M is uppercase 'M' — matching normalizes case.
    expect(appChord(key({ key: 'M', meta: true, shift: true }))).toEqual({ type: 'zoom' })
    expect(appChord(key({ key: 'm', meta: true }))).toBeNull()
  })
  it('leaves non-macShift chords shift-agnostic on mac', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: 't', meta: true }))).toEqual({ type: 'new-tab' })
    expect(appChord(key({ key: 't', meta: true, shift: true }))).toEqual({ type: 'new-tab' })
  })
  it('maps Ctrl+Shift+M to zoom on linux (unchanged)', () => {
    setPlatform('Linux x86_64')
    expect(appChord(key({ key: 'm', ctrl: true, shift: true }))).toEqual({ type: 'zoom' })
    expect(appChord(key({ key: 'M', ctrl: true, shift: true }))).toEqual({ type: 'zoom' })
  })
  it('renders the zoom label per platform', () => {
    setPlatform('MacIntel')
    expect(chordLabel('zoom')).toBe('⌘⇧M')
    setPlatform('Linux x86_64')
    expect(chordLabel('zoom')).toBe('Ctrl+Shift+M')
  })
})

describe('appChord (freeze)', () => {
  it('maps Cmd+P (and Cmd+Shift+P form) to freeze on mac', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: 'p', meta: true }))).toEqual({ type: 'freeze' })
    expect(appChord(key({ key: 'P', meta: true, shift: true }))).toEqual({ type: 'freeze' })
  })
  it('maps Ctrl+Shift+P to freeze on linux', () => {
    setPlatform('Linux x86_64')
    expect(appChord(key({ key: 'p', ctrl: true, shift: true }))).toEqual({ type: 'freeze' })
    expect(appChord(key({ key: 'P', ctrl: true, shift: true }))).toEqual({ type: 'freeze' })
  })
  it('renders the freeze label per platform', () => {
    setPlatform('MacIntel')
    expect(chordLabel('freeze')).toBe('⌘P')
    setPlatform('Linux x86_64')
    expect(chordLabel('freeze')).toBe('Ctrl+Shift+P')
  })
})

describe('appChord (insert-skip-perms)', () => {
  it('maps Cmd+Y on mac and Ctrl+Shift+Y on linux', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: 'y', meta: true }))).toEqual({ type: 'insert-skip-perms' })
    setPlatform('Linux x86_64')
    expect(appChord(key({ key: 'y', ctrl: true, shift: true }))).toEqual({ type: 'insert-skip-perms' })
  })
})

describe('appChord (copy/paste)', () => {
  it('mac requires Cmd+Shift (dodges the native Edit-menu Cmd+C/V roles)', () => {
    setPlatform('MacIntel')
    expect(appChord(key({ key: 'c', meta: true, shift: true }))).toEqual({ type: 'copy' })
    expect(appChord(key({ key: 'v', meta: true, shift: true }))).toEqual({ type: 'paste' })
    // Plain Cmd+C / Cmd+V are left to the native Edit menu, not our chord.
    expect(appChord(key({ key: 'c', meta: true }))).toBeNull()
    expect(appChord(key({ key: 'v', meta: true }))).toBeNull()
  })
  it('linux maps Ctrl+Shift+C / Ctrl+Shift+V', () => {
    setPlatform('Linux x86_64')
    expect(appChord(key({ key: 'c', ctrl: true, shift: true }))).toEqual({ type: 'copy' })
    expect(appChord(key({ key: 'v', ctrl: true, shift: true }))).toEqual({ type: 'paste' })
    // Bare Ctrl+C stays SIGINT (no chord) so it still interrupts.
    expect(appChord(key({ key: 'c', ctrl: true }))).toBeNull()
  })
})

describe('CHORD_TABLE (single source of truth)', () => {
  it('every entry is matched by appChord under the platform modifier', () => {
    setPlatform('MacIntel')
    for (const entry of CHORD_TABLE) {
      const k = entry.keys[0]!
      // macShift entries require Shift; the rest are shift-agnostic.
      expect(appChord(key({ key: k, meta: true, shift: entry.macShift === true }))).toEqual({ type: entry.action })
    }
  })
  it('exposes action/label/keys for every entry', () => {
    for (const entry of CHORD_TABLE) {
      expect(typeof entry.action).toBe('string')
      expect(typeof entry.label).toBe('string')
      expect(Array.isArray(entry.keys)).toBe(true)
      expect(entry.keys.length).toBeGreaterThan(0)
    }
  })
})

describe('chordLabel / modLabel', () => {
  it('renders the mac Cmd label', () => {
    setPlatform('MacIntel')
    expect(chordLabel('new-pane')).toBe('⌘Enter')
    expect(chordLabel('new-tab')).toBe('⌘T')
    expect(chordLabel('focus-left')).toBe('⌘←')
    expect(modLabel('1–9')).toBe('⌘1–9')
  })
  it('renders the non-mac Ctrl+Shift label', () => {
    setPlatform('Linux x86_64')
    expect(chordLabel('new-pane')).toBe('Ctrl+Shift+Enter')
    expect(chordLabel('new-tab')).toBe('Ctrl+Shift+T')
    expect(chordLabel('close')).toBe('Ctrl+Shift+W')
    expect(chordLabel('help')).toBe('Ctrl+Shift+/')
    expect(modLabel('1–9')).toBe('Ctrl+Shift+1–9')
  })
})

describe('findBarPassthrough', () => {
  // Linux chords: Ctrl+Shift+key. Navigation must bubble out of the find input
  // (tab/pane/palette/help); editing and mutating chords stay swallowed.
  const passthrough = (k: string): boolean | null => {
    const c = appChord(key({ key: k, ctrl: true, shift: true }))
    return c && findBarPassthrough(c)
  }
  it('lets tab and pane navigation through', () => {
    setPlatform('Linux x86_64')
    for (const k of ['[', ']', '1', '9', 'arrowleft', 'arrowright', 'arrowup', 'arrowdown']) {
      expect(passthrough(k)).toBe(true)
    }
  })
  it('lets palette and help through', () => {
    setPlatform('Linux x86_64')
    for (const k of ['k', 'o', 'g', '/']) expect(passthrough(k)).toBe(true)
  })
  it('keeps editing, mutating, and find chords local', () => {
    setPlatform('Linux x86_64')
    // copy/paste (native input behavior), close/zoom/freeze/font (pane
    // mutation), insert-skip-perms (pty write), find (re-fire), new-tab/pane.
    for (const k of ['c', 'v', 'w', 'm', 'p', '=', '-', '0', 'y', 'f', 't', 'enter']) {
      const c = appChord(key({ key: k, ctrl: true, shift: true }))
      expect(c).not.toBeNull()
      expect(c && findBarPassthrough(c)).toBe(false)
    }
  })
})
