import { useLayoutEffect } from 'react'

const modalSelector = '[aria-modal="true"][role="dialog"], [aria-modal="true"][role="alertdialog"]'
const actionable = 'button:enabled,input:enabled,textarea:enabled,select:enabled,a[href],summary,[tabindex="0"]'

export function modalActive(): boolean {
  return typeof document !== 'undefined' && !!document.querySelector?.(modalSelector)
}

/** Dialogs are siblings of the long-lived pane stage. Never detach a terminal
 * for focus management. Only the uppermost overlay receives keyboard events. */
export function useModalScope(): void {
  useLayoutEffect(() => {
    let current: HTMLElement | null = null
    let launcher: HTMLElement | null = null
    const restore = new WeakMap<HTMLElement, HTMLElement | null>()
    const inert = new Set<HTMLElement>()
    const release = (): void => { for (const n of inert) n.inert = false; inert.clear() }
    const remember = (event: Event): void => {
      if (!(event.target instanceof Element)) return
      const target = event.target.closest<HTMLElement>(actionable)
      if (target && (!target.closest(modalSelector) || current?.contains(target))) launcher = target
    }
    const controls = (node: HTMLElement): HTMLElement[] =>
      [...node.querySelectorAll<HTMLElement>(actionable)].filter((e) =>
        e.tabIndex >= 0 && !e.closest('[inert]') && e.getClientRects().length > 0 && getComputedStyle(e).visibility !== 'hidden')
    const update = (): void => {
      const next = [...document.querySelectorAll<HTMLElement>(modalSelector)].filter((n) => n.getClientRects().length > 0).at(-1) ?? null
      if (next === current) return
      const previous = current
      const previousTrigger = previous && restore.get(previous)
      release()
      current = next
      if (next) {
        if (!restore.has(next)) restore.set(next, launcher?.isConnected ? launcher : previousTrigger ?? null)
        for (let child = next; child.parentElement && child.parentElement !== document.body; child = child.parentElement) {
          for (const sibling of child.parentElement.children) {
            if (sibling instanceof HTMLElement && sibling !== child && !sibling.inert) {
              sibling.inert = true
              inert.add(sibling)
            }
          }
        }
        if (next.contains(document.activeElement)) return
        next.tabIndex = -1
        const target = previousTrigger && next.contains(previousTrigger) ? previousTrigger
          : next.querySelector<HTMLElement>('[data-initial-focus]') ?? controls(next)[0] ?? next
        target.focus({ preventScroll: true })
      } else if (previous && (!document.activeElement || document.activeElement === document.body)) {
        const target = previousTrigger?.isConnected ? previousTrigger
          : document.querySelector<HTMLElement>('.pocket-focus-actions, .pocket-command input, [aria-label="workspace tools"]')
        if (target && !target.closest('.xterm')) target.focus({ preventScroll: true })
      }
    }
    const keydown = (event: KeyboardEvent): void => {
      if (!current || !current.isConnected) return
      if (event.key === 'Escape' && !event.isComposing) {
        const cancel = current.querySelector<HTMLElement>('[data-dismiss], button[aria-label^="close" i]')
        if (cancel) {
          event.preventDefault()
          event.stopImmediatePropagation()
          cancel.click()
        }
        return
      }
      if (event.key === 'Tab') {
        const items = controls(current)
        const index = items.indexOf(document.activeElement as HTMLElement)
        if (index < 0 || (event.shiftKey ? index === 0 : index === items.length - 1)) {
          event.preventDefault()
          event.stopImmediatePropagation()
          ;((event.shiftKey ? items.at(-1) : items[0]) ?? current).focus()
        }
      } else if (!current.contains(event.target as Node)) {
        event.preventDefault()
        event.stopImmediatePropagation()
      }
    }
    const observer = new MutationObserver((changes) => {
      if (changes.some((c) => !((c.target as Element).closest?.('.xterm')))) update()
    })
    observer.observe(document.body, { childList: true, subtree: true })
    document.addEventListener('pointerdown', remember, true)
    document.addEventListener('focusin', remember, true)
    window.addEventListener('keydown', keydown, true)
    update()
    return () => {
      observer.disconnect()
      release()
      document.removeEventListener('pointerdown', remember, true)
      document.removeEventListener('focusin', remember, true)
      window.removeEventListener('keydown', keydown, true)
    }
  }, [])
}
