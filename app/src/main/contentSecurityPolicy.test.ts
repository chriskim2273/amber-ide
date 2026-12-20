import { describe, expect, it } from 'vitest'
import { PRODUCTION_CSP } from './contentSecurityPolicy'

const directive = (name: string): string[] =>
  PRODUCTION_CSP.split(';').map((d) => d.trim().split(/\s+/)).find((d) => d[0] === name)?.slice(1) ?? []

describe('PRODUCTION_CSP', () => {
  // The terminal's image decoders are WebAssembly. Without this source the
  // decoder throws inside xterm's write loop and the pane stops rendering.
  it('lets the terminal image decoders compile WebAssembly', () => {
    expect(directive('script-src')).toContain("'wasm-unsafe-eval'")
  })

  it('still forbids JavaScript eval and inline script', () => {
    expect(directive('script-src')).not.toContain("'unsafe-eval'")
    expect(directive('script-src')).not.toContain("'unsafe-inline'")
  })
})
