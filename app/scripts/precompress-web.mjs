#!/usr/bin/env node
// Precompress the immutable JS/CSS of the web bundle (W4): sibling `.gz`
// (gzip, mtime 0 for determinism) and `.br` (Brotli quality 6) files next to
// the originals, which are preserved untouched. `amber web` negotiates
// between them at serve time (`crates/amber/src/web.rs`); there is no
// runtime compressor. Only Vite content-hashed assets under `assets/` are
// compressed — they are the only files served with an immutable cache
// policy, so a warm revisit costs zero payload bytes.
//
// Usage: node scripts/precompress-web.mjs <built-web-directory>
import { readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { brotliCompressSync, constants, gzipSync } from 'node:zlib'
import { fileURLToPath } from 'node:url'

// Mirrors `is_hashed_asset` in crates/amber/src/web.rs: `name-<hash>.js|css`
// with Vite's 8-character hash from the base64url alphabet. The server
// anchors on exactly 8 chars because the hash itself may contain `-`.
const HASHED = /-[A-Za-z0-9_-]{8}\.(?:js|css)$/

export function precompressDir(outDir) {
  const assetsDir = join(outDir, 'assets')
  let names
  try {
    names = readdirSync(assetsDir)
  } catch {
    return []
  }
  const written = []
  for (const name of names.sort()) {
    if (!HASHED.test(name)) continue
    const body = readFileSync(join(assetsDir, name))
    const gz = gzipSync(body, { level: 9, mtime: 0 })
    const br = brotliCompressSync(body, {
      params: { [constants.BROTLI_PARAM_QUALITY]: 6 },
    })
    writeFileSync(join(assetsDir, `${name}.gz`), gz)
    writeFileSync(join(assetsDir, `${name}.br`), br)
    written.push({ name, raw: body.length, gz: gz.length, br: br.length })
  }
  return written
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const outDir = process.argv[2]
  if (!outDir) {
    console.error('usage: precompress-web.mjs <built-web-directory>')
    process.exit(2)
  }
  const written = precompressDir(outDir)
  for (const w of written) {
    console.log(`${w.name}: ${w.raw} -> gzip ${w.gz}, brotli ${w.br}`)
  }
  console.log(`precompressed ${written.length} hashed asset(s) in ${outDir}`)
}
