import { useEffect, useRef, type ReactNode } from 'react'
import { SheetFrame } from './PocketSheets'

export interface MenuPlace {
  right: number
  top?: number
  bottom?: number
}

/** Below the button, or above it in the lower part of the window. */
export function menuPlace(button: { getBoundingClientRect: () => { right: number; top: number; bottom: number } }): MenuPlace {
  const { right, top, bottom } = button.getBoundingClientRect()
  const { innerWidth, innerHeight } = window
  const place = { right: Math.max(8, innerWidth - right) }
  return bottom > innerHeight * 0.6 ? { ...place, bottom: innerHeight - top } : { ...place, top: bottom }
}

/** Stays inside its dialog, which would otherwise make it inert. */
export function TaskMenu({ label, place, onClose, children }: {
  label: string
  place: MenuPlace
  onClose: () => void
  children: ReactNode
}): JSX.Element {
  const menu = useRef<HTMLDivElement>(null)
  const items = (): HTMLButtonElement[] => [...(menu.current?.querySelectorAll('button') ?? [])].filter((button) => !button.disabled)
  useEffect(() => { items()[0]?.focus() }, [])
  return (
    <>
      <div className="task-menu-away" onClick={onClose} onWheel={onClose} />
      <div ref={menu} className="ctx-menu task-menu" role="menu" aria-label={label} style={{ ...place }}
        onKeyDown={(event) => {
          const step = event.key === 'ArrowDown' ? 1 : event.key === 'ArrowUp' ? -1 : 0
          if (step === 0) return
          event.preventDefault()
          const all = items()
          const at = all.indexOf(document.activeElement as HTMLButtonElement)
          all[(at + step + all.length) % all.length]?.focus()
        }}>
        {children}
      </div>
    </>
  )
}

/** The same items on a phone, from the bottom edge. */
export function TaskSheet({ label, title, detail, onClose, children }: {
  label: string
  title: string
  detail: string
  onClose: () => void
  children: ReactNode
}): JSX.Element {
  return (
    <SheetFrame label={label} onDismiss={onClose}>
      <header className="pocket-sheet-head">
        <span><strong>{title}</strong><small>{detail}</small></span>
        <button type="button" data-dismiss data-initial-focus onClick={onClose}>Back</button>
      </header>
      <div className="pocket-sheet-actions task-sheet" role="menu" aria-label={label}>{children}</div>
    </SheetFrame>
  )
}
