/**
 * The packaged renderer's Content Security Policy.
 *
 * `'wasm-unsafe-eval'` allows compiling WebAssembly and nothing else — the
 * terminal's image decoders (Kitty graphics, Sixel) are WebAssembly modules.
 * JavaScript `eval` and inline script stay forbidden.
 */
export const PRODUCTION_CSP =
  "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; worker-src 'self' blob:"
