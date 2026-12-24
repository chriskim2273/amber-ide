import { act, createElement, type ReactElement } from 'react'
import { describe, expect, it, vi } from 'vitest'

const pane = vi.hoisted(() => ({ paused: null as boolean | null }))

vi.mock('react', async (importOriginal) => {
  const React = await importOriginal<typeof import('react')>()
  return {
    ...React,
    // The fake DOM has no layout, so give the stage its size here.
    useState: (initial: unknown) => {
      const rect = initial as { x?: unknown; y?: unknown; w?: unknown; h?: unknown } | null
      const empty = rect && typeof rect === 'object' && rect.x === 0 && rect.y === 0 && rect.w === 0 && rect.h === 0
      return React.useState(empty ? { x: 0, y: 0, w: 900, h: 600 } : initial)
    },
  }
})
vi.mock('./Pane', () => ({
  Pane: (props: { paused: boolean }): JSX.Element => {
    pane.paused = props.paused
    return createElement('div', { className: 'xterm' })
  },
}))
vi.mock('./KeyBar', () => ({ KeyBar: (): JSX.Element => createElement('div') }))

import type { MemoryGuardEvent, PauseInfo } from '../shared/proto'
import { GuardNotice, PausedOverlay } from './MemoryGuardNotices'
import { MemoryLimitDialog } from './MemoryLimitDialog'
import { FakeEvent, withFakeDom, type FakeElement } from './mountedTestDom'
import { SplitView, type PaneMeta } from './SplitView'

const GB = 1024 * 1024
const PANE = 'amber-1-1-0-a'
const info: PauseInfo = {
  since: 1, grew_kb: GB, over_ms: 2_000, current_kb: 2 * GB,
  biggest: { label: 'vitest', rss_kb: GB, certain: true }, can_freeze: true, auto_resume: true,
}
const killed: MemoryGuardEvent = {
  kind: 'job-killed', name: PANE, job: { label: 'vitest', rss_kb: GB, certain: true },
  limit_kb: 8 * GB, suggested_limit_kb: 16 * GB, at: 1,
}

type Render = (element: ReactElement) => Promise<void>

async function mounted(body: (container: FakeElement, render: Render) => Promise<void>): Promise<void> {
  await withFakeDom(async (dom) => {
    const { createRoot } = await import('react-dom/client')
    const root = createRoot(dom.container as unknown as Element)
    try {
      await body(dom.container, async (element) => { await act(async () => { root.render(element) }) })
    } finally {
      await act(async () => { root.unmount() })
    }
  })
}

const buttons = (container: FakeElement): string[] =>
  container.querySelectorAll('button').map((button) => button.textContent)
const button = (container: FakeElement, label: string): FakeElement => {
  const found = container.querySelectorAll('button').find((candidate) => candidate.textContent === label)
  if (!found) throw new Error(`no button "${label}" among ${buttons(container).join(', ')}`)
  return found
}

function splitView(meta: Partial<PaneMeta>, extra: Partial<Parameters<typeof SplitView>[0]> = {}): ReactElement {
  return createElement(SplitView, {
    tree: { kind: 'leaf', paneId: PANE }, deadCodes: {}, active: true,
    meta: { [PANE]: { kind: 'claude', title: 'agent', cwd: '/tmp', ...meta } },
    epoch: 0, portEpoch: 0, fontSize: 13, mobile: false, onPaneTitle: () => {}, onSetTitle: () => {},
    onPaneFocus: () => {}, onSetRatio: () => {}, onSplit: () => {}, onMove: () => {}, onMoveTo: () => {},
    onClose: () => {}, editors: {}, onEditorPath: () => {}, onEditorViewState: () => {},
    onEditorDirty: () => {}, onEditorReady: () => {}, piViews: {}, onPiView: () => {},
    zoomedPane: null, onToggleZoom: () => {}, frozen: {}, onFreeze: () => {}, onUnfreeze: () => {},
    ...extra,
  })
}

describe('a paused pane', () => {
  it('offers only what can be done', async () => {
    await mounted(async (container, render) => {
      await render(createElement(PausedOverlay, { info, onResolve: () => {} }))
      expect(buttons(container)).toEqual(['Continue', 'Stop biggest job', 'Freeze'])
      expect(container.textContent).toContain('It resumes by itself when memory recovers.')
      await render(createElement(PausedOverlay, {
        info: { ...info, biggest: null, can_freeze: false, auto_resume: false }, onResolve: () => {},
      }))
      expect(buttons(container)).toEqual(['Continue'])
      expect(container.textContent).not.toContain('It resumes by itself')
    })
  })

  it('takes one click, and more only when nothing came of it', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    try {
      await mounted(async (container, render) => {
        const onResolve = vi.fn()
        await render(createElement(PausedOverlay, { info, onResolve }))
        await act(async () => { button(container, 'Stop biggest job').click() })
        expect(onResolve.mock.calls).toEqual([['stop-biggest-job', info.since]])
        expect(container.querySelectorAll('button').every((candidate) => candidate.disabled)).toBe(true)
        await act(async () => { vi.advanceTimersByTime(6_000) })
        expect(container.querySelectorAll('button').some((candidate) => candidate.disabled)).toBe(false)
      })
    } finally {
      vi.useRealTimers()
    }
  })

  it('takes no typing, and Escape does nothing', async () => {
    await mounted(async (container, render) => {
      const onResolve = vi.fn()
      await render(splitView({}, { onResolvePause: onResolve }))
      expect(pane.paused).toBe(false)
      expect(container.querySelector('.paused-overlay')).toBeNull()

      await render(splitView({ paused: info }, { onResolvePause: onResolve }))
      expect(pane.paused).toBe(true)
      const overlay = container.querySelector('.paused-overlay')!
      await act(async () => {
        const event = new FakeEvent('keydown', { target: overlay })
        Object.assign(event, { key: 'Escape' })
        overlay.dispatchEvent(event)
      })
      expect(onResolve).not.toHaveBeenCalled()
      expect(container.querySelector('.paused-overlay')).not.toBeNull()
      expect(container.textContent).toContain('Paused')
      await act(async () => { button(container, 'Continue').click() })
      expect(onResolve).toHaveBeenCalledWith(PANE, 'continue', info.since)
    })
  })

  it('shows the pause rather than the freeze, and the exit rather than the pause', async () => {
    await mounted(async (container, render) => {
      const meta = { paused: info, runState: 'resource-suspended' }
      await render(splitView(meta, { frozen: { [PANE]: {} } }))
      expect(container.querySelector('.paused-overlay')).not.toBeNull()
      expect(container.querySelector('.frozen-overlay')).toBeNull()
      expect(container.querySelector('.memory-parked-overlay')).toBeNull()
      await render(splitView(meta, { deadCodes: { [PANE]: 1 } }))
      expect(container.querySelector('.paused-overlay')).toBeNull()
      expect(container.querySelector('.dead-overlay')).not.toBeNull()
    })
  })
})

describe('the notice about a stopped job', () => {
  it('offers a higher limit only when there is one', async () => {
    await mounted(async (container, render) => {
      const onRaise = vi.fn()
      const onDismiss = vi.fn()
      await render(createElement(GuardNotice, { event: killed, kind: 'claude', onRaise, onDismiss }))
      expect(buttons(container)).toEqual(['Raise limit to 16 GB', 'Dismiss'])
      await act(async () => { button(container, 'Raise limit to 16 GB').click() })
      expect(onRaise).toHaveBeenCalledWith(16 * 1024)
      await act(async () => { button(container, 'Dismiss').click() })
      expect(onDismiss).toHaveBeenCalledTimes(1)
      const last = { ...killed, suggested_limit_kb: 0 }
      await render(createElement(GuardNotice, { event: last, kind: 'claude', onRaise, onDismiss }))
      expect(buttons(container)).toEqual(['Dismiss'])
    })
  })

  it('lies over its pane', async () => {
    await mounted(async (container, render) => {
      const onSetMemoryLimit = vi.fn()
      const onDismissNotice = vi.fn()
      await render(splitView({}, { guardNotices: { [PANE]: killed }, onSetMemoryLimit, onDismissNotice }))
      expect(container.querySelector('.pane-body')!.querySelector('.guard-notice')).not.toBeNull()
      await act(async () => { button(container, 'Raise limit to 16 GB').click() })
      expect(onSetMemoryLimit).toHaveBeenCalledWith(PANE, 16 * 1024)
      await act(async () => { button(container, 'Dismiss').click() })
      expect(onDismissNotice).toHaveBeenCalledWith(PANE)
    })
  })
})

describe('the memory limit dialog', () => {
  const props = {
    title: '#3 api', usedKb: 2 * GB, limitKb: 8 * GB, custom: false, saving: false, error: null,
    readOnly: false, onSubmit: () => {}, onClose: () => {},
  }
  const type = async (container: FakeElement, text: string): Promise<void> => {
    const input = container.querySelector('input')!
    // Past React's own setter, or it takes the text for its own.
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), 'value')!.set!.call(input, text)
    await act(async () => { input.dispatchEvent(new FakeEvent('input', { target: input })) })
  }

  it('shows use and limit, and sends a size it can read', async () => {
    await mounted(async (container, render) => {
      const onSubmit = vi.fn()
      await render(createElement(MemoryLimitDialog, { ...props, onSubmit }))
      expect(container.textContent).toContain('Uses 2 GB now')
      expect(container.textContent).toContain('Limit: 8 GB (default)')
      expect(button(container, 'Use default').disabled).toBe(true)
      await type(container, 'lots')
      await act(async () => { button(container, 'Set limit').click() })
      expect(onSubmit).not.toHaveBeenCalled()
      expect(container.querySelector('[role="alert"]')!.textContent).toContain('6G')
      await type(container, '6G')
      await act(async () => { button(container, 'Set limit').click() })
      expect(onSubmit).toHaveBeenLastCalledWith(6144)

      await render(createElement(MemoryLimitDialog, { ...props, custom: true, onSubmit }))
      expect(container.textContent).toContain('Limit: 8 GB (set by you)')
      await act(async () => { button(container, 'Use default').click() })
      expect(onSubmit).toHaveBeenLastCalledWith(null)
    })
  })

  it('keeps a refusal in the dialog', async () => {
    await mounted(async (container, render) => {
      const error = 'this pane is using 9 GB now, so a lower limit would kill something'
      await render(createElement(MemoryLimitDialog, { ...props, error }))
      expect(container.querySelector('[role="alert"]')!.textContent).toBe(error)
      expect(button(container, 'Set limit').disabled).toBe(false)
      await render(createElement(MemoryLimitDialog, { ...props, saving: true }))
      expect(button(container, 'Set limit').disabled).toBe(true)
    })
  })
})

describe('the pane menu', () => {
  const open = async (container: FakeElement): Promise<void> => {
    await act(async () => { container.querySelector('.pane-more')!.click() })
  }

  it('has "Memory limit…" only when the daemon knows limits', async () => {
    await mounted(async (container, render) => {
      const onMemoryLimit = vi.fn()
      await render(splitView({}))
      await open(container)
      expect(buttons(container)).not.toContain('Memory limit…')
      await render(splitView({}, { onMemoryLimit }))
      await act(async () => { button(container, 'Memory limit…').click() })
      expect(onMemoryLimit).toHaveBeenCalledWith(PANE)
    })
  })
})
