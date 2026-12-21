import { describe, it, expect, beforeEach } from 'vitest'
import {
  stageReplay, takeReplay, beginReplayGeneration, cancelReplayGeneration, pendingReplayCount,
} from './replay'

const bytes = (...xs: number[]) => new Uint8Array(xs)
const text = (d: Uint8Array | undefined) => [...(d ?? [])].map((b) => String.fromCharCode(b)).join('')

describe('staged replay generations', () => {
  beforeEach(() => { cancelReplayGeneration(beginReplayGeneration()) })

  it('consumes staged bytes exactly once', () => {
    stageReplay({ a: bytes(104, 105) })
    expect(text(takeReplay('a'))).toBe('hi')
    expect(takeReplay('a')).toBeUndefined()
    expect(pendingReplayCount()).toBe(0)
  })

  it('keeps still-needed hidden pane data until consumed', () => {
    stageReplay({ hidden: bytes(1), visible: bytes(2) })
    expect(takeReplay('visible')).toEqual(bytes(2))
    // The hidden workspace's pane has not mounted yet; its bytes survive.
    expect(takeReplay('hidden')).toEqual(bytes(1))
  })

  it('replacement: a newer import supersedes unconsumed entries of the older one', () => {
    const gen1 = beginReplayGeneration()
    stageReplay({ old: bytes(1), gone: bytes(2) }, gen1)
    expect(takeReplay('old')).toEqual(bytes(1)) // consumed before replacement
    const gen2 = beginReplayGeneration()
    stageReplay({ fresh: bytes(3) }, gen2)
    expect(takeReplay('gone')).toBeUndefined() // unconsumed old entry dropped, not leaked
    expect(takeReplay('fresh')).toEqual(bytes(3))
    expect(pendingReplayCount()).toBe(0)
  })

  it('failed import preserves the previously staged workspace (nothing staged, nothing dropped)', () => {
    stageReplay({ keep: bytes(9) })
    // A failed import returns before stageReplay is ever called.
    expect(takeReplay('keep')).toEqual(bytes(9))
  })

  it('cancel drops the cancelled generation (aborted navigation / failed load)', () => {
    const gen = beginReplayGeneration()
    stageReplay({ a: bytes(1), b: bytes(2) }, gen)
    cancelReplayGeneration(gen)
    expect(takeReplay('a')).toBeUndefined()
    expect(takeReplay('b')).toBeUndefined()
    expect(pendingReplayCount()).toBe(0)
  })

  it('cancelling a stale generation cannot drop a newer import', () => {
    const gen1 = beginReplayGeneration()
    stageReplay({ old: bytes(1) }, gen1)
    const gen2 = beginReplayGeneration()
    stageReplay({ fresh: bytes(2) }, gen2)
    cancelReplayGeneration(gen1)
    expect(takeReplay('fresh')).toEqual(bytes(2))
  })

  it('a stale generation staging late cannot overwrite a newer import', () => {
    const gen1 = beginReplayGeneration()
    const gen2 = beginReplayGeneration()
    stageReplay({ fresh: bytes(2) }, gen2)
    stageReplay({ stale: bytes(1) }, gen1)
    expect(takeReplay('stale')).toBeUndefined()
    expect(takeReplay('fresh')).toEqual(bytes(2))
  })

  it('timeout-style abandonment: entries survive until consumed or superseded, then release', () => {
    const gen = beginReplayGeneration()
    stageReplay({ a: bytes(1) }, gen)
    // Load timed out before any pane mounted: bytes are still available for a
    // late mount, and the next import releases them by superseding.
    expect(pendingReplayCount()).toBe(1)
    stageReplay({ b: bytes(2) })
    expect(pendingReplayCount()).toBe(1)
    expect(takeReplay('a')).toBeUndefined()
    expect(takeReplay('b')).toEqual(bytes(2))
  })

  it('truncated history starting mid graphics transfer is trimmed on consume', () => {
    // Tail of a Kitty chunk: bare base64 then ST, then real output. The
    // existing partial-graphics handling drops the orphan chunk prefix.
    const raw = new TextEncoder().encode('QUJDRA==\x1b\\prompt$ ')
    stageReplay({ pane: raw })
    expect(text(takeReplay('pane'))).toBe('prompt$ ')
  })

  it('ordinary history is returned untouched', () => {
    const raw = new TextEncoder().encode('hello\x1b_Gm=0;QUJD\x1b\\world')
    stageReplay({ pane: raw })
    expect(takeReplay('pane')).toBe(raw)
  })
})
