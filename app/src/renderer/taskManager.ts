import type { MainProcess, PaneTasks, TaskProcess, TaskSignal, TasksReport } from '../shared/tasks'
import { parseName } from '../shared/names'
import { memoryFigure, sortResourceRows, type ResourceRow } from './resourceManager'
import { isAgentKind } from './store'

export type TaskSort = 'cpu' | 'memory' | 'name' | 'processes' | 'stable'
export type TaskFilter = 'all' | 'agents' | 'shells' | 'paused' | 'left-behind'

export interface TaskRow {
  pane: ResourceRow
  load: PaneTasks | null
  memoryKb: number | null
  limitKb: number | null
}

export interface ProcessNode {
  process: TaskProcess
  children: ProcessNode[]
}

export interface Question {
  title: string
  text: string
  confirm: string
  offerFreeze: boolean
}

/** Pausing can be undone, so only these are asked about. */
export type AskedSignal = Exclude<TaskSignal, 'pause' | 'continue'>

export function needsQuestion(action: TaskSignal): action is AskedSignal {
  return action !== 'pause' && action !== 'continue'
}

/** The program with its script. */
export function programLabel(process: Pick<TaskProcess, 'name' | 'script'>): string {
  return process.script === undefined ? process.name : `${process.name} ${process.script}`
}

/** 1000 is one core fully busy. */
export function cpuLabel(cpu: number | undefined): string {
  return cpu === undefined ? '—' : `${Math.round(cpu / 10)}%`
}

/** Whole megabytes below one gigabyte, since most processes are small. */
export function sizeLabel(kb: number): string {
  const mb = Math.round(kb / 1024)
  return mb < 1024 ? `${mb} MB` : `${Number((mb / 1024).toFixed(1))} GB`
}

/** `2.1 of 8 GB`: the unit once when both share it. */
export function memoryOf(usedKb: number | null, limitKb: number | null): string {
  if (usedKb === null) return '—'
  const used = sizeLabel(usedKb)
  if (limitKb === null) return used
  const limit = sizeLabel(limitKb)
  return `${used.slice(-2) === limit.slice(-2) ? used.slice(0, -3) : used} of ${limit}`
}

export function ageLabel(seconds: number | undefined): string {
  if (seconds === undefined) return '—'
  if (seconds < 60) return `${Math.floor(seconds)} s`
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min`
  if (seconds < 86_400) return `${Math.floor(seconds / 3600)} h`
  return `${Math.floor(seconds / 86_400)} d`
}

export function taskRows(rows: readonly ResourceRow[], report: TasksReport | null): TaskRow[] {
  const loads = new Map(report?.panes.map((pane) => [pane.name, pane]))
  return rows.map((pane) => {
    const load = loads.get(pane.name) ?? null
    return {
      pane,
      load,
      // Figures of different kinds never stand in for each other.
      memoryKb: load === null ? memoryFigure(pane).kib : load.memory_kb ?? null,
      limitKb: pane.memoryLimitKb || null,
    }
  })
}

/** The same pane now. A move to another tab changes the name, but neither the
 *  slot nor the id at the end; a new pane in a freed slot has another id. */
export function findPane<T extends { name: string; slot: number }>(pane: { name: string; slot: number }, rows: readonly T[]): T | undefined {
  const same = rows.find((row) => row.name === pane.name)
  const id = parseName(pane.name)?.id
  if (same || id === undefined) return same
  return rows.find((row) => row.slot === pane.slot && parseName(row.name)?.id === id)
}

/** Each process below the one that started it, otherwise in the given order. */
export function processTree(processes: readonly TaskProcess[]): ProcessNode[] {
  const listed = new Set(processes.map((process) => process.pid))
  const placed = new Set<number>()
  const node = (process: TaskProcess): ProcessNode => {
    placed.add(process.pid)
    const children: ProcessNode[] = []
    for (const child of processes) {
      if (child.parent === process.pid && !placed.has(child.pid)) children.push(node(child))
    }
    return { process, children }
  }
  const isRoot = (process: TaskProcess): boolean => process.parent === process.pid || !listed.has(process.parent)
  const roots = processes.filter(isRoot).map(node)
  // Only processes that name each other as parent are left.
  for (const process of processes) {
    if (!placed.has(process.pid)) roots.push(node(process))
  }
  return roots
}

/** The numbers of a process and everything it started. */
export function processesBelow(processes: readonly TaskProcess[], pid: number): Set<number> {
  const found = new Set([pid])
  for (const parent of found) {
    for (const process of processes) if (process.parent === parent) found.add(process.pid)
  }
  return found
}

export function treeSize(processes: readonly TaskProcess[], pid: number): number {
  return processesBelow(processes, pid).size
}

function matchesFilter({ pane, load }: TaskRow, filter: TaskFilter): boolean {
  switch (filter) {
    case 'all': return true
    case 'agents': return isAgentKind(pane.kind)
    case 'shells': return !isAgentKind(pane.kind)
    case 'left-behind': return (load?.left_behind_count ?? 0) > 0
    case 'paused':
      return pane.frozen || pane.pausedForMemory === true || (pane.runState?.endsWith('suspended') ?? false) || (load?.paused_count ?? 0) > 0
  }
}

export interface FoundRow {
  row: TaskRow
  /** The match is inside the pane and would be hidden otherwise. */
  opened: boolean
}

function processMatches(process: TaskProcess, query: string): boolean {
  return programLabel(process).toLowerCase().includes(query)
    || (process.folder?.toLowerCase().includes(query) ?? false)
    || String(process.pid).startsWith(query)
    || process.ports.some((port) => `:${port}`.startsWith(query) || String(port).startsWith(query))
}

export function findTasks(rows: readonly TaskRow[], filter: TaskFilter, query: string): FoundRow[] {
  const wanted = query.trim().toLowerCase()
  return rows.filter((row) => matchesFilter(row, filter)).flatMap((row): FoundRow[] => {
    const { title, cwd, kind } = row.pane
    if ([title, cwd, kind].some((text) => text.toLowerCase().includes(wanted))) return [{ row, opened: false }]
    const inside = row.load?.processes?.some((process) => processMatches(process, wanted))
    return inside ? [{ row, opened: true }] : []
  })
}

export function sortTasks(rows: readonly TaskRow[], sort: TaskSort): TaskRow[] {
  // Without a report, figures of different kinds can meet here. They are
  // ranked within their kind only.
  if (sort === 'stable' || (sort === 'memory' && rows.every((row) => row.load === null))) {
    const byPane = new Map(rows.map((row) => [row.pane, row]))
    return sortResourceRows([...byPane.keys()], sort).map((pane) => byPane.get(pane)!)
  }
  const value = ({ load, memoryKb }: TaskRow): number => {
    const measured = sort === 'cpu' ? load?.cpu : sort === 'memory' ? memoryKb : load?.process_count
    return measured ?? -1
  }
  const byName = (a: TaskRow, b: TaskRow): number => a.pane.title.localeCompare(b.pane.title, undefined, { numeric: true, sensitivity: 'base' })
  const bySlot = (a: TaskRow, b: TaskRow): number => (a.pane.slot || Infinity) - (b.pane.slot || Infinity) || 0
  return [...rows].sort((a, b) => (sort === 'name' ? byName(a, b) : value(b) - value(a)) || bySlot(a, b) || (a.pane.name < b.pane.name ? -1 : 1))
}

/** Ranks a process with everything it started, so that a busy one isn't hidden
 *  below an idle parent. */
export function sortProcesses(processes: readonly TaskProcess[], sort: TaskSort): TaskProcess[] {
  const totals = new Map<number, number>()
  const add = ({ process, children }: ProcessNode): number => {
    const own = sort === 'cpu' ? process.cpu ?? 0 : sort === 'memory' ? process.memory_kb : 1
    const total = children.reduce((sum, child) => sum + add(child), own)
    totals.set(process.pid, total)
    return total
  }
  if (sort !== 'name' && sort !== 'stable') processTree(processes).forEach(add)
  return [...processes].sort((a, b) => (sort === 'name'
    ? programLabel(a).localeCompare(programLabel(b), undefined, { numeric: true, sensitivity: 'base' })
    : (totals.get(b.pid) ?? 0) - (totals.get(a.pid) ?? 0)) || a.start_time - b.start_time || a.pid - b.pid)
}

/** The order on screen while someone is about to click. */
export function holdOrder(shown: readonly string[], sorted: readonly string[]): string[] {
  const current = new Set(sorted)
  const before = new Set(shown)
  return [...shown.filter((name) => current.has(name)), ...sorted.filter((name) => !before.has(name))]
}

/** Most reports come without the history, which would make the lines blink. */
export function keepHistory(before: TasksReport | null, next: TasksReport): TasksReport {
  const known = new Map(before?.panes.map((pane) => [pane.name, pane.history]))
  return {
    ...next,
    panes: next.panes.map((pane) => {
      const history = pane.history ?? known.get(pane.name)
      return history === undefined ? pane : { ...pane, history }
    }),
  }
}

const VERBS: Record<AskedSignal, string> = { interrupt: 'Interrupt', end: 'End', 'force-end': 'Force end' }

/** `amber top` and the simple phone page use the same words. */
export function question(
  action: AskedSignal,
  process: TaskProcess,
  pane: { title: string; main?: MainProcess | undefined },
  count: number,
): Question {
  const it = programLabel(process)
  const main = pane.main?.pid === process.pid ? pane.main : undefined
  const ends = action !== 'interrupt'
  const text = [
    action === 'end' ? `${it} in ${pane.title} is asked to finish.`
      : action === 'force-end' ? `${it} in ${pane.title} stops at once. Unsaved work is lost.`
        : main?.is_agent ? `The agent quits and leaves a shell in ${pane.title}. Its conversation stays saved.`
          : `This is like pressing Ctrl-C in ${pane.title}.`,
  ]
  if (ends && main?.is_agent) {
    text.push('Amber then starts it again with the same conversation. To stop it and free its memory, freeze the pane instead.')
  }
  if (ends && main && !main.is_agent) text.push("This is the pane's shell. Ending it closes the pane.")
  if (count > 1) text.push(`This affects ${count} processes.`)
  return { title: `${VERBS[action]} ${it}?`, text: text.join(' '), confirm: VERBS[action], offerFreeze: ends && main?.is_agent === true }
}
