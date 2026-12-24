import { describe, expect, it } from 'vitest'
import type { PaneTasks, TaskProcess, TasksReport } from '../shared/tasks'
import { resourceRows, type ResourceSession } from './resourceManager'
import {
  ageLabel, cpuLabel, findPane, findTasks, holdOrder, keepHistory, memoryOf, needsQuestion, processTree, question, sortProcesses, sortTasks, taskRows, treeSize,
  type ProcessNode, type TaskFilter, type TaskSort,
} from './taskManager'

function process(pid: number, parent: number, name: string, more: Partial<TaskProcess> = {}): TaskProcess {
  return { pid, parent, start_time: pid * 10, name, ports: [], memory_kb: 1024, paused: false, left_behind: false, ...more }
}

function load(name: string, more: Partial<PaneTasks> = {}): PaneTasks {
  return { name, slot: 1, process_count: 1, paused_count: 0, left_behind_count: 0, not_listed: 0, ...more }
}

function report(...panes: PaneTasks[]): TasksReport {
  return { sampled_at_ms: 1, source: 'cgroup2', machine: { cores: 8 }, panes, outside: [] }
}

function session(name: string, slot: number, more: Partial<ResourceSession> = {}): ResourceSession {
  return { name, slot, cwd: `/home/me/${name}`, kind: 'shell', alive: true, title: name, ...more }
}

function rows(sessions: ResourceSession[], tasks: TasksReport | null, frozen: string[] = [], mem = {}) {
  return taskRows(resourceRows(sessions, mem, new Set(frozen), {}), tasks)
}

describe('taskRows', () => {
  it('puts the measured load on the pane it belongs to', () => {
    const [row] = rows([session('web', 1, { memory_limit_kb: 4096 })], report(load('other'), load('web', { cpu: 5, memory_kb: 300 })))
    expect(row).toMatchObject({ load: { cpu: 5 }, memoryKb: 300, limitKb: 4096 })
  })

  it("keeps today's memory figure without a report", () => {
    const [row] = rows([session('web', 1)], null, [], { web: { rssKb: 700 } })
    expect(row).toMatchObject({ load: null, memoryKb: 700, limitKb: null })
  })

  it('does not fill a failed measurement with a figure of another kind', () => {
    const [row] = rows([session('web', 1)], report(load('web')), [], { web: { rssKb: 700 } })
    expect(row?.memoryKb).toBeNull()
  })
})

describe('processTree', () => {
  const names = (nodes: ProcessNode[]): unknown[] => nodes.map((node) => [node.process.name, names(node.children)])

  it('puts each process below the one that started it', () => {
    const tree = processTree([process(3, 2, 'esbuild'), process(1, 900, 'zsh'), process(2, 1, 'node'), process(8, 1, 'vim')])
    expect(names(tree)).toEqual([['zsh', [['node', [['esbuild', []]]], ['vim', []]]]])
  })

  it('shows a process whose parent is not listed on its own', () => {
    expect(names(processTree([process(1, 900, 'zsh'), process(7, 6, 'node')]))).toEqual([['zsh', []], ['node', []]])
  })

  it('ends when processes name each other as parent, and still shows them', () => {
    const tree = processTree([process(1, 2, 'a'), process(2, 1, 'b'), process(3, 3, 'c')])
    expect(names(tree)).toEqual([['c', []], ['a', [['b', []]]]])
  })

  it('counts a process with everything below it', () => {
    const processes = [process(1, 900, 'zsh'), process(2, 1, 'node'), process(3, 2, 'esbuild'), process(4, 1, 'vim')]
    expect(treeSize(processes, 2)).toBe(2)
    expect(treeSize(processes, 1)).toBe(4)
    expect(treeSize([process(1, 2, 'a'), process(2, 1, 'b')], 1)).toBe(2)
  })
})

describe('findTasks', () => {
  const all = rows(
    [
      session('web', 1, { title: 'Shop front', cwd: '/home/me/shop' }),
      session('agent', 2, { kind: 'claude', title: 'Fix login' }),
      session('cold', 3, { kind: 'codex' }),
      session('low', 4, { paused: { since: 1, grew_kb: 0, over_ms: 0, current_kb: 0, biggest: null, can_freeze: false, auto_resume: true } }),
      session('old', 5),
    ],
    report(
      load('web', { processes: [process(4100, 1, 'zsh'), process(4123, 4100, 'node', { script: 'vite.js', ports: [5173], folder: '/srv/app' })] }),
      load('agent', { paused_count: 1 }),
      load('old', { left_behind_count: 2 }),
    ),
    ['cold'],
  )
  const find = (query: string, filter: TaskFilter = 'all') =>
    findTasks(all, filter, query).map(({ row, opened }) => (opened ? `${row.pane.name} opened` : row.pane.name))

  it('finds a pane by its title, folder and kind without opening it', () => {
    expect(find('shop FRONT')).toEqual(['web'])
    expect(find('me/shop')).toEqual(['web'])
    expect(find(' claude ')).toEqual(['agent'])
  })

  it('opens a pane when only something inside it matches', () => {
    for (const query of ['node', 'vite', 'node vite.js', '4123', ':5173', '5173', '/srv/app']) {
      expect(find(query), query).toEqual(['web opened'])
    }
    expect(find('zebra')).toEqual([])
  })

  it('filters', () => {
    expect(find('', 'all')).toHaveLength(5)
    expect(find('', 'agents').sort()).toEqual(['agent', 'cold'])
    expect(find('', 'shells').sort()).toEqual(['low', 'old', 'web'])
    expect(find('', 'left-behind')).toEqual(['old'])
    expect(find('login', 'shells')).toEqual([])
  })

  it('counts frozen panes, panes paused for memory and single paused processes as paused', () => {
    expect(find('', 'paused').sort()).toEqual(['agent', 'cold', 'low'])
    const parked = rows([session('a', 1, { kind: 'pi', run_state: 'memory-suspended' }), session('b', 2, { kind: 'pi', run_state: 'suspended' })], null)
    expect(findTasks(parked, 'paused', '')).toHaveLength(2)
  })
})

describe('sortTasks', () => {
  const all = rows(
    [session('b10', 1), session('gone', 2), session('b9', 3), session('A', 4)],
    report(
      load('b10', { cpu: 0, memory_kb: 900, process_count: 1 }),
      load('b9', { cpu: 50, memory_kb: 100, process_count: 7 }),
      load('A', { cpu: 50, memory_kb: 200, process_count: 2 }),
    ),
  )
  const order = (sort: TaskSort) => sortTasks(all, sort).map((row) => row.pane.name)

  it('puts the most first and what was not measured last', () => {
    expect(order('cpu')).toEqual(['b9', 'A', 'b10', 'gone'])
    expect(order('memory')).toEqual(['b10', 'A', 'b9', 'gone'])
    expect(order('processes')).toEqual(['b9', 'A', 'b10', 'gone'])
  })

  it('sorts names the way people read them', () => {
    expect(order('name')).toEqual(['A', 'b9', 'b10', 'gone'])
  })
})

describe('holdOrder', () => {
  it('keeps what is shown in place, drops what is closed and adds new panes at the end', () => {
    expect(holdOrder(['a', 'b', 'c'], ['d', 'c', 'a', 'e'])).toEqual(['a', 'c', 'd', 'e'])
    expect(holdOrder([], ['b', 'a'])).toEqual(['b', 'a'])
  })
})

describe('keepHistory', () => {
  const history = { cpu: [1, 2], memory_mb: [3, 4] }

  it('keeps old points until a report brings new ones', () => {
    const before = report(load('a', { history }), load('closed', { history }))
    const kept = keepHistory(before, report(load('a'), load('new')))
    expect(kept.panes.map((pane) => pane.history)).toEqual([history, undefined])
    const newer = { cpu: [9], memory_mb: [9] }
    expect(keepHistory(before, report(load('a', { history: newer }))).panes[0]?.history).toEqual(newer)
    const next = report(load('a'))
    expect(keepHistory(null, next)).toEqual(next)
  })
})

describe('question', () => {
  const node = process(5, 1, 'node', { script: 'vite.js' })
  const pane = { title: 'Shop' }
  const agent = { title: 'Shop', main: { pid: 5, is_agent: true } }
  const shell = { title: 'Shop', main: { pid: 5, is_agent: false } }
  const again = ' Amber then starts it again with the same conversation. To stop it and free its memory, freeze the pane instead.'

  it.each([
    ['interrupt', pane, 'Interrupt node vite.js?', 'This is like pressing Ctrl-C in Shop.', 'Interrupt', false],
    ['end', pane, 'End node vite.js?', 'node vite.js in Shop is asked to finish.', 'End', false],
    ['force-end', pane, 'Force end node vite.js?', 'node vite.js in Shop stops at once. Unsaved work is lost.', 'Force end', false],
    ['interrupt', agent, 'Interrupt node vite.js?', 'The agent quits and leaves a shell in Shop. Its conversation stays saved.', 'Interrupt', false],
    ['end', agent, 'End node vite.js?', `node vite.js in Shop is asked to finish.${again}`, 'End', true],
    ['force-end', agent, 'Force end node vite.js?', `node vite.js in Shop stops at once. Unsaved work is lost.${again}`, 'Force end', true],
    ['interrupt', shell, 'Interrupt node vite.js?', 'This is like pressing Ctrl-C in Shop.', 'Interrupt', false],
    ['end', shell, 'End node vite.js?', "node vite.js in Shop is asked to finish. This is the pane's shell. Ending it closes the pane.", 'End', false],
    ['force-end', shell, 'Force end node vite.js?', "node vite.js in Shop stops at once. Unsaved work is lost. This is the pane's shell. Ending it closes the pane.", 'Force end', false],
  ] as const)('%s in %o', (action, where, title, text, confirm, offerFreeze) => {
    expect(question(action, node, where, 1)).toEqual({ title, text, confirm, offerFreeze })
    expect(question(action, node, where, 3).text).toBe(`${text} This affects 3 processes.`)
  })

  it('treats a process that is not the main one as any other', () => {
    const other = { title: 'Shop', main: { pid: 1, is_agent: true } }
    expect(question('end', node, other, 1)).toMatchObject({ text: 'node vite.js in Shop is asked to finish.', offerFreeze: false })
  })

  it('does not ask before a pause, which can be undone', () => {
    expect((['interrupt', 'pause', 'continue', 'end', 'force-end'] as const).filter(needsQuestion)).toEqual(['interrupt', 'end', 'force-end'])
  })
})

describe('labels', () => {
  it('shows CPU use in percent of a core', () => {
    expect([2120, 4, 5, 0, undefined].map(cpuLabel)).toEqual(['212%', '0%', '1%', '0%', '—'])
  })

  it('shows how long something runs', () => {
    expect([0, 59, 60, 3599, 3600, 86_399, 172_800, undefined].map(ageLabel)).toEqual(['0 s', '59 s', '1 min', '59 min', '1 h', '23 h', '2 d', '—'])
  })
})

describe('sorting by place', () => {
  it('goes by workspace, tab and slot', () => {
    const all = rows([session('amber-2-1-0-a', 1), session('amber-1-2-0-b', 2), session('amber-1-1-1-c', 4), session('amber-1-1-0-d', 3)], null)
    expect(sortTasks(all, 'stable').map((row) => row.pane.slot)).toEqual([3, 4, 2, 1])
  })
})

describe('sortProcesses', () => {
  const all = [
    process(1, 900, 'zsh', { cpu: 0, memory_kb: 10 }),
    process(2, 1, 'npm', { cpu: 0, memory_kb: 20 }),
    process(3, 2, 'node', { cpu: 900, memory_kb: 30 }),
    process(4, 1, 'vim', { cpu: 50, memory_kb: 45 }),
  ]
  const order = (sort: TaskSort) => sortProcesses(all, sort).map((entry) => entry.name)

  it('ranks a process with everything it started', () => {
    expect(order('cpu')).toEqual(['zsh', 'npm', 'node', 'vim'])
    expect(order('memory')).toEqual(['zsh', 'npm', 'vim', 'node'])
    expect(order('processes')).toEqual(['zsh', 'npm', 'node', 'vim'])
  })

  it('sorts by name, and otherwise by age', () => {
    expect(order('name')).toEqual(['node', 'npm', 'vim', 'zsh'])
    expect(sortProcesses([...all].reverse(), 'stable').map((entry) => entry.pid)).toEqual([1, 2, 3, 4])
  })
})

describe('memoryOf', () => {
  const GB = 1024 * 1024
  it('says the unit once when both share it', () => {
    expect(memoryOf(2.1 * GB, 8 * GB)).toBe('2.1 of 8 GB')
    expect(memoryOf(12 * 1024, 8 * GB)).toBe('12 MB of 8 GB')
    expect(memoryOf(410 * 1024, 8 * GB)).toBe('410 MB of 8 GB')
    expect(memoryOf(2 * GB, null)).toBe('2 GB')
    expect(memoryOf(null, 8 * GB)).toBe('—')
  })
})

describe('findPane', () => {
  const sessions = (...names: Array<[string, number]>) => resourceRows(names.map(([name, slot]) => session(name, slot)), {}, new Set(), {})

  it('follows a pane that moved to another tab', () => {
    expect(findPane({ name: 'amber-1-1-0-a', slot: 3 }, sessions(['amber-2-1-0-a', 3]))?.name).toBe('amber-2-1-0-a')
  })

  it('does not take a new pane in the same slot for the old one', () => {
    expect(findPane({ name: 'amber-1-1-0-a', slot: 3 }, sessions(['amber-1-1-0-b', 3], ['amber-1-1-1-a', 4]))).toBeUndefined()
    expect(findPane({ name: 'work', slot: 3 }, sessions(['amber-1-1-0-b', 3]))).toBeUndefined()
  })
})
