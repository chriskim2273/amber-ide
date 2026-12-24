import type { MainProcess, PaneTasks, TaskProcess, TaskSignal, TasksReport } from '../shared/tasks'
import { memoryFigure, type ResourceRow } from './resourceManager'
import { isAgentKind } from './store'

export type TaskSort = 'cpu' | 'memory' | 'name' | 'processes'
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

/** A process with everything it started. */
export function treeSize(processes: readonly TaskProcess[], pid: number): number {
  const found = new Set([pid])
  for (const parent of found) {
    for (const process of processes) if (process.parent === parent) found.add(process.pid)
  }
  return found.size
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
  const value = ({ load, memoryKb }: TaskRow): number => {
    const measured = sort === 'cpu' ? load?.cpu : sort === 'memory' ? memoryKb : load?.process_count
    return measured ?? -1
  }
  const byName = (a: TaskRow, b: TaskRow): number => a.pane.title.localeCompare(b.pane.title, undefined, { numeric: true, sensitivity: 'base' })
  const bySlot = (a: TaskRow, b: TaskRow): number => (a.pane.slot || Infinity) - (b.pane.slot || Infinity) || 0
  return [...rows].sort((a, b) => (sort === 'name' ? byName(a, b) : value(b) - value(a)) || bySlot(a, b) || (a.pane.name < b.pane.name ? -1 : 1))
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
