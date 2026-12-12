// Real-DOM glue for `amber.ts`'s pure `createAmber`: the only place in the
// web build that touches `WebSocket`, `MessageChannel`, `window.postMessage`
// or `navigator.clipboard`. Never imported by a test — `amber.test.ts` tests
// `createAmber` directly against fakes.

import { createAmber, type SocketLike, type PortLike, type RouterApi, type BrowserApi } from './amber'
import { createGestureClipboard } from './webClipboard'
import type { LoadLayoutResult, SaveLayoutResult, LayoutVersion } from '../shared/layoutFile'
import { slotFromWire, type RouterSlot } from '../shared/routerStatus'

/**
 * Name the machine from the page's own origin.
 *
 * Only a DNS name has labels worth trimming. Splitting an address literal on
 * '.' turned `127.0.0.1` into a header that read "127".
 */
export function webMachineName(hostname: string): string {
  if (hostname === '') return 'amber'
  const ipv6 = hostname.includes(':')
  const ipv4 = /^\d{1,3}(\.\d{1,3}){3}$/.test(hostname)
  if (ipv6 || ipv4) return hostname
  return hostname.split('.')[0] || 'amber'
}


function wsUrl(): string {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${proto}//${location.host}/ws`
}

function connectSocket(): SocketLike {
  const ws = new WebSocket(wsUrl())
  ws.binaryType = 'arraybuffer'
  // Structurally compatible (send/close/readyState/on*) modulo `send`'s wider
  // real signature — a thin cast here keeps `amber.ts` itself DOM-free.
  return ws as unknown as SocketLike
}

// `softwareGl` (spec §3 "Env" row) tells `Pane.tsx` whether to skip xterm's
// WebGL addon. Forced `true` (DOM renderer) rather than probed for real GPU
// support: `Pane.tsx` creates ONE WebGL context per open pane, and browsers
// cap concurrent live contexts (~16 in Chrome, oldest silently evicted past
// the cap) — a busy workspace would repeatedly hit Pane's context-loss/
// DOM-fallback path, and this pivot has never live-verified WebGL contention
// across many simultaneously open panes (the spike ran headless/CDP with
// `softwareGl` hardcoded `true` too, for the same untested-path reason). The
// DOM renderer is correctness-neutral — the spike's own finding — so it's
// the safe default. Flip this to a real `canvas.getContext('webgl')` probe
// once a live-GUI pass has exercised that contention deliberately.
function probeSoftwareGl(): boolean {
  return true
}

// Layout CAS (spec §6): thin `fetch` wrappers over `/api/layout` — the same
// cookie-gated route family as `/api/sessions`/`/api/bootstrap`. `amber.ts`
// stays fetch-free; `main.tsx`'s persist effect does the actual CAS retry/
// merge and only needs these two calls to behave like the Electron preload's
// `ipcRenderer.invoke('layout-load'/'layout-save', …)`.
async function layoutGet(): Promise<LoadLayoutResult> {
  try {
    const r = await fetch('/api/layout', { credentials: 'same-origin' })
    if (!r.ok) return { text: null, version: null }
    const body = (await r.json()) as Partial<LoadLayoutResult>
    return { text: body.text ?? null, version: body.version ?? null }
  } catch {
    return { text: null, version: null }
  }
}

async function browserJson(path: string, init?: RequestInit): Promise<Record<string, unknown>> {
  try {
    const r = await fetch(path, { credentials: 'same-origin', ...init })
    const body = (await r.json().catch(() => null)) as Record<string, unknown> | null
    if (body && typeof body === 'object') return body
    return { ok: false, error: `HTTP ${r.status}` }
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e) }
  }
}

function browserApi(): BrowserApi {
  return {
    context: (value) => browserJson('/api/browser/context', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(value) }),
    command: (value, context) => browserJson('/api/browser/command', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ command: value, context: context ?? null }) }),
    recovery: (value) => browserJson('/api/browser/recovery', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(value) }),
    snapshot: () => browserJson('/api/browser/snapshot'),
    importWorkspace: (value) => browserJson('/api/browser/import', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(value) }),
    frame: async (id) => {
      try {
        const r = await fetch(`/api/browser/frame?id=${encodeURIComponent(id)}`, { credentials: 'same-origin' })
        if (!r.ok) {
          const body = (await r.json().catch(() => null)) as Record<string, unknown> | null
          return body ?? { ok: false, error: `HTTP ${r.status}` }
        }
        const blob = await r.blob()
        return {
          ok: true,
          result: {
            blob,
            screenshotId: r.headers.get('X-Amber-Screenshot-Id') ?? '',
            generation: Number(r.headers.get('X-Amber-Generation') ?? '0'),
            pageIncarnation: r.headers.get('X-Amber-Page-Incarnation') ?? '',
          },
        }
      } catch (e) {
        return { ok: false, error: e instanceof Error ? e.message : String(e) }
      }
    },
  }
}

function routerApi(): RouterApi {
  return {
    status: async () => {
      const r = await fetch('/api/router/status', { credentials: 'same-origin' })
      return r.text()
    },
    action: async (action) => {
      try {
        const r = await fetch('/api/router/action', {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ action }),
        })
        const body = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null
        if (r.ok && body?.ok) return { ok: true }
        return { ok: false, error: body?.error ?? `HTTP ${r.status}` }
      } catch (e) {
        return { ok: false, error: e instanceof Error ? e.message : String(e) }
      }
    },
    slots: async () => {
      try {
        const r = await fetch('/api/router/slots', { credentials: 'same-origin' })
        const body = (await r.json().catch(() => null)) as
          | { ok?: boolean; error?: string; slots?: Record<string, unknown>[] }
          | null
        const raw = Array.isArray(body?.slots) ? body.slots : []
        const slots: RouterSlot[] = raw.map(slotFromWire)
        if (!r.ok) return { ok: false, error: body?.error ?? `HTTP ${r.status}`, slots }
        return { ok: true, slots }
      } catch (e) {
        return { ok: false, error: e instanceof Error ? e.message : String(e), slots: [] }
      }
    },
    saveSlots: async (slots) => {
      try {
        const r = await fetch('/api/router/slots', {
          method: 'PUT',
          credentials: 'same-origin',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ slots }),
        })
        const body = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null
        if (r.ok) return { ok: true }
        return { ok: false, error: body?.error ?? `HTTP ${r.status}` }
      } catch (e) {
        return { ok: false, error: e instanceof Error ? e.message : String(e) }
      }
    },
    revealKey: async (name) => {
      if (!name) return ''
      try {
        const r = await fetch(`/api/router/key?name=${encodeURIComponent(name)}`, {
          credentials: 'same-origin',
        })
        if (!r.ok) return ''
        const body = (await r.json().catch(() => null)) as { api_key?: string } | null
        return typeof body?.api_key === 'string' ? body.api_key : ''
      } catch {
        return ''
      }
    },
    logTail: async () => {
      try {
        const r = await fetch('/api/router/log', { credentials: 'same-origin' })
        return r.ok ? r.text() : ''
      } catch {
        return ''
      }
    },
  }
}

async function layoutSave(text: string, version: LayoutVersion): Promise<SaveLayoutResult> {
  try {
    const r = await fetch('/api/layout', {
      method: 'POST',
      credentials: 'same-origin',
      body: JSON.stringify({ text, version }),
    })
    const body = (await r.json().catch(() => null)) as
      | { ok?: boolean; conflict?: boolean; text?: string | null; version?: LayoutVersion; error?: string }
      | null
    if (r.status === 200 && body?.ok) return { ok: true, version: body.version ?? null }
    if (r.status === 409 && body?.conflict) return { conflict: true, text: body.text ?? null, version: body.version ?? null }
    return { error: body?.error ?? `HTTP ${r.status}` }
  } catch (e) {
    return { error: e instanceof Error ? e.message : String(e) }
  }
}

/**
 * Small self-contained "copy pending" hint for the gesture-retry path.
 *
 * `navigator.clipboard.writeText` succeeds without a user gesture in Chrome,
 * but Safari/Firefox reject it (`NotAllowedError`) when not called from a
 * keydown/click. When that happens we queue the copy and finish it on the next
 * user gesture (see `createGestureClipboard`), so the user must know to tap
 * once — otherwise `/copy` looks like it silently did nothing. This renders a
 * transient toast in the corner (NOT React chrome: the web build shares the
 * Electron renderer, and this hint is purely web-side, so it stays in
 * `install.ts`, the single real-DOM glue file).
 */
function makeCopyHint(): { show: (text: string) => void; hide: () => void } {
  const el = document.createElement('div')
  el.setAttribute('role', 'status')
  el.setAttribute('aria-live', 'polite')
  Object.assign(el.style, {
    position: 'fixed', right: '14px', bottom: '14px',
    padding: '8px 14px', borderRadius: '8px', fontSize: '13px',
    background: 'rgba(20, 22, 30, 0.92)', color: '#e6e6e6',
    boxShadow: '0 4px 18px rgba(0,0,0,0.4)', zIndex: '9999',
    pointerEvents: 'none', display: 'none',
  })
  document.body.appendChild(el)
  let timer = 0
  const show = (text: string): void => {
    el.textContent = `Copy pending — press a key to finish${text ? ` (${text.length} chars)` : ''}`
    el.style.display = 'block'
    clearTimeout(timer)
    timer = window.setTimeout(hide, 6000)
  }
  const hide = (): void => {
    clearTimeout(timer)
    el.style.display = 'none'
  }
  return { show, hide }
}

/** Install `window.amber`. Must run with `home` already known — `main.tsx`
 * reads `homeDir` via a lazy `useState` initializer that runs exactly once,
 * so a placeholder patched in later would permanently stick every new pane's
 * default cwd at that placeholder. */
export function installAmber(home: string): void {
  // Safari/Firefox reject gesture-less clipboard writes. The gesture wrapper
  // queues a rejected OSC 52 copy and finishes it on the next keydown/click
  // (which runs inside transient activation), with a corner hint so the user
  // knows a tap is expected. Chrome writes immediately and never queues.
  const hint = makeCopyHint()
  const clipboard = createGestureClipboard(
    (text) => navigator.clipboard.writeText(text),
    () => navigator.clipboard.readText(),
    { onQueued: (text) => hint.show(text), onDone: () => hint.hide() },
  )
  const gestures = ['keydown', 'click', 'pointerdown']
  gestures.forEach((ev) => {
    window.addEventListener(ev, () => clipboard.gesture(), { capture: true, passive: true })
  })

  // Auth and host defaults have succeeded. Overlap the first layout read
  // with opening the control socket and downloading the renderer. Consume
  // it exactly once so later reads always get a current CAS version.
  let initialLayout: Promise<LoadLayoutResult> | undefined = layoutGet()
  const amber = createAmber({
    connectSocket,
    newChannel: () => {
      const ch = new MessageChannel()
      return { port1: ch.port1 as unknown as PortLike, port2: ch.port2 }
    },
    postPanePort: (session, port2, mode = 'terminal') => {
      window.postMessage({ amberPanePort: true, session, mode }, '*', [port2 as MessagePort])
    },
    clipboard: {
      writeText: (text) => clipboard.writeText(text),
      readText: () => clipboard.readText(),
    },
    pasteImage: async (session, file) => {
      const r = await fetch(`/api/clipboard-image?name=${encodeURIComponent(session)}`, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'content-type': file.type || 'application/octet-stream' },
        body: file,
      })
      const body = (await r.json().catch(() => null)) as { ok?: boolean; path?: string; error?: string } | null
      if (!r.ok || body?.ok !== true || typeof body.path !== 'string') {
        throw new Error(body?.error ?? `HTTP ${r.status}`)
      }
      return body.path
    },
    home,
    // The web renderer is already on the remote machine's HTTPS origin. Keep
    // only the first DNS label so command-center identity stays compact.
    machineName: webMachineName(location.hostname),
    softwareGl: probeSoftwareGl(),
    layoutGet: () => {
      const result = initialLayout ?? layoutGet()
      initialLayout = undefined
      return result
    },
    layoutSave,
    routerApi: routerApi(),
    browserApi: browserApi(),
    usageApi: async (refresh = false) => {
      const r = await fetch('/api/usage', { method: refresh ? 'POST' : 'GET', credentials: 'same-origin' })
      if (!r.ok) throw new Error(`HTTP ${r.status}`)
      return r.json()
    },
  })
  window.amber = amber

  // Hand borrowed pty grids back when the page stops being looked at (spec
  // §2.3). The server releases on socket death too, but that waits out a TCP
  // timeout — during which the desktop stays squeezed to phone width.
  //
  // `pagehide` rather than `unload`: iOS Safari does not reliably fire
  // `unload`, and `pagehide` also covers the back/forward cache.
  const release = (): void => amber.releaseGrids()
  window.addEventListener('pagehide', release)
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'hidden') release()
  })
}
