import { act, createElement, type ReactElement } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { ControlMsg } from '../shared/proto'
import type { PaneTasks, TaskProcess, TaskRequest, TasksReport } from '../shared/tasks'
import { readFileSync } from 'node:fs'
import { FakeEvent, FakeHistory, withFakeDom, type FakeElement } from './mountedTestDom'
import { resourceRows, type ResourceSession } from './resourceManager'
import { TaskManager, type TaskManagerProps } from './TaskManager'
import { useTasks } from './useTasks'

const GB = 1024 * 1024
const PANE = 'amber-1-1-0-a'
const OTHER = 'amber-1-2-0-b'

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

function process(pid: number, parent: number, name: string, more: Partial<TaskProcess> = {}): TaskProcess {
  return { pid, parent, start_time: pid * 10, name, ports: [], memory_kb: 1024, paused: false, left_behind: false, ...more }
}

function load(name: string, more: Partial<PaneTasks> = {}): PaneTasks {
  return { name, slot: 1, process_count: 1, paused_count: 0, left_behind_count: 0, not_listed: 0, ...more }
}

function report(...panes: PaneTasks[]): TasksReport {
  return { sampled_at_ms: 1, source: 'cgroup2', machine: { cores: 8 }, panes, outside: [] }
}

const wait = async (ms: number): Promise<void> => { await act(async () => { await vi.advanceTimersByTimeAsync(ms) }) }

describe('useTasks', () => {
  beforeEach(() => { vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] }) })
  afterEach(() => { vi.useRealTimers() })

  type Options = Parameters<typeof useTasks>[0]
  type Tasks = ReturnType<typeof useTasks>
  interface Lab {
    tasks: () => Tasks
    set: (more: Partial<Options>) => Promise<void>
    answer: (report: TasksReport | null, id?: number) => Promise<void>
    getTasks: ReturnType<typeof vi.fn>
    taskAction: ReturnType<typeof vi.fn>
  }

  async function lab(body: (lab: Lab) => Promise<void>, first: Partial<Options> = {}): Promise<void> {
    await mounted(async (_container, render) => {
      const getTasks = vi.fn()
      const taskAction = vi.fn()
      Object.assign(window, { amber: { getTasks, taskAction } })
      let options: Options = { wanted: true, connected: true, supported: true, open: [], ...first }
      let latest: Tasks | null = null
      const Probe = (props: Options): null => { latest = useTasks(props); return null }
      const set = async (more: Partial<Options>): Promise<void> => {
        options = { ...options, ...more }
        await render(createElement(Probe, options))
      }
      await set({})
      await body({
        tasks: () => latest!, set, getTasks, taskAction,
        answer: async (value, id = getTasks.mock.calls.at(-1)![0] as number) => {
          await act(async () => { latest!.onEvent({ kind: 'Tasks', request_id: id, report: value }) })
        },
      })
    })
  }

  const request: TaskRequest = { pane: PANE, pid: 5, start_time: 50, whole_tree: false, action: 'end' }

  it('asks at once, then two seconds after each answer', async () => {
    await lab(async ({ getTasks, answer, tasks }) => {
      expect(getTasks).toHaveBeenCalledTimes(1)
      await wait(1_000)
      await answer(report(load(PANE, { cpu: 7 })))
      expect(tasks().report?.panes[0]?.cpu).toBe(7)
      await wait(1_999)
      expect(getTasks).toHaveBeenCalledTimes(1)
      await wait(1)
      expect(getTasks).toHaveBeenCalledTimes(2)
    })
  })

  it('takes the history with every third list, and as soon as a pane is new', async () => {
    await lab(async ({ getTasks, answer }) => {
      const history = (): unknown[] => getTasks.mock.calls.map((call) => call[2])
      for (let n = 0; n < 4; n += 1) { await answer(report(load(PANE))); await wait(2_000) }
      expect(history()).toEqual([true, false, false, true, false])
      await answer(report(load(PANE), load(OTHER)))
      await wait(2_000)
      expect(history().at(-1)).toBe(true)
      await answer(report(load(PANE), load(OTHER)))
      await wait(2_000)
      expect(history().at(-1)).toBe(true)
      await answer(report(load(PANE), load(OTHER)))
      await wait(2_000)
      expect(history().at(-1)).toBe(false)
    })
  })

  it('keeps the lines while a list comes without them', async () => {
    await lab(async ({ answer, tasks }) => {
      await answer(report(load(PANE, { history: { cpu: [1, 2], memory_mb: [3, 4] } })))
      await wait(2_000)
      await answer(report(load(PANE, { cpu: 9 })))
      expect(tasks().report?.panes[0]).toMatchObject({ cpu: 9, history: { cpu: [1, 2] } })
    })
  })

  it('asks again after six seconds without an answer, and drops the late one', async () => {
    await lab(async ({ getTasks, answer, tasks }) => {
      const late = getTasks.mock.calls[0]![0] as number
      await wait(5_999)
      expect(getTasks).toHaveBeenCalledTimes(1)
      await wait(1)
      expect(getTasks).toHaveBeenCalledTimes(2)
      await answer(report(load(PANE)), late)
      expect(tasks().report).toBeNull()
      await answer(report(load(PANE)))
      expect(tasks().report).not.toBeNull()
    })
  })

  it('asks nothing while the window is hidden, and at once when it is back', async () => {
    await lab(async ({ getTasks, answer }) => {
      const change = async (hidden: boolean): Promise<void> => {
        Object.assign(document, { hidden })
        await act(async () => { document.dispatchEvent(new FakeEvent('visibilitychange', { target: document as never }) as never) })
      }
      await change(true)
      await answer(report(load(PANE)))
      await wait(60_000)
      expect(getTasks).toHaveBeenCalledTimes(1)
      await change(false)
      expect(getTasks).toHaveBeenCalledTimes(2)
    })
  })

  it('asks at once for a pane that was just opened, not for one that was closed', async () => {
    await lab(async ({ getTasks, set, answer }) => {
      await answer(report(load(PANE)))
      await set({ open: [PANE] })
      expect(getTasks.mock.calls.map((call) => call[1])).toEqual([[], [PANE]])
      await answer(report(load(PANE)))
      await set({ open: [] })
      expect(getTasks).toHaveBeenCalledTimes(2)
      await wait(2_000)
      expect(getTasks.mock.calls.at(-1)![1]).toEqual([])
    })
  })

  it('stops and forgets the list when nobody looks or the connection is gone', async () => {
    await lab(async ({ getTasks, set, answer, tasks }) => {
      for (const off of [{ wanted: false }, { connected: false }]) {
        await answer(report(load(PANE)))
        expect(tasks().report).not.toBeNull()
        await set(off)
        expect(tasks().report).toBeNull()
        const asked = getTasks.mock.calls.length
        await wait(60_000)
        expect(getTasks).toHaveBeenCalledTimes(asked)
        await set({ wanted: true, connected: true })
        expect(getTasks).toHaveBeenCalledTimes(asked + 1)
      }
    })
  })

  it('knows a daemon without a task manager, from its features or its answer', async () => {
    await lab(async ({ getTasks, set, answer, tasks }) => {
      expect(tasks().missing).toBe(true)
      expect(getTasks).not.toHaveBeenCalled()
      await set({ supported: true })
      expect(tasks().missing).toBe(false)
      await answer(null)
      expect(tasks().missing).toBe(true)
      await wait(2_000)
      await answer(report())
      expect(tasks().missing).toBe(false)
      await set({ connected: false, supported: false })
      expect(tasks().missing).toBe(false)
    }, { supported: false })
  })

  it('answers each action with its own result, and then asks for a new list', async () => {
    await lab(async ({ getTasks, taskAction, tasks }) => {
      const first = tasks().act(request)
      const second = tasks().act({ ...request, pid: 6 })
      const [one, two] = taskAction.mock.calls.map((call) => call[0] as number)
      expect(taskAction.mock.calls.map((call) => call[1])).toEqual([request, { ...request, pid: 6 }])
      const done = (id: number, error: string | null): ControlMsg => ({ kind: 'TaskActionDone', request_id: id, reached: error ? 0 : 1, error })
      await act(async () => {
        expect(tasks().onEvent(done(two!, 'That process has already ended'))).toBe(true)
        tasks().onEvent(done(one!, null))
      })
      expect(await first).toEqual({ reached: 1, error: null })
      expect(await second).toEqual({ reached: 0, error: 'That process has already ended' })
      expect(getTasks.mock.calls.length).toBeGreaterThan(1)
      expect(tasks().onEvent({ kind: 'SnapshotOk' } as ControlMsg)).toBe(false)
    })
  })

  it('gives up on an action after ten seconds, or when the connection goes', async () => {
    await lab(async ({ taskAction, set, tasks }) => {
      const silent = tasks().act(request)
      await wait(10_000)
      expect(await silent).toEqual({ reached: 0, error: "Amber didn't answer. Check whether it worked." })
      const cut = tasks().act(request)
      await set({ connected: false })
      expect(await cut).toEqual({ reached: 0, error: 'The connection to Amber was lost. Check whether it worked.' })
      expect(await tasks().act(request)).toEqual({ reached: 0, error: "Amber isn't connected right now. Nothing was done." })
      expect(taskAction).toHaveBeenCalledTimes(2)
    })
  })
})

describe('the task manager', () => {
  const sessions: ResourceSession[] = [
    { name: PANE, slot: 3, cwd: '/home/me/api', kind: 'claude', alive: true, title: 'api server', memory_limit_kb: 8 * GB, run_state: 'claude' },
    { name: OTHER, slot: 1, cwd: '/home/me/notes', kind: 'shell', alive: true, memory_limit_kb: 8 * GB },
  ]
  const tree = [
    process(10, 1, 'claude', { cpu: 20, memory_kb: 410 * 1024, age_s: 3 * 3600, folder: '/home/me/api' }),
    process(11, 10, 'npm', { cpu: 0, memory_kb: 60 * 1024 }),
    process(12, 11, 'node', { script: 'vite', cpu: 2080, memory_kb: 1.5 * GB, ports: [5173] }),
    process(13, 900, 'chromium', { cpu: 10, memory_kb: 120 * 1024, left_behind: true }),
  ]
  const busy = load(PANE, {
    slot: 3, cpu: 2120, memory_kb: 2.1 * GB, process_count: 4, left_behind_count: 1,
    main: { pid: 10, is_agent: true }, processes: tree,
  })
  const quiet = load(OTHER, { cpu: 0, memory_kb: 12 * 1024, main: { pid: 20, is_agent: false }, processes: [process(20, 1, 'zsh')] })
  const full: TasksReport = {
    ...report(busy, quiet),
    machine: { cores: 8, cpu: 410, total_kb: 31.1 * GB, available_kb: 11.9 * GB, swap_total_kb: 8 * GB, swap_free_kb: 7.6 * GB },
    outside: [{ label: 'firefox', cpu: 380, memory_kb: 3.4 * GB }],
  }

  function props(more: Partial<TaskManagerProps> & { sessions?: ResourceSession[] } = {}): TaskManagerProps {
    const { sessions: listed = sessions, ...rest } = more
    return {
      rows: resourceRows(listed, {}, new Set(), {}, true), report: full, missing: false, home: '/home/me',
      onOpen: vi.fn(), onAct: vi.fn(async () => ({ reached: 1, error: null })), onClose: vi.fn(), onShow: vi.fn(), onLimit: vi.fn(),
      onFreeze: vi.fn(), onUnfreeze: vi.fn(), onProtect: vi.fn(), onUnprotect: vi.fn(), onKill: vi.fn(),
      onFreezeTab: vi.fn(), onUnfreezeTab: vi.fn(), ...rest,
    }
  }

  const all = (container: FakeElement, selector: string): FakeElement[] => container.querySelectorAll(selector)
  const texts = (container: FakeElement, selector: string): string[] => all(container, selector).map((node) => node.textContent)
  const labelled = (container: FakeElement, label: string): FakeElement => {
    const found = container.querySelector(`[aria-label="${label}"]`)
    if (!found) throw new Error(`nothing labelled "${label}"`)
    return found
  }
  const press = async (node: FakeElement): Promise<void> => { await act(async () => { node.focus(); node.click() }) }
  const item = (container: FakeElement, text: string): FakeElement => {
    const found = all(container, 'button').find((node) => node.textContent === text)
    if (!found) throw new Error(`no button "${text}" among ${texts(container, 'button').join(' | ')}`)
    return found
  }
  const type = async (container: FakeElement, text: string): Promise<void> => {
    const input = labelled(container, 'Search panes and processes')
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), 'value')!.set!.call(input, text)
    await act(async () => { input.dispatchEvent(new FakeEvent('input', { target: input })) })
  }
  const openPane = (container: FakeElement, title = '#3 api server'): Promise<void> => press(labelled(container, `Processes of ${title}`))
  const paneMenu = (container: FakeElement, title = '#3 api server'): Promise<void> => press(labelled(container, `Actions for ${title}`))
  const processMenu = (container: FakeElement, name: string, pid: number): Promise<void> => press(labelled(container, `Actions for ${name}, process ${pid}`))
  const panes = (container: FakeElement): string[] => texts(container, '.task-pane-title')
  const processes = (container: FakeElement): string[] => texts(container, '.task-process-name')
  const dialogs = (container: FakeElement): string[] => all(container, '[role="dialog"]').map((node) => node.getAttribute('aria-label')!)
  /** What Escape does: see useModalScope. */
  const escape = async (container: FakeElement): Promise<void> => {
    const dismiss = all(container, '[role="dialog"]').at(-1)!.querySelector('[data-dismiss]') ?? labelled(container, 'close')
    await act(async () => { dismiss.click() })
  }

  it('shows the machine, the panes by CPU and the other apps', async () => {
    await mounted(async (container, render) => {
      await render(createElement(TaskManager, props()))
      const text = container.textContent
      for (const part of ['CPU', '41%', '19.2 of 31.1 GB', '0.4 GB', '212%', '2.1 of 8 GB', '12 MB of 8 GB', 'Running', '1 left behind', 'firefox', '38%', '3.4 GB']) {
        expect(text).toContain(part)
      }
      expect(panes(container)).toEqual(['#3 api server', '#1 ~/notes'])
      expect(text).toContain("Processes share memory, so they don't add up to the pane's total.")
      expect(text).not.toContain('Restart Amber')
      expect(processes(container)).toEqual([])
    })
  })

  it('opens a pane and shows what runs in it', async () => {
    await mounted(async (container, render) => {
      const onOpen = vi.fn()
      await render(createElement(TaskManager, props({ onOpen, report: { ...full, panes: [{ ...busy, processes: undefined as never }, quiet] } })))
      expect(onOpen).toHaveBeenLastCalledWith([])
      await openPane(container)
      expect(onOpen).toHaveBeenLastCalledWith([PANE])
      expect(container.textContent).toContain('Loading processes…')
      await render(createElement(TaskManager, props({ onOpen, report: { ...full, panes: [{ ...busy, not_listed: 2 }, quiet] } })))
      expect(processes(container)).toEqual(['claude', 'npm', 'node vite', 'chromium'])
      for (const part of [':5173', 'left behind', '3 h', '~/api', '2 more processes aren’t listed.']) expect(container.textContent).toContain(part)
      await openPane(container)
      expect(onOpen).toHaveBeenLastCalledWith([])
      expect(processes(container)).toEqual([])
    })
  })

  it('sorts by the chosen column', async () => {
    await mounted(async (container, render) => {
      await render(createElement(TaskManager, props()))
      await press(item(container, 'Pane'))
      expect(panes(container)).toEqual(['#1 ~/notes', '#3 api server'])
      await press(item(container, 'Memory'))
      expect(panes(container)).toEqual(['#3 api server', '#1 ~/notes'])
    })
  })

  it('looks into every pane while searching, and opens the one with a match', async () => {
    await mounted(async (container, render) => {
      const onOpen = vi.fn()
      await render(createElement(TaskManager, props({ onOpen })))
      await type(container, '5173')
      expect([...(onOpen.mock.calls.at(-1)![0] as string[])].sort()).toEqual([PANE, OTHER])
      expect(panes(container)).toEqual(['#3 api server'])
      expect(processes(container)).toContain('node vite')
      await type(container, 'nowhere')
      expect(container.textContent).toContain('Nothing matches.')
      await type(container, '')
      expect(onOpen).toHaveBeenLastCalledWith([])
      expect(panes(container)).toHaveLength(2)
      expect(processes(container)).toEqual([])
    })
  })

  it('filters, and groups by tab with the actions of the tab', async () => {
    await mounted(async (container, render) => {
      const onFreezeTab = vi.fn()
      const onKill = vi.fn()
      await render(createElement(TaskManager, props({ onFreezeTab, onKill })))
      await press(item(container, 'Shells'))
      expect(panes(container)).toEqual(['#1 ~/notes'])
      await press(item(container, 'Left behind'))
      expect(panes(container)).toEqual(['#3 api server'])
      await press(item(container, 'All'))
      expect(container.textContent).not.toContain('Workspace 1 · Tab 1')
      await press(container.querySelector('.task-group-toggle')!.querySelector('input')!)
      expect(container.textContent).toContain('Workspace 1 · Tab 1')
      await press(item(container, 'Freeze tab'))
      expect(onFreezeTab.mock.calls).toEqual([[[PANE]]])
      await press(item(container, 'Close tab'))
      expect(onKill.mock.calls).toEqual([[[PANE]]])
    })
  })

  it('offers everything a pane had, and Show, Memory limit… and Close', async () => {
    await mounted(async (container, render) => {
      const given = props()
      await render(createElement(TaskManager, given))
      const steps: Array<[string, unknown, unknown[]]> = [
        ['Show', given.onShow, [PANE]], ['Freeze', given.onFreeze, [PANE]], ['Protect', given.onProtect, [PANE]],
        ['Memory limit…', given.onLimit, [PANE]], ['Close', given.onKill, [[PANE]]],
      ]
      await paneMenu(container)
      expect(texts(container, '[role="menuitem"]')).toEqual(steps.map(([label]) => label))
      await escape(container)
      expect(container.querySelector('[role="menu"]')).toBeNull()
      expect(given.onClose).not.toHaveBeenCalled()
      for (const [label, called, args] of steps) {
        await paneMenu(container)
        await press(item(container, label))
        expect(called, label).toHaveBeenCalledTimes(1)
        expect(called, label).toHaveBeenCalledWith(...args)
        expect(container.querySelector('[role="menu"]')).toBeNull()
      }
    })
  })

  it('asks before it ends something, and sends one action for one press', async () => {
    await mounted(async (container, render) => {
      const onAct = vi.fn(async () => ({ reached: 1, error: null }))
      await render(createElement(TaskManager, props({ onAct })))
      await openPane(container)
      await processMenu(container, 'node vite', 12)
      expect(texts(container, '[role="menuitem"]')).toEqual(['Interrupt', 'Pause', 'End', 'Force end'])
      await press(item(container, 'End'))
      expect(onAct).not.toHaveBeenCalled()
      expect(dialogs(container)).toEqual(['Task manager', 'End node vite?'])
      expect(container.textContent).toContain('node vite in #3 api server is asked to finish.')
      await press(item(container, 'Cancel'))
      expect(dialogs(container)).toEqual(['Task manager'])
      expect(onAct).not.toHaveBeenCalled()

      await processMenu(container, 'node vite', 12)
      await press(item(container, 'End'))
      const confirm = all(container, '[role="dialog"]').at(-1)!.querySelectorAll('button').find((node) => node.textContent === 'End')!
      await act(async () => { confirm.click(); confirm.click() })
      expect(onAct.mock.calls).toEqual([[{ pane: PANE, pid: 12, start_time: 120, whole_tree: false, action: 'end' }]])
      expect(dialogs(container)).toEqual(['Task manager'])
    })
  })

  it.each([
    ['Interrupt', 'npm', 11, 'This is like pressing Ctrl-C in #3 api server.', false],
    ['Force end', 'npm', 11, 'npm in #3 api server stops at once. Unsaved work is lost.', false],
    ['Interrupt', 'claude', 10, 'The agent quits and leaves a shell in #3 api server. Its conversation stays saved.', false],
    ['End', 'claude', 10, 'Amber then starts it again with the same conversation.', true],
  ])('words the question for %s on %s', async (action, name, pid, text, freeze) => {
    await mounted(async (container, render) => {
      const onFreeze = vi.fn()
      await render(createElement(TaskManager, props({ onFreeze })))
      await openPane(container)
      await processMenu(container, name, pid)
      await press(item(container, action))
      expect(container.textContent).toContain(text)
      expect(texts(container, 'button').includes('Freeze instead')).toBe(freeze)
      if (!freeze) return
      await press(item(container, 'Freeze instead'))
      expect(onFreeze.mock.calls).toEqual([[PANE]])
      expect(dialogs(container)).toEqual(['Task manager'])
    })
  })

  it('includes everything a process started when told to', async () => {
    await mounted(async (container, render) => {
      const onAct = vi.fn(async () => ({ reached: 2, error: null }))
      await render(createElement(TaskManager, props({ onAct })))
      await openPane(container)
      await processMenu(container, 'node vite', 12)
      expect(container.querySelector('[role="menuitemcheckbox"]')).toBeNull()
      await escape(container)
      await processMenu(container, 'npm', 11)
      await press(container.querySelector('[role="menuitemcheckbox"]')!)
      await press(item(container, 'Force end'))
      expect(container.textContent).toContain('This affects 2 processes.')
      await press(all(container, '[role="dialog"]').at(-1)!.querySelectorAll('button').find((node) => node.textContent === 'Force end')!)
      expect(onAct.mock.calls).toEqual([[{ pane: PANE, pid: 11, start_time: 110, whole_tree: true, action: 'force-end' }]])
    })
  })

  it('pauses and continues without a question, and shows a refusal', async () => {
    await mounted(async (container, render) => {
      const onAct = vi.fn(async () => ({ reached: 0, error: 'That process has already ended' }))
      const paused = { ...busy, paused_count: 1, processes: tree.map((entry) => ({ ...entry, paused: entry.pid === 11 })) }
      await render(createElement(TaskManager, props({ onAct, report: { ...full, panes: [paused, quiet] } })))
      await openPane(container)
      expect(container.textContent).toContain('1 paused')
      await processMenu(container, 'npm', 11)
      expect(texts(container, '[role="menuitem"]')).toEqual(['Interrupt', 'Continue', 'End', 'Force end'])
      await press(item(container, 'Continue'))
      expect(onAct.mock.calls).toEqual([[{ pane: PANE, pid: 11, start_time: 110, whole_tree: false, action: 'continue' }]])
      expect(dialogs(container)).toEqual(['Task manager'])
      expect(container.querySelector('[role="alert"]')!.textContent).toBe('npm: That process has already ended')
    })
  })

  it('leaves only End and Force end while a pane is paused for lack of memory', async () => {
    await mounted(async (container, render) => {
      const low = sessions.map((session) => session.name === PANE
        ? { ...session, paused: { since: 1, grew_kb: 1, over_ms: 1, current_kb: 1, biggest: null, can_freeze: true, auto_resume: true } } : session)
      await render(createElement(TaskManager, props({ sessions: low })))
      await openPane(container)
      await processMenu(container, 'npm', 11)
      expect(all(container, '[role="menuitem"]').filter((node) => !node.disabled).map((node) => node.textContent)).toEqual(['End', 'Force end'])
    })
  })

  it('offers Force end when an End had no effect after five seconds', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    try {
      await mounted(async (container, render) => {
        await render(createElement(TaskManager, props()))
        await openPane(container)
        await processMenu(container, 'npm', 11)
        await press(container.querySelector('[role="menuitemcheckbox"]')!)
        await press(item(container, 'End'))
        await press(all(container, '[role="dialog"]').at(-1)!.querySelectorAll('button').find((node) => node.textContent === 'End')!)
        await wait(4_900)
        expect(container.textContent).not.toContain('Still running')
        await wait(200)
        // The parent ended, what it started didn't.
        const rest = { ...busy, processes: tree.filter((entry) => entry.pid !== 11) }
        await render(createElement(TaskManager, props({ report: { ...full, panes: [rest, quiet] } })))
        expect(all(container, '.task-still-running')).toHaveLength(1)
        // The number now belongs to another process.
        const reused = { ...busy, processes: rest.processes.map((entry) => ({ ...entry, start_time: entry.start_time + 500 })) }
        await render(createElement(TaskManager, props({ report: { ...full, panes: [reused, quiet] } })))
        expect(all(container, '.task-still-running')).toHaveLength(0)
        await render(createElement(TaskManager, props({ report: { ...full, panes: [rest, quiet] } })))
        await press(item(container, 'Force end'))
        expect(dialogs(container).at(-1)).toBe('Force end node vite?')
      })
    } finally {
      vi.useRealTimers()
    }
  })

  it('takes no answer from an Enter key that is still held down', async () => {
    await mounted(async (container, render) => {
      await render(createElement(TaskManager, props()))
      await openPane(container)
      await processMenu(container, 'npm', 11)
      await press(item(container, 'End'))
      const cancel = all(container, '[role="dialog"]').at(-1)!.querySelector('[data-initial-focus]')!
      const enter = async (repeat: boolean): Promise<boolean> => {
        const event = Object.assign(new FakeEvent('keydown', { target: cancel }), { key: 'Enter', repeat })
        await act(async () => { cancel.dispatchEvent(event) })
        return event.defaultPrevented
      }
      expect(await enter(true)).toBe(true)
      expect(await enter(false)).toBe(false)
    })
  })

  it('closes the question when its process or its pane is gone', async () => {
    await mounted(async (container, render) => {
      const ask = async (): Promise<void> => {
        await render(createElement(TaskManager, props()))
        await processMenu(container, 'node vite', 12)
        await press(item(container, 'End'))
        expect(dialogs(container)).toHaveLength(2)
      }
      await render(createElement(TaskManager, props()))
      await openPane(container)
      await ask()
      // Another process took over the number.
      const reused = { ...busy, processes: tree.map((entry) => entry.pid === 12 ? { ...entry, start_time: 999 } : entry) }
      await render(createElement(TaskManager, props({ report: { ...full, panes: [reused, quiet] } })))
      expect(dialogs(container)).toHaveLength(1)
      await render(createElement(TaskManager, props()))
      expect(dialogs(container)).toHaveLength(1)
      await ask()
      await render(createElement(TaskManager, props({ sessions: sessions.slice(1), report: { ...full, panes: [quiet] } })))
      expect(dialogs(container)).toHaveLength(1)
    })
  })

  it('closes the menu, then the question, then the dialog, and returns to the button', async () => {
    await mounted(async (container, render) => {
      const onClose = vi.fn()
      await render(createElement(TaskManager, props({ onClose })))
      await openPane(container)
      const more = labelled(container, 'Actions for node vite, process 12')
      await press(more)
      expect(document.activeElement).not.toBe(more)
      await escape(container)
      expect(document.activeElement).toBe(more)
      await press(more)
      await press(item(container, 'Force end'))
      expect(document.activeElement!.textContent).toBe('Cancel')
      await escape(container)
      expect(dialogs(container)).toEqual(['Task manager'])
      expect(document.activeElement).toBe(more)
      expect(onClose).not.toHaveBeenCalled()
      await escape(container)
      expect(onClose).toHaveBeenCalledTimes(1)
    })
  })

  it('puts the actions and the question into one sheet on a phone', async () => {
    await mounted(async (container, render) => {
      const history = new FakeHistory(window as never)
      Object.assign(window, { history })
      const settle = (): Promise<void> => act(async () => { await new Promise((resolve) => { setTimeout(resolve, 5) }) })
      const back = async (): Promise<void> => { history.back(); await settle() }
      const onAct = vi.fn(async () => ({ reached: 1, error: null }))
      const more = 'Actions for node vite, process 12'
      await render(createElement(TaskManager, props({ onAct, mobile: true })))
      await openPane(container)
      await press(labelled(container, more))
      await settle()
      expect(dialogs(container)).toEqual(['Task manager', 'Actions for node vite'])
      expect(container.querySelector('.pocket-sheet')!.textContent).toContain('#3 api server')

      await press(item(container, 'End'))
      await settle()
      expect(dialogs(container)).toEqual(['Task manager', 'End node vite?'])
      await back()
      expect(dialogs(container)).toEqual(['Task manager', 'Actions for node vite'])
      await press(item(container, 'End'))
      await press(item(container, 'Cancel'))
      expect(dialogs(container)).toEqual(['Task manager', 'Actions for node vite'])
      await settle()
      await back()
      expect(dialogs(container)).toEqual(['Task manager'])
      expect(history.at).toBe(0)
      expect(onAct).not.toHaveBeenCalled()

      await press(labelled(container, more))
      await press(item(container, 'End'))
      await press(container.querySelector('.pocket-sheet')!.querySelectorAll('button').find((node) => node.textContent === 'End')!)
      await settle()
      expect(onAct).toHaveBeenCalledTimes(1)
      expect(dialogs(container)).toEqual(['Task manager'])
      expect(history.at).toBe(0)
      expect(document.activeElement).toBe(labelled(container, more))
    })
  })

  it('is large enough for a finger', () => {
    const css = readFileSync(new URL('./theme.css', import.meta.url), 'utf8')
    const start = css.indexOf('@media (max-width: 700px), (pointer: coarse) {')
    const block = css.slice(start, css.indexOf('\n}', start))
    const large = [...block.matchAll(/^ {2}([^{}]+)\{([^}]*)\}/gm)]
      .filter(([, , rules]) => /min-height: (4[4-9]|[5-9]\d)px/.test(rules!)).flatMap(([, selectors]) => selectors!.split(',').map((one) => one.trim()))
    for (const selector of ['.task-card button', '.task-card select', '.task-card summary', '.task-card label', '.task-card .task-search', '.task-question button', '.task-sheet button']) {
      expect(large).toContain(selector)
    }
  })

  it('does nothing without a connection', async () => {
    await mounted(async (container, render) => {
      await render(createElement(TaskManager, props()))
      await openPane(container)
      await processMenu(container, 'npm', 11)
      await press(item(container, 'End'))
      await render(createElement(TaskManager, props({ readOnly: true })))
      const confirm = all(container, '[role="dialog"]').at(-1)!.querySelectorAll('button').find((node) => node.textContent === 'End')!
      expect(confirm.disabled).toBe(true)
      await escape(container)
      expect(labelled(container, 'Actions for npm, process 11').disabled).toBe(true)
      await paneMenu(container)
      expect(all(container, '[role="menuitem"]').filter((node) => !node.disabled).map((node) => node.textContent)).toEqual(['Show'])
      await escape(container)
      await press(container.querySelector('.task-group-toggle')!.querySelector('input')!)
      for (const label of ['Freeze tab', 'Close tab']) expect(item(container, label).disabled, label).toBe(true)
    })
  })

  it('holds the order while someone is about to click', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    try {
      await mounted(async (container, render) => {
        const calm = { ...full, panes: [{ ...busy, cpu: 1 }, { ...quiet, cpu: 5 }] }
        const before = ['#3 api server', '#1 ~/notes']
        const after = [...before].reverse()
        const show = (value: TasksReport): Promise<void> => render(createElement(TaskManager, props({ report: value })))
        const on = async (name: string): Promise<void> => {
          const list = container.querySelector('.task-list')!
          await act(async () => { list.dispatchEvent(new FakeEvent(name, { target: list })) })
        }
        await show(full)
        await on('pointerover')
        await show(calm)
        expect(panes(container)).toEqual(before)
        await on('pointerout')
        expect(panes(container)).toEqual(after)

        await on('touchstart')
        await on('touchend')
        await show(full)
        expect(panes(container)).toEqual(after)
        await wait(3_000)
        expect(panes(container)).toEqual(before)

        await paneMenu(container)
        await show(calm)
        expect(panes(container)).toEqual(before)
        await escape(container)
        expect(panes(container)).toEqual(after)
      })
    } finally {
      vi.useRealTimers()
    }
  })

  it('keeps a renamed pane open, but not a new one in its slot', async () => {
    await mounted(async (container, render) => {
      const moved = 'amber-2-1-0-a'
      const fresh = 'amber-1-1-0-z'
      const as = (name: string): TaskManagerProps => props({
        sessions: [{ ...sessions[0]!, name }, sessions[1]!], report: { ...full, panes: [{ ...busy, name }, quiet] },
      })
      await render(createElement(TaskManager, props()))
      await openPane(container)
      const onOpen = vi.fn()
      await render(createElement(TaskManager, { ...as(moved), onOpen }))
      expect(processes(container)).toHaveLength(4)
      expect(onOpen).toHaveBeenLastCalledWith([moved])
      await render(createElement(TaskManager, { ...as(fresh), onOpen }))
      expect(processes(container)).toEqual([])
      expect(onOpen).toHaveBeenLastCalledWith([])
    })
  })

  it("shows today's rows and a note with an older daemon", async () => {
    await mounted(async (container, render) => {
      await render(createElement(TaskManager, props({
        report: null, missing: true, rows: resourceRows(sessions, { [OTHER]: { rssKb: 256 * 1024 } }, new Set(), {}),
      })))
      expect(container.textContent).toContain('Restart Amber to see CPU and processes here.')
      expect(container.textContent).toContain('Workspace 1 · Tab 1')
      expect(container.textContent).toContain('256 MB')
      expect(container.textContent).not.toContain("don't add up")
      expect(container.textContent).not.toContain('Left behind')
      expect(all(container, '.task-toggle')).toHaveLength(0)
      expect(panes(container)).toEqual(['#3 api server', '#1 ~/notes'])
      await paneMenu(container)
      expect(texts(container, '[role="menuitem"]')).toEqual(['Show', 'Freeze', 'Protect', 'Memory limit…', 'Close'])
    })
  })
})
