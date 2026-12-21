import { defineConfig, externalizeDepsPlugin } from 'electron-vite'
import react from '@vitejs/plugin-react'
import { resolve } from 'node:path'

export default defineConfig({
  main: {
    plugins: [externalizeDepsPlugin()],
    build: {
      rollupOptions: {
        input: {
          index: resolve('src/main/index.ts'),
          client: resolve('src/client/index.ts'),
        },
      },
    },
  },
  preload: {
    plugins: [externalizeDepsPlugin()],
    // Electron loads preload in a sandboxed CommonJS context — it cannot use an
    // ESM (.mjs) preload. package.json is "type": "module", so force CJS output
    // with a .cjs extension so Node treats it as CommonJS.
    build: {
      rollupOptions: { output: { format: 'cjs', entryFileNames: '[name].cjs' } },
    },
  },
  renderer: {
    plugins: [react()],
    // Dev dependency optimizer: pin the esbuild target to es2022 (the
    // tsconfig and web-build target). Vite's default optimizer target list
    // includes safari14, and esbuild cannot lower destructuring for it —
    // pre-bundling CodeMirror, marked, and xterm failed with "Transforming
    // destructuring ... is not supported yet", breaking `electron-vite dev`.
    // The renderer runs in current Chromium, so es2022 needs no lowering.
    optimizeDeps: {
      esbuildOptions: { target: 'es2022' },
    },
    build: { rollupOptions: { input: resolve('src/renderer/index.html') } },
  },
})
