// ESLint v9 flat config (replaces the legacy .eslintrc.cjs, which ESLint 9
// no longer reads). Rule coverage is preserved from the old config:
// `eslint:recommended` + `plugin:@typescript-eslint/recommended`, the
// TypeScript parser on TS files, ES2022/module parsing, and browser+node
// globals. The TypeScript entries are scoped to TS files (the preset's own
// base/recommended entries are unscoped upstream); JS files still get the
// core recommended rules and globals, matching the old `--ext .ts,.tsx`
// invocation's coverage or better.
import js from '@eslint/js'
import tsPlugin from '@typescript-eslint/eslint-plugin'
import globals from 'globals'

const tsFiles = ['**/*.ts', '**/*.tsx', '**/*.mts', '**/*.cts']

export default [
  {
    ignores: ['out/**', 'dist/**', 'release/**', 'coverage/**', 'node_modules/**'],
  },
  js.configs.recommended,
  {
    languageOptions: {
      ecmaVersion: 2022,
      sourceType: 'module',
      globals: {
        ...globals.builtin,
        ...globals.browser,
        ...globals.node,
      },
    },
  },
  ...tsPlugin.configs['flat/recommended'].map((entry) => ({ ...entry, files: tsFiles })),
]
