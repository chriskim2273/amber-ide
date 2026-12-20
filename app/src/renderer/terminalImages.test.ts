import { describe, expect, it, vi } from 'vitest'
import { ImageAddon } from '@xterm/addon-image'
import { installTerminalImages, trimLeadingPartialGraphics } from './terminalImages'

const bytes = (s: string): Uint8Array => new TextEncoder().encode(s)
const text = (b: Uint8Array): string => new TextDecoder().decode(b)

describe('installTerminalImages', () => {
  it('loads the image addon into the terminal', () => {
    const loadAddon = vi.fn()
    const images = installTerminalImages({ loadAddon })
    expect(images).not.toBeNull()
    expect(loadAddon).toHaveBeenCalledTimes(1)
    expect(loadAddon).toHaveBeenCalledWith(expect.any(ImageAddon))
  })

  it('degrades to a text-only terminal when the addon cannot load', () => {
    const loadAddon = vi.fn(() => { throw new Error('no canvas') })
    expect(installTerminalImages({ loadAddon })).toBeNull()
  })
})

describe('trimLeadingPartialGraphics', () => {
  it('drops the tail of a graphics chunk the scrollback cut in half', () => {
    const replay = bytes('QUJDREVGR0g=\x1b\\\x1b_Gm=0;QUJD\x1b\\prompt$ ')
    expect(text(trimLeadingPartialGraphics(replay))).toBe('\x1b_Gm=0;QUJD\x1b\\prompt$ ')
  })

  it('keeps a replay that starts with ordinary output', () => {
    const replay = bytes('hello world\r\n\x1b[0m$ ')
    expect(trimLeadingPartialGraphics(replay)).toBe(replay)
  })

  it('keeps a replay that starts with an escape sequence', () => {
    const replay = bytes('\x1b[?1049h\x1b_Ga=T,f=100;QUJD\x1b\\')
    expect(trimLeadingPartialGraphics(replay)).toBe(replay)
  })

  it('keeps leading text that is followed by some other escape', () => {
    const replay = bytes('QUJDREVG\x1b[31mred')
    expect(trimLeadingPartialGraphics(replay)).toBe(replay)
  })

  it('keeps text that merely precedes a string terminator', () => {
    const replay = bytes('two words\x1b\\rest')
    expect(trimLeadingPartialGraphics(replay)).toBe(replay)
  })

  it('does not scan past one graphics chunk', () => {
    const replay = bytes('A'.repeat(5000) + '\x1b\\rest')
    expect(trimLeadingPartialGraphics(replay)).toBe(replay)
  })

  it('keeps an empty replay', () => {
    const replay = new Uint8Array(0)
    expect(trimLeadingPartialGraphics(replay)).toBe(replay)
  })
})
