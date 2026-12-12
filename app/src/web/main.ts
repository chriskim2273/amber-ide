import './desktop-only.css'
import { installAmber } from './install'

// Safari exposes pinch through gesture events. Other desktop browsers expose
// trackpad pinch as a Ctrl+wheel, which must also stay out of the terminal.
const inTerminal = (event: Event): boolean =>
  event.target instanceof Element && !!event.target.closest('.terminal-host')
const preventPinch = (event: Event): void => {
  if (inTerminal(event)) event.preventDefault()
}
document.addEventListener('gesturestart', preventPinch, { passive: false })
document.addEventListener('gesturechange', preventPinch, { passive: false })
document.addEventListener('wheel', (event) => {
  if (!event.ctrlKey || !inTerminal(event)) return
  event.preventDefault()
  event.stopPropagation()
}, { capture: true, passive: false })

// Auth and host defaults must both succeed before a renderer may create panes.
async function start(): Promise<void> {
  const root = document.getElementById('root')!
  const status = document.createElement('p')
  status.role = 'status'
  status.textContent = 'Connecting to Amber…'
  const panel = document.createElement('main')
  panel.className = 'bootstrap'
  panel.append(status)
  root.replaceChildren(panel)
  const fail = (code: number): void => {
    status.textContent = code === 401 || code === 403
      ? 'Access required. Open a fresh link from Remote access in the Amber desktop app.'
      : code === 429 ? 'Too many attempts. Wait a minute before trying again.'
        : 'Cannot reach Amber. Check the host and your connection, then try again.'
    const retry = document.createElement('button')
    retry.textContent = 'Retry'
    retry.onclick = () => { void start() }
    panel.append(retry)
  }
  const token = /[#&]t=([^&]+)/.exec(location.hash)?.[1]
  if (token) history.replaceState(null, '', location.pathname + location.search)
  try {
    if (token) {
      const auth = await fetch('/api/auth', { method: 'POST', body: decodeURIComponent(token),
        credentials: 'same-origin', signal: AbortSignal.timeout(10000) })
      if (!auth.ok) return fail(auth.status)
    }
    for (let attempt = 0; ; attempt++) {
      try {
        const response = await fetch('/api/bootstrap', { credentials: 'same-origin',
          cache: 'no-store', signal: AbortSignal.timeout(8000) })
        if (response.status >= 500) throw new Error()
        if (!response.ok) return fail(response.status)
        const { home } = await response.json() as { home?: unknown }
        if (typeof home !== 'string' || !home.startsWith('/')) return fail(0)
        installAmber(home)
        break
      } catch {
        if (attempt > 0) return fail(0)
        status.textContent = 'Still connecting. Check that Amber is running on your computer.'
        await new Promise((resolve) => setTimeout(resolve, 1200))
      }
    }
  } catch { return fail(0) }
  await import('../renderer/main')
}

void start()
