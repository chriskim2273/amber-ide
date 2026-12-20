import { ImageAddon } from '@xterm/addon-image'
import type { Terminal } from '@xterm/xterm'

/**
 * Per-terminal cap on decoded image pixels the addon retains. The addon's
 * default is 128 MB, and every pane is its own terminal that stays mounted.
 */
export const IMAGE_STORAGE_LIMIT_MB = 32

/** Kitty's protocol sends at most this many payload bytes per escape. */
const KITTY_CHUNK_BYTES = 4096

export interface TerminalImages {
  /** Drop every stored image. `term.reset()` does not reach the addon. */
  reset(): void
}

/**
 * Inline terminal images: Kitty graphics (what Codex's file preview emits),
 * plus the addon's Sixel and iTerm protocols. The daemon advertises this to
 * pane programs with `KITTY_WINDOW_ID`.
 *
 * Optional by construction: a terminal that cannot load the addon stays a
 * working text terminal, and programs that send images get nothing drawn.
 */
export function installTerminalImages(term: Pick<Terminal, 'loadAddon'>): TerminalImages | null {
  try {
    const addon = new ImageAddon({ kittySupport: true, storageLimit: IMAGE_STORAGE_LIMIT_MB })
    term.loadAddon(addon)
    return { reset: () => addon.reset() }
  } catch {
    return null
  }
}

function isBase64(byte: number): boolean {
  return (
    (byte >= 0x41 && byte <= 0x5a) || // A-Z
    (byte >= 0x61 && byte <= 0x7a) || // a-z
    (byte >= 0x30 && byte <= 0x39) || // 0-9
    byte === 0x2b || byte === 0x2f || byte === 0x3d // + / =
  )
}

/**
 * The daemon's scrollback is a byte ring, so a replay can begin in the middle
 * of an image transfer. The terminal would print the rest of that chunk — up
 * to 4 KB of base64 — as text at the top of the scrollback.
 *
 * Drop it only when the replay opens with nothing but base64 followed by a
 * string terminator (`ESC \`), within one chunk's length. Anything else is
 * returned untouched, as the same array.
 */
export function trimLeadingPartialGraphics(data: Uint8Array): Uint8Array {
  const limit = Math.min(data.length - 1, KITTY_CHUNK_BYTES + 1)
  for (let i = 0; i < limit; i += 1) {
    const byte = data[i] ?? 0
    if (byte === 0x1b) {
      return i > 0 && data[i + 1] === 0x5c ? data.subarray(i + 2) : data
    }
    if (!isBase64(byte)) return data
  }
  return data
}
