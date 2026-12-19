// On-screen key bar (spec 2026-08-22 §5).
//
// A phone soft keyboard has no Esc, no Tab, no Ctrl and no arrows — every key a
// TUI session is driven by. Without this bar an agent pane is readable and
// nothing else.
//
// Mobile-only by mount: `SplitView` renders it when `useMobile()` is true, so
// nothing here branches on the host.

import { useEffect, useRef, useState } from 'react'
import { keyboardInset } from './keyboardViewport'
import { KEY_BAR, keyBytes } from './touchInput'

export interface KeyBarTarget {
  /** Send raw bytes to the focused pane's pty. */
  send: (data: string) => void
  /** Whether the terminal is in application cursor-key mode (arrows differ). */
  appMode: () => boolean
  /** Return focus to the terminal so the soft keyboard stays up. */
  focus: () => void
  ownsInput?: (element: EventTarget | null) => boolean
  /** Paste the (remote) clipboard into this pane. Invoked synchronously from
   * the tap so the clipboard read stays inside the user gesture. */
  paste?: () => void
  /** Bytes for Shift+Enter in this pane's negotiated keyboard encoding. */
  shiftEnter?: () => string
}

/**
 * Pins the key bar to the visual viewport rather than the layout viewport.
 * Mobile browsers commonly leave the layout viewport full-height and overlay
 * the software keyboard; `bottom: 0` alone therefore puts the bar underneath
 * it. This moves pixels only, never layout, so it cannot trigger a PTY resize.
 */
export function KeyboardDock({ target }: { target: KeyBarTarget | null }): JSX.Element {
  const ref = useRef<HTMLDivElement>(null)

  useEffect(() => {
    const viewport = window.visualViewport
    const update = (): void => {
      const el = ref.current
      if (!el) return
      const inset = keyboardInset(
        window.innerHeight,
        viewport?.height ?? null,
        viewport?.offsetTop ?? 0,
        viewport?.scale ?? 1,
      )
      el.style.transform = inset > 0 ? `translate3d(0, -${inset}px, 0)` : ''
      el.classList.toggle('keyboard-open', inset > 0)
      el.dataset['keyboardInset'] = String(inset)
    }
    update()
    viewport?.addEventListener('resize', update)
    viewport?.addEventListener('scroll', update)
    return () => {
      viewport?.removeEventListener('resize', update)
      viewport?.removeEventListener('scroll', update)
    }
  }, [])

  return (
    <div ref={ref} className="key-bar-dock">
      <KeyBar target={target} />
    </div>
  )
}

export function KeyBar({ target }: { target: KeyBarTarget | null }): JSX.Element {
  // Sticky Ctrl/Shift: a phone cannot hold a modifier, so each latches for one key.
  const [ctrl, setCtrl] = useState(false)
  const [shift, setShift] = useState(false)

  const row = useRef<HTMLDivElement>(null)
  const [atEnd, setAtEnd] = useState(false)
  const [overflow, setOverflow] = useState(false)
  useEffect(() => {
    const el = row.current
    if (!el) return
    const update = (): void => {
      setAtEnd(el.scrollLeft + el.clientWidth >= el.scrollWidth - 2)
      setOverflow(el.scrollWidth > el.clientWidth + 2)
    }
    update()
    el.addEventListener('scroll', update)
    window.addEventListener('resize', update)
    return () => {
      el.removeEventListener('scroll', update)
      window.removeEventListener('resize', update)
    }
  }, [])
  useEffect(() => { setCtrl(false); setShift(false) }, [target])
  useEffect(() => {
    if ((!ctrl && !shift) || !target) return
    const clear = (): void => { setCtrl(false); setShift(false) }
    const consume = (event: KeyboardEvent | InputEvent, text: string): void => {
      if (!target.ownsInput?.(event.target)) return
      // Shift alone needs no transform: the keyboard already delivers the
      // shifted character. Just drop the latch and leave the key with xterm.
      if (!ctrl) { clear(); return }
      clear()
      if (event.isComposing || !event.cancelable) return
      // Leave non-control keys with xterm, including Enter and Escape.
      // Physical arrows and paging match the on-screen button sequences.
      const navigation: Record<string, string> = {
        ArrowUp: 'up', ArrowDown: 'down', ArrowLeft: 'left', ArrowRight: 'right',
        PageUp: 'page-up', PageDown: 'page-down',
      }
      const key = /^[A-Za-z? @-\x5f]$/.test(text) ? text : navigation[text]
      if (!key) return
      event.preventDefault()
      event.stopImmediatePropagation()
      target.send(keyBytes(key, target.appMode(), true, shift))
    }
    const typed = (event: KeyboardEvent): void => {
      if (event.metaKey || event.altKey || event.ctrlKey) { clear(); return }
      // A soft keyboard can issue an unidentified keydown before beforeinput.
      if (['Shift', 'Unidentified', 'Process', 'Dead'].includes(event.key)) return
      consume(event, event.key)
    }
    const inserted = (event: InputEvent): void => {
      if (event.inputType === 'insertText' && event.data?.length === 1) consume(event, event.data)
      else clear()
    }
    window.addEventListener('keydown', typed, true)
    window.addEventListener('beforeinput', inserted, true)
    window.addEventListener('blur', clear, true)
    window.addEventListener('compositionstart', clear, true)
    window.addEventListener('paste', clear, true)
    return () => {
      window.removeEventListener('keydown', typed, true)
      window.removeEventListener('beforeinput', inserted, true)
      window.removeEventListener('blur', clear, true)
      window.removeEventListener('compositionstart', clear, true)
      window.removeEventListener('paste', clear, true)
    }
  }, [ctrl, shift, target])

  const press = (key: string): void => {
    if (!target) return
    if (key === 'ctrl') {
      target.focus()
      setCtrl((c) => !c)
      return
    }
    if (key === 'shift') {
      target.focus()
      setShift((s) => !s)
      return
    }
    if (key === 'paste') {
      setCtrl(false); setShift(false)
      // No focus() first: the clipboard read must start in this tap's gesture.
      target.paste?.()
      target.focus()
      return
    }
    if (key === 'enter' && shift && !ctrl) {
      target.send(target.shiftEnter?.() ?? '\x1b\r')
      setShift(false)
      target.focus()
      return
    }
    const bytes = keyBytes(key, target.appMode(), ctrl, shift)
    if (bytes) target.send(bytes)
    setCtrl(false); setShift(false)
    // Paging should preserve focus without bringing up a closed keyboard.
    if (key !== 'page-up' && key !== 'page-down') target.focus()
  }

  return (
    <div className="key-bank">
      <div ref={row}
        className="key-bar"
        role="toolbar"
        aria-label="Terminal keys"
        // A tap must never blur xterm's hidden textarea: that closes the phone
        // keyboard between every keypress. Same guard the hand-written phone UI
        // uses (assets/app.js:626).
        onPointerDown={(e) => e.preventDefault()}
      >
        {KEY_BAR.map((k) => (
          <button
            key={k.key}
            disabled={!target}
            className={`key${k.wide === true ? ' wide' : ''}${(k.key === 'ctrl' && ctrl) || (k.key === 'shift' && shift) ? ' armed' : ''}`}
            data-key={k.key}
            aria-label={k.key === 'page-up' ? 'Page Up' : k.key === 'page-down' ? 'Page Down' : k.key}
            aria-pressed={k.key === 'ctrl' ? ctrl : k.key === 'shift' ? shift : undefined}
            onClick={() => press(k.key)}
          >
            {k.label}
          </button>
        ))}
      </div>
      {overflow && <button type="button" className="key-bank-switch"
        aria-label={atEnd ? 'Show primary keys' : 'Show arrows and paging'}
        onPointerDown={e => e.preventDefault()}
        onClick={() => {
          const el = row.current
          if (el) el.scrollLeft = atEnd ? 0 : el.scrollWidth
        }}>{atEnd ? '‹' : '›'}</button>}
    </div>
  )
}
