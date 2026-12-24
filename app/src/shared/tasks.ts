/**
 * What the daemon reports about panes and their processes. Mirrors
 * amber-core::tasks. CPU values are thousandths: 1000 is one core fully busy
 * for a pane or a process, and all cores busy for the machine. A value that
 * couldn't be measured is absent, never 0.
 */
export const FEATURE_TASK_MANAGER = 'task-manager'

export const TASK_SIGNALS = ['interrupt', 'pause', 'continue', 'end', 'force-end'] as const
export type TaskSignal = (typeof TASK_SIGNALS)[number]

export interface MachineLoad {
  cores: number
  cpu?: number
  total_kb?: number
  available_kb?: number
  swap_total_kb?: number
  swap_free_kb?: number
}

export interface MainProcess {
  pid: number
  /** Amber starts it again when it ends. */
  is_agent: boolean
}

/** Oldest first, one point every five seconds. */
export interface PaneHistory {
  cpu: number[]
  memory_mb: number[]
}

export interface TaskProcess {
  pid: number
  parent: number
  start_time: number
  name: string
  script?: string
  folder?: string
  ports: number[]
  age_s?: number
  cpu?: number
  memory_kb: number
  paused: boolean
  left_behind: boolean
}

export interface PaneTasks {
  name: string
  slot: number
  cpu?: number
  memory_kb?: number
  swap_kb?: number
  process_count: number
  paused_count: number
  left_behind_count: number
  main?: MainProcess
  history?: PaneHistory
  /** Only for panes this client asked for. */
  processes?: TaskProcess[]
  not_listed: number
}

export interface OutsideLoad {
  label: string
  cpu?: number
  memory_kb: number
}

export interface TasksReport {
  sampled_at_ms: number
  source: string
  machine: MachineLoad
  panes: PaneTasks[]
  outside: OutsideLoad[]
}

/** One action on one process, as the daemon expects it. */
export interface TaskRequest {
  pane: string
  pid: number
  start_time: number
  whole_tree: boolean
  action: TaskSignal
}

type Body = Record<string, unknown>

function isBody(value: unknown): value is Body {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isCount(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0
}

/** `{ [key]: value }` for a measured number, `{}` for an absent one. */
function measured<K extends string>(body: Body, ...keys: K[]): Partial<Record<K, number>> {
  const out: Partial<Record<K, number>> = {}
  for (const key of keys) {
    const value = body[key]
    if (isCount(value)) out[key] = value
  }
  return out
}

function count(body: Body, key: string): number {
  const value = body[key]
  return isCount(value) ? value : 0
}

function list<T>(value: unknown, decode: (entry: unknown) => T | null): T[] {
  if (!Array.isArray(value)) return []
  return value.map(decode).filter((entry): entry is T => entry !== null)
}

function decodeProcess(value: unknown): TaskProcess | null {
  if (!isBody(value)) return null
  const { pid, parent, start_time, name, memory_kb, cpu, script, folder } = value
  // Without these a row can't be shown or acted on safely.
  if (!isCount(pid) || pid === 0 || !isCount(parent) || !isCount(start_time) || typeof name !== 'string' || !isCount(memory_kb)) return null
  if (cpu !== undefined && !isCount(cpu)) return null
  return {
    pid,
    parent,
    start_time,
    name,
    ...(typeof script === 'string' ? { script } : {}),
    ...(typeof folder === 'string' ? { folder } : {}),
    ports: list(value['ports'], (port) => (isCount(port) ? port : null)),
    ...measured(value, 'age_s', 'cpu'),
    memory_kb,
    paused: value['paused'] === true,
    left_behind: value['left_behind'] === true,
  }
}

function decodeHistory(value: unknown): PaneHistory | null {
  if (!isBody(value)) return null
  const cpu = list(value['cpu'], (point) => (isCount(point) ? point : null))
  const memory_mb = list(value['memory_mb'], (point) => (isCount(point) ? point : null))
  return { cpu, memory_mb }
}

function decodePane(value: unknown): PaneTasks | null {
  if (!isBody(value) || typeof value['name'] !== 'string') return null
  const main = value['main']
  const history = decodeHistory(value['history'])
  return {
    name: value['name'],
    slot: count(value, 'slot'),
    ...measured(value, 'cpu', 'memory_kb', 'swap_kb'),
    process_count: count(value, 'process_count'),
    paused_count: count(value, 'paused_count'),
    left_behind_count: count(value, 'left_behind_count'),
    ...(isBody(main) && isCount(main['pid']) ? { main: { pid: main['pid'], is_agent: main['is_agent'] === true } } : {}),
    ...(history === null ? {} : { history }),
    ...(Array.isArray(value['processes']) ? { processes: list(value['processes'], decodeProcess) } : {}),
    not_listed: count(value, 'not_listed'),
  }
}

function decodeOutside(value: unknown): OutsideLoad | null {
  if (!isBody(value) || typeof value['label'] !== 'string' || !isCount(value['memory_kb'])) return null
  return { label: value['label'], ...measured(value, 'cpu'), memory_kb: value['memory_kb'] }
}

/** Null when `value` isn't a report at all. A broken row is dropped alone. */
export function decodeTasksReport(value: unknown): TasksReport | null {
  if (!isBody(value) || typeof value['source'] !== 'string') return null
  const machine = isBody(value['machine']) ? value['machine'] : {}
  return {
    sampled_at_ms: count(value, 'sampled_at_ms'),
    source: value['source'],
    machine: {
      cores: count(machine, 'cores'),
      ...measured(machine, 'cpu', 'total_kb', 'available_kb', 'swap_total_kb', 'swap_free_kb'),
    },
    panes: list(value['panes'], decodePane),
    outside: list(value['outside'], decodeOutside),
  }
}
