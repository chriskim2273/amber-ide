import { describe, expect, it } from 'vitest'
import { readFile } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { transform } from 'esbuild'
import electronViteConfig from '../electron.vite.config'
import eslintConfig from '../eslint.config.js'

const nodeRequire = createRequire(import.meta.url)

function rendererOptimizeTarget(): unknown {
  const config = electronViteConfig as unknown as {
    renderer?: { optimizeDeps?: { esbuildOptions?: { target?: unknown } } }
  }
  return config.renderer?.optimizeDeps?.esbuildOptions?.target
}

describe('electron.vite.config renderer dependency optimizer', () => {
  it('pins the esbuild target to es2022 instead of the vite default target list', () => {
    // Vite's default optimizer target list includes safari14, which esbuild
    // cannot lower destructuring for. The renderer only runs in current
    // Chromium, and es2022 matches the tsconfig/web-build target.
    expect(rendererOptimizeTarget()).toBe('es2022')
  })

  it('lowers destructuring in the dev-optimizer dependencies at the configured target', async () => {
    const target = rendererOptimizeTarget()
    expect(typeof target).toBe('string')
    for (const id of ['@codemirror/view', 'marked', '@xterm/xterm']) {
      const entry = nodeRequire.resolve(id)
      const code = await readFile(entry, 'utf8')
      // Regression: at vite's default target list these entries fail with
      // "Transforming destructuring ... is not supported yet".
      await expect(transform(code, { target: target as string, loader: 'js' })).resolves.toBeTruthy()
    }
  })
})

describe('eslint.config.js flat config', () => {
  const entries = eslintConfig as unknown as Array<Record<string, unknown>>

  it('ignores build output like the legacy ignorePatterns did', () => {
    const ignores = entries.find((entry) => Array.isArray(entry.ignores))?.ignores as string[]
    expect(ignores).toContain('out/**')
    expect(ignores).toContain('dist/**')
    expect(ignores).toContain('node_modules/**')
  })

  it('keeps the typescript-eslint recommended rules enabled', () => {
    const ruleValues = entries.map((entry) => entry.rules).filter((rules) => rules !== undefined)
    const rules = Object.assign({}, ...ruleValues) as Record<string, unknown>
    // Legacy `extends: plugin:@typescript-eslint/recommended` coverage:
    // present and not switched off.
    expect(rules['@typescript-eslint/no-explicit-any']).toBeTruthy()
    expect(rules['@typescript-eslint/no-unused-vars']).toBeTruthy()
    expect(rules['no-unused-vars']).toBeTruthy()
  })

  it('parses as ES2022 modules with browser and node globals', () => {
    const withGlobals = entries.find(
      (entry) => (entry.languageOptions as Record<string, unknown> | undefined)?.globals !== undefined,
    )
    const languageOptions = withGlobals?.languageOptions as {
      ecmaVersion?: unknown
      sourceType?: unknown
      globals: Record<string, unknown>
    }
    expect(languageOptions.ecmaVersion).toBe(2022)
    expect(languageOptions.sourceType).toBe('module')
    expect(languageOptions.globals).toHaveProperty('window')
    expect(languageOptions.globals).toHaveProperty('process')
  })
})
