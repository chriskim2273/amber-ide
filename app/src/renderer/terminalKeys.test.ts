import { describe, expect, it } from 'vitest'
import { KeyboardInputModeTracker, shiftEnterSequence } from './terminalKeys'

describe('shiftEnterSequence', () => {
  it('reports a real Shift+Enter to Pi using CSI-u', () => {
    expect(shiftEnterSequence('pi')).toBe('\x1b[13;2u')
  })

  it('keeps the negotiation-free Meta+Enter fallback for Claude Code', () => {
    expect(shiftEnterSequence('claude')).toBe('\x1b\r')
  })

  it('keeps the legacy fallback for other terminal programs', () => {
    expect(shiftEnterSequence('shell')).toBe('\x1b\r')
  })

  it('follows split modifyOtherKeys negotiation from Pi launched in a shell pane', () => {
    const tracker = new KeyboardInputModeTracker()
    tracker.feed(new TextEncoder().encode('\x1b[>7u\x1b[?u\x1b[c\x1b[>4;'))
    tracker.feed(new TextEncoder().encode('2m'))
    expect(shiftEnterSequence('shell', tracker.current)).toBe('\x1b[27;2;13~')

    tracker.feed(new TextEncoder().encode('\x1b[<u\x1b[>4;0m'))
    expect(shiftEnterSequence('shell', tracker.current)).toBe('\x1b\r')
  })

  it('uses CSI-u while an application has requested Kitty keyboard mode', () => {
    const tracker = new KeyboardInputModeTracker()
    tracker.feed(new TextEncoder().encode('\x1b[>7u'))
    expect(shiftEnterSequence('shell', tracker.current)).toBe('\x1b[13;2u')
    tracker.feed(new TextEncoder().encode('\x1b[<u'))
    expect(shiftEnterSequence('shell', tracker.current)).toBe('\x1b\r')
  })

  it('matches the whole-feed mode at every two-part split of a mixed stream', () => {
    const enc = (s: string): Uint8Array => new TextEncoder().encode(s)
    const stream = 'plain \x1b[>7u mid \x1b[?u\x1b[c \x1b[>4;2m tail \x1b[<u end'
    const whole = new KeyboardInputModeTracker()
    whole.feed(enc(stream))
    expect(whole.current).toBe('modifyOtherKeys')

    const bytes = enc(stream)
    for (let i = 0; i <= bytes.length; i++) {
      const tracker = new KeyboardInputModeTracker()
      tracker.feed(bytes.subarray(0, i))
      tracker.feed(bytes.subarray(i))
      expect(tracker.current).toBe(whole.current)
    }

    const bytewise = new KeyboardInputModeTracker()
    for (const byte of bytes) bytewise.feed(new Uint8Array([byte]))
    expect(bytewise.current).toBe(whole.current)
  })

  it('keeps a candidate that ends exactly at a slice boundary', () => {
    const enc = (s: string): Uint8Array => new TextEncoder().encode(s)
    const tracker = new KeyboardInputModeTracker()
    tracker.feed(enc('text\x1b'))
    expect(tracker.current).toBe('legacy')
    tracker.feed(enc('[>7u'))
    expect(tracker.current).toBe('kitty')
    tracker.feed(enc('\x1b[<'))
    tracker.feed(enc('u'))
    expect(tracker.current).toBe('legacy')
  })

  it('recovers from malformed and overlong candidates to the next valid sequence', () => {
    const enc = (s: string): Uint8Array => new TextEncoder().encode(s)
    const tracker = new KeyboardInputModeTracker()
    tracker.feed(enc('\x1b[>4;9m')) // not a tracked prefix: modifyOtherKeys stays off
    expect(tracker.current).toBe('legacy')
    tracker.feed(enc(`\x1b[>${'9'.repeat(40)}u`)) // exceeds the candidate cap
    expect(tracker.current).toBe('legacy')
    tracker.feed(enc('\x1b[>7u'))
    expect(tracker.current).toBe('kitty')
    tracker.feed(enc('\x1b\x1b[>4;2m')) // doubled ESC restarts the candidate
    expect(tracker.current).toBe('modifyOtherKeys')
  })

  it('skips ordinary spans without losing the sequences around them', () => {
    const enc = (s: string): Uint8Array => new TextEncoder().encode(s)
    const tracker = new KeyboardInputModeTracker()
    tracker.feed(enc('a'.repeat(200_000)))
    tracker.feed(enc('\x1b[>7u'))
    tracker.feed(enc('b'.repeat(200_000)))
    expect(tracker.current).toBe('kitty')
    tracker.feed(enc('\x1b[>4;2m'.repeat(50)))
    expect(tracker.current).toBe('modifyOtherKeys')
  })
})
