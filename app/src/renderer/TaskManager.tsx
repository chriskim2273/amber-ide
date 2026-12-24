import { useEffect, useRef, useState, type PointerEvent } from 'react'
import type { MemoryDetailsReport } from '../shared/proto'
import type { TaskProcess, TaskRequest, TaskSignal, TasksReport } from '../shared/tasks'
import { useBackLevel } from './backLevels'
import { Icon } from './Icon'
import { formatGb } from './memoryGuard'
import { MemoryReview } from './MemoryReview'
import {
  applyMemoryDetails,
  indexResourceRows,
  isRepeatActivationKey,
  isUserFrozenRow,
  memoryDetailBreakdown,
  memoryFigure,
  memorySampleAgeLabel,
  memorySourceLabel,
  resourceGroupLabel,
  type ResourceIndex,
  type ResourceRow,
} from './resourceManager'
import { Sparkline } from './Sparkline'
import { fmtMem } from './SplitView'
import { shortCwd } from './tabView'
import {
  cpuLabel, findPane, findTasks, holdOrder, memoryOf, needsQuestion, processesBelow, programLabel, question, sizeLabel, sortProcesses, sortTasks, taskRows, treeSize,
  type AskedSignal, type TaskFilter, type TaskRow, type TaskSort,
} from './taskManager'
import { menuPlace, TaskMenu, TaskSheet, type MenuPlace } from './TaskMenu'
import { processKey, TaskProcesses } from './TaskProcesses'
import { TaskQuestion } from './TaskQuestion'
import type { TaskAnswer } from './useTasks'

const STILL_RUNNING_MS = 5_000
const AFTER_TOUCH_MS = 3_000
const ONE_CORE = 1_000

const FIGURE_CELL_LABEL = { charge: 'charge', rss: 'RSS', streamed: 'measured', unknown: 'unavailable' } as const

const FILTERS: ReadonlyArray<readonly [TaskFilter, string]> = [
  ['all', 'All'], ['agents', 'Agents'], ['shells', 'Shells'], ['paused', 'Paused or frozen'], ['left-behind', 'Left behind'],
]

const SORTS: ReadonlyArray<readonly [TaskSort, string]> = [
  ['cpu', 'CPU, busiest first'], ['memory', 'Memory, heaviest first'], ['processes', 'Most processes first'],
  ['name', 'Name'], ['stable', 'Workspace, tab, slot'],
]

const PROCESS_ACTIONS: ReadonlyArray<readonly [Exclude<TaskSignal, 'continue'>, string]> = [
  ['interrupt', 'Interrupt'], ['pause', 'Pause'], ['end', 'End'], ['force-end', 'Force end'],
]

export interface TaskManagerProps {
  rows: ResourceRow[]
  /** Null until the first one arrives, and with an older daemon. */
  report: TasksReport | null
  missing: boolean
  readOnly?: boolean
  /** Cards and sheets for a finger, with a way back through each. */
  mobile?: boolean
  home?: string
  /** Solicited detailed-memory snapshot, already matched to live rows by
   *  name+slot. Absent = legacy daemon: the streamed readings stand alone. */
  memoryDetails?: MemoryDetailsReport | null
  memoryDetailsLoading?: boolean
  /** Clock for the detailed sample's age; defaults to the render time. */
  nowMs?: number
  /** The panes whose processes are needed from now on. */
  onOpen: (names: string[]) => void
  onAct: (request: TaskRequest) => Promise<TaskAnswer>
  onClose: () => void
  onShow: (name: string) => void
  onLimit?: ((name: string) => void) | undefined
  onFreeze: (name: string) => void
  onUnfreeze: (name: string) => void
  onProtect?: (name: string) => void
  onUnprotect?: (name: string) => void
  onKill: (names: string[]) => void
  onFreezeTab: (names: string[]) => void
  onUnfreezeTab: (names: string[]) => void
}

interface PaneRef { name: string; slot: number }
interface ProcessRef { pid: number; start_time: number }
interface Target { pane: PaneRef; process?: ProcessRef }
interface OpenMenu extends Target { place: MenuPlace; wholeTree: boolean }
/** With the state at that moment, which stands while no list is there. */
interface Asked { row: TaskRow; process: TaskProcess; action: AskedSignal; wholeTree: boolean }

/** Rows must not move away from under a pointer or a finger. */
function useHold() {
  const [over, setOver] = useState(false)
  const [touched, setTouched] = useState(false)
  const timer = useRef<ReturnType<typeof setTimeout>>()
  useEffect(() => () => clearTimeout(timer.current), [])
  const letGo = (): void => {
    clearTimeout(timer.current)
    timer.current = setTimeout(() => setTouched(false), AFTER_TOUCH_MS)
  }
  const handlers = {
    onPointerEnter: (event: PointerEvent) => { if (event.pointerType !== 'touch') setOver(true) },
    onPointerLeave: () => setOver(false),
    onTouchStart: () => { clearTimeout(timer.current); setTouched(true) },
    onTouchEnd: letGo,
    onTouchCancel: letGo,
  }
  return { held: over || touched, handlers }
}

function paneTitle(row: ResourceRow, home: string): string {
  const title = row.title === row.cwd ? shortCwd(row.cwd, home) : row.title
  return row.slot ? `#${row.slot} ${title}` : title
}

function Meter({ label, share, text }: { label: string; share: number | null; text: string }): JSX.Element {
  return (
    <span className="task-meter">
      {label}
      {share !== null && <span className="task-meter-bar" aria-hidden="true"><span style={{ width: `${Math.min(100, Math.max(0, share * 100))}%` }} /></span>}
      <strong>{text}</strong>
    </span>
  )
}

function Machine({ report }: { report: TasksReport }): JSX.Element {
  const { cpu, total_kb: total, available_kb: available, swap_total_kb: swapTotal, swap_free_kb: swapFree } = report.machine
  return (
    <div className="task-machine" aria-label="this machine">
      <Meter label="CPU" share={cpu === undefined ? null : cpu / 1000} text={cpuLabel(cpu)} />
      {total !== undefined && available !== undefined && total > 0 &&
        <Meter label="Memory" share={(total - available) / total} text={memoryOf(total - available, total)} />}
      {swapTotal !== undefined && swapFree !== undefined && swapTotal > 0 &&
        <Meter label="Swap" share={null} text={formatGb(swapTotal - swapFree)} />}
    </div>
  )
}

/** Without a report: what the streamed and detailed readings add up to. */
function MeasuredSummary({ count, summary, memoryDetails, loading, nowMs }: {
  count: number
  summary: ResourceIndex['summary']
  memoryDetails: MemoryDetailsReport | null | undefined
  loading: boolean | undefined
  nowMs: number | undefined
}): JSX.Element {
  // The summary leads with the same per-kind figures the groups and
  // rows show — never the streamed-only subtotal alone, which reads
  // "Unmeasured" for a session only the detailed report measured.
  const hasDetailedFigure = summary.figures.some((figure) => figure.kind === 'charge' || figure.kind === 'rss')
  const partial = summary.partial || (memoryDetails?.partial ?? false)
  const sessionWord = count === 1 ? 'session' : 'sessions'
  return (
    <div className="activity-summary" aria-label="resource summary">
      <span><strong>{count}</strong> {sessionWord}</span>
      <span title="Totals are per measurement kind; charge, process-tree RSS and streamed readings are never added together. Sessions with no trustworthy reading are excluded.">
        {summary.figures.length > 0 ? (
          <>
            {summary.figures.map((figure, index) => (
              <span key={figure.kind}>
                {index > 0 ? ' · ' : ''}<strong>{fmtMem(figure.kib)}</strong> {figure.label}
                {partial && ` (partial — ${figure.count} of ${count} ${sessionWord})`}
              </span>
            ))}
            {summary.unknownCount > 0 && ` · ${summary.unknownCount} unavailable`}
          </>
        ) : (
          <><strong>Unmeasured</strong> memory</>
        )}
      </span>
      <span><strong>{summary.frozenCount}</strong> frozen</span>
      {memoryDetails ? (
        <span title="Detailed per-session memory measured by the daemon for this dialog. Counters the daemon could not read are omitted, never shown as zero.">
          {!hasDetailedFigure && `detailed: ${memorySourceLabel(memoryDetails.source)}${memoryDetails.partial ? ' · partial' : ''} · `}
          {memorySampleAgeLabel(memoryDetails.sampled_at_ms, nowMs ?? Date.now())}
        </span>
      ) : loading ? (
        <span>loading detailed memory…</span>
      ) : null}
    </div>
  )
}

function measuredSubtotals(group: ResourceIndex['groups'][number]): string {
  const figures = group.figures.length > 0
    ? group.figures.map((figure) => `${figure.label} ${fmtMem(figure.kib)} (${figure.count} of ${group.rows.length} ${group.rows.length === 1 ? 'session' : 'sessions'})`).join(' · ')
    : 'memory unavailable'
  return figures + (group.unknownCount > 0 ? ` · ${group.unknownCount} unavailable` : '') + (group.partial ? ' · partial' : '')
}

function reportedSubtotals(rows: readonly TaskRow[]): string {
  const cpu = rows.flatMap((row) => row.load?.cpu ?? [])
  const memory = rows.flatMap((row) => row.memoryKb ?? [])
  const sum = (values: number[]): number => values.reduce((total, value) => total + value, 0)
  return [cpu.length > 0 ? cpuLabel(sum(cpu)) : '', memory.length > 0 ? sizeLabel(sum(memory)) : ''].filter(Boolean).join(' · ')
}

export function TaskManager({
  rows, report, missing, readOnly = false, mobile = false, home = '', memoryDetails, memoryDetailsLoading, nowMs, onOpen, onAct, onClose, onShow, onLimit,
  onFreeze, onUnfreeze, onProtect, onUnprotect, onKill, onFreezeTab, onUnfreezeTab,
}: TaskManagerProps): JSX.Element {
  const [sortChoice, setSort] = useState<TaskSort | null>(null)
  const [groupChoice, setGrouped] = useState<boolean | null>(null)
  const [filter, setFilter] = useState<TaskFilter>('all')
  const [query, setQuery] = useState('')
  const [openPanes, setOpenPanes] = useState<readonly PaneRef[]>([])
  const [menu, setMenu] = useState<OpenMenu | null>(null)
  const [asked, setAsked] = useState<Asked | null>(null)
  const [refusal, setRefusal] = useState<string | null>(null)
  const [stillRunning, setStillRunning] = useState<ReadonlySet<string>>(new Set())
  const { held, handlers: holdHandlers } = useHold()
  /** The button to return to from a menu or question. */
  const origin = useRef<HTMLElement | null>(null)
  const shown = useRef(new Map<string, readonly string[]>())
  const timers = useRef(new Set<ReturnType<typeof setTimeout>>())
  const mounted = useRef(true)
  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
      for (const timer of timers.current) clearTimeout(timer)
    }
  }, [])

  // An older daemon gets the view it had: grouped, by memory.
  const sort = sortChoice ?? (missing ? 'memory' : 'cpu')
  const grouped = groupChoice ?? missing

  const measured = memoryDetails ? applyMemoryDetails(rows, memoryDetails) : rows
  const index = indexResourceRows(measured)
  const tasks = taskRows(measured, report)
  // Judge an agent by what the list says it uses, without cached files.
  const reviewed = tasks.map(({ pane, load }) => pane.memoryDetail && load?.memory_kb !== undefined
    ? { ...pane, memoryDetail: { ...pane.memoryDetail, charged_kib: load.memory_kb } } : pane)

  const openRows = openPanes.flatMap((pane) => findPane(pane, rows) ?? [])
  const searching = query.trim() !== ''
  const wanted = missing ? [] : searching
    ? findTasks(tasks, filter, '').filter(({ row }) => row.pane.alive).map(({ row }) => row.pane.name)
    : openRows.map((row) => row.name)
  const wantedKey = [...wanted].sort().join('\0')
  useEffect(() => { onOpen(wanted) }, [wantedKey])

  const found = findTasks(tasks, filter, query)
  const openedBySearch = new Set(found.filter(({ opened }) => opened).map(({ row }) => row.pane.name))
  const holding = held || menu !== null || asked !== null
  const inOrder = (key: string, sorted: string[]): string[] => {
    const order = holding ? holdOrder(shown.current.get(key) ?? [], sorted) : sorted
    shown.current.set(key, order)
    return order
  }
  const arrange = (key: string, some: readonly TaskRow[]): TaskRow[] => {
    const byName = new Map(some.map((row) => [row.pane.name, row]))
    return inOrder(key, sortTasks(some, sort).map((row) => row.pane.name)).map((name) => byName.get(name)!)
  }
  const arrangeProcesses = (pane: string, processes: readonly TaskProcess[]): TaskProcess[] => {
    const byKey = new Map(processes.map((process) => [processKey(process), process]))
    return inOrder(`in ${pane}`, sortProcesses(processes, sort).map(processKey)).map((key) => byKey.get(key)!)
  }

  /** The target as it is now, or null when it's gone. */
  const lookUp = (target: Target): { row: TaskRow; process: TaskProcess | undefined } | null => {
    const pane = findPane(target.pane, rows)
    const row = pane && tasks.find((candidate) => candidate.pane.name === pane.name)
    if (!row) return null
    const wantedProcess = target.process
    if (!wantedProcess) return { row, process: undefined }
    const listed = row.load?.processes
    const process = listed?.find((candidate) => candidate.pid === wantedProcess.pid && candidate.start_time === wantedProcess.start_time)
    return process ? { row, process } : null
  }
  const askedPane = asked && findPane(asked.row.pane, rows)
  const askedNow = asked && lookUp({ pane: asked.row.pane, process: asked.process })
  // Only a list without the process means that it ended.
  const askedGone = asked !== null && !askedNow
    && (!askedPane?.alive || tasks.some((row) => row.pane.name === askedPane.name && row.load?.processes !== undefined))
  const menuNow = menu && lookUp(menu)
  const menuGone = menu !== null && !menuNow
  useEffect(() => { if (askedGone) setAsked(null) }, [askedGone])
  useEffect(() => { if (menuGone) setMenu(null) }, [menuGone])

  const goBack = (): void => { origin.current?.focus() }
  const closeMenu = (): void => { setMenu(null); goBack() }
  const closeQuestion = (): void => { setAsked(null); setMenu(null); goBack() }
  /** On a phone the question is the second page of the menu, which is still there. */
  const cancelQuestion = (): void => { setAsked(null); if (!menu) goBack() }
  useBackLevel(mobile && menu !== null, closeMenu)
  useBackLevel(mobile && asked !== null, cancelQuestion)
  const openMenu = (target: Target, button: HTMLElement): void => {
    origin.current = button
    setMenu({ ...target, place: menuPlace(button), wholeTree: false })
  }
  /** Runs a menu item. The focus goes back first, so that a dialog which the
   *  item opens knows where to return to. */
  const choose = (run: () => void) => (): void => { closeMenu(); run() }

  const send = async (row: TaskRow, process: TaskProcess, action: TaskSignal, wholeTree: boolean): Promise<void> => {
    const processes = row.load?.processes ?? []
    const reached = wholeTree ? processesBelow(processes, process.pid) : new Set([process.pid])
    const keys = processes.filter((candidate) => reached.has(candidate.pid)).map(processKey)
    setRefusal(null)
    const answer = await onAct({ pane: row.pane.name, pid: process.pid, start_time: process.start_time, whole_tree: wholeTree, action })
    if (!mounted.current) return
    if (answer.error !== null) {
      setRefusal(`${programLabel(process)}: ${answer.error}`)
      return
    }
    if (action !== 'end') return
    const timer = setTimeout(() => {
      timers.current.delete(timer)
      setStillRunning((before) => new Set([...before, ...keys]))
    }, STILL_RUNNING_MS)
    timers.current.add(timer)
  }
  const act = (row: TaskRow, process: TaskProcess, action: TaskSignal, wholeTree: boolean): void => {
    if (needsQuestion(action)) setAsked({ row, process, action, wholeTree })
    else void send(row, process, action, wholeTree)
  }

  const togglePane = (pane: ResourceRow): void => setOpenPanes((before) => {
    const rest = before.filter((entry) => findPane(entry, rows)?.name !== pane.name)
    return rest.length === before.length ? [...before, { name: pane.name, slot: pane.slot }] : rest
  })

  const paneMenu = (row: TaskRow): JSX.Element => {
    const { pane } = row
    const { name } = pane
    const entry = (label: string, run: () => void, more: { always?: boolean; danger?: boolean; title?: string } = {}): JSX.Element => (
      <button type="button" className={`ctx-item${more.danger ? ' danger' : ''}`} role="menuitem" title={more.title}
        disabled={readOnly && !more.always} onClick={choose(run)}>{label}</button>
    )
    return <>
      {pane.ws !== null && entry('Show', () => onShow(name), { always: true })}
      {pane.alive && (isUserFrozenRow(pane) ? entry('Unfreeze', () => onUnfreeze(name)) : entry('Freeze', () => onFreeze(name)))}
      {pane.alive && onProtect && onUnprotect && (pane.protected
        ? entry('Unprotect', () => onUnprotect(name), { title: 'Allow automatic suspension again' })
        : entry('Protect', () => onProtect(name), { title: 'Never park this session automatically' }))}
      {pane.alive && onLimit && entry('Memory limit…', () => onLimit(name))}
      {entry('Close', () => onKill([name]), { danger: true })}
    </>
  }

  const processMenu = (current: OpenMenu, row: TaskRow, process: TaskProcess): JSX.Element => {
    const count = treeSize(row.load?.processes ?? [], process.pid)
    const wholeTree = current.wholeTree && count > 1
    return <>
      {count > 1 && <>
        <button type="button" role="menuitemcheckbox" className="ctx-item" aria-checked={wholeTree}
          onClick={() => setMenu({ ...current, wholeTree: !wholeTree })}>
          <span className="task-check" aria-hidden="true">{wholeTree ? '✓' : ''}</span>With everything it started ({count})
        </button>
        <div className="ctx-sep" />
      </>}
      {PROCESS_ACTIONS.map(([action, label]) => {
        const signal = action === 'pause' && process.paused ? 'continue' : action
        // Other signals would take effect much later.
        const later = row.pane.pausedForMemory && action !== 'end' && action !== 'force-end'
        return (
          <button key={action} type="button" role="menuitem" className={`ctx-item${action === 'force-end' ? ' danger' : ''}`}
            disabled={readOnly || later} title={later ? 'This pane is paused because memory is low' : undefined}
            onClick={mobile && needsQuestion(signal) ? () => act(row, process, signal, wholeTree) : choose(() => act(row, process, signal, wholeTree))}>{signal === 'continue' ? 'Continue' : label}</button>
        )
      })}
    </>
  }

  const paneRow = (row: TaskRow): JSX.Element => {
    const { pane, load } = row
    const title = paneTitle(pane, home)
    const open = !missing && pane.alive && (openRows.some((entry) => entry.name === pane.name) || openedBySearch.has(pane.name))
    const self: PaneRef = { name: pane.name, slot: pane.slot }
    const figure = memoryFigure(pane)
    // The lead figure already shows in the memory cell;
    // the breakdown lists only the other counters.
    const primaryKey = figure.kind === 'charge' ? 'charged' : figure.kind === 'rss' ? 'rss' : null
    const breakdown = (missing || open) && pane.memoryDetail
      ? memoryDetailBreakdown(pane.memoryDetail).filter((entry) => entry.key !== primaryKey).map((entry) => `${entry.label} ${fmtMem(entry.kib)}`).join(' · ')
      : ''
    const partial = (missing || open) && (pane.memoryDetail?.partial || (breakdown !== '' && memoryDetails?.partial))
    const menuFor = menu?.process && findPane(menu.pane, rows)?.name === pane.name ? processKey(menu.process) : null
    return (
      <li key={pane.name} className="task-pane">
        <div className="task-row">
          {!missing && (pane.alive
            ? <button type="button" className="icon-btn task-toggle" aria-label={`Processes of ${title}`} aria-expanded={open}
              disabled={openedBySearch.has(pane.name)} onClick={() => togglePane(pane)}><Icon name="down" /></button>
            : <span className="task-toggle" />)}
          <span className="task-pane-main">
            <span className="task-pane-title" title={pane.title}>{title}</span>
            <span className="session-sub">
              {pane.kind}{pane.title === pane.cwd ? '' : ` · ${shortCwd(pane.cwd, home)}`}
              {pane.protected && <span className="session-tag protected"> protected</span>}
              {pane.limitUnavailable && <span className="session-tag" title="This system can't limit the memory of this pane"> limit unavailable</span>}
            </span>
            {(breakdown || partial) && (
              <span className="session-sub" title={breakdown}>
                {breakdown}
                {partial && <span className="session-tag"> partial</span>}
              </span>
            )}
          </span>
          <span className="task-state">
            <span className={pane.alive ? undefined : 'session-tag dead'}>{pane.stateLabel}</span>
            {(load?.paused_count ?? 0) > 0 && <span className="session-tag">{load!.paused_count} paused</span>}
            {(load?.left_behind_count ?? 0) > 0 && <span className="session-tag task-warn">{load!.left_behind_count} left behind</span>}
          </span>
          {!missing && <span className="task-cpu">
            {cpuLabel(load?.cpu)}
            <Sparkline points={load?.history?.cpu} top={ONE_CORE} title="CPU, last five minutes" />
          </span>}
          {missing || !load
            ? <span className="task-memory" title={figure.kib === null ? 'No trustworthy memory reading for this session' : `${figure.label} — last measured reading`}>
              {figure.kib !== null ? fmtMem(figure.kib) : '—'}
              {figure.kib !== null && <span className="session-tag"> {FIGURE_CELL_LABEL[figure.kind]}</span>}
            </span>
            : <span className="task-memory">
              {memoryOf(row.memoryKb, row.limitKb)}
              <Sparkline points={load.history?.memory_mb} top={(row.limitKb ?? 0) / 1024} title="Memory, last five minutes" />
            </span>}
          {!missing && <span className="task-count">{load?.process_count ?? '—'}{mobile && load && (load.process_count === 1 ? ' process' : ' processes')}</span>}
          <button type="button" className="icon-btn task-more" aria-label={`Actions for ${title}`} aria-haspopup="menu"
            aria-expanded={menu !== null && !menu.process && findPane(menu.pane, rows)?.name === pane.name}
            onClick={(event) => openMenu({ pane: self }, event.currentTarget)}><Icon name="more" /></button>
        </div>
        {open && <TaskProcesses processes={load?.processes && arrangeProcesses(pane.name, load.processes)} notListed={load?.not_listed ?? 0}
          home={home} readOnly={readOnly} stillRunning={stillRunning} menuFor={menuFor}
          onMenu={(process, button) => openMenu({ pane: self, process }, button)}
          onForceEnd={(process, button) => { origin.current = button; act(row, process, 'force-end', false) }} />}
      </li>
    )
  }

  const lists: Array<{ key: string; header: JSX.Element | null; rows: TaskRow[] }> = grouped
    ? index.groups.flatMap((group) => {
      const names = new Set(group.rows.map((row) => row.name))
      const inside = found.map(({ row }) => row).filter((row) => names.has(row.pane.name))
      if (inside.length === 0) return []
      const label = resourceGroupLabel(group)
      const live = group.rows.find((row) => row.alive)
      const peers = live ? index.peersByName.get(live.name) ?? [] : []
      const every = [...names]
      return [{
        key: group.key,
        rows: arrange(group.key, inside),
        header: (
          <div className="task-group">
            <span className="session-sub" title={missing ? 'Subtotals are per measurement kind; charge, process-tree RSS and unidentified streamed readings are never added together.' : undefined}>
              <strong>{label}</strong> — {missing ? measuredSubtotals(group) : reportedSubtotals(tasks.filter((row) => names.has(row.pane.name)))}
            </span>
            {group.ws !== null && <span className="task-group-actions">
              {live && peers.length > 0 && (index.tabFrozenByName.get(live.name)
                ? <button type="button" disabled={readOnly} className="btn btn-ghost" onClick={() => onUnfreezeTab([...peers])}>Unfreeze tab</button>
                : <button type="button" disabled={readOnly} className="btn btn-ghost" onClick={() => onFreezeTab([...peers])}>Freeze tab</button>)}
              <button type="button" disabled={readOnly} className="btn btn-ghost" onClick={() => onKill(every)}>Close tab</button>
            </span>}
          </div>
        ),
      }]
    })
    : [{ key: 'all', header: null, rows: arrange('all', found.map(({ row }) => row)) }]

  const stillLooking = searching && tasks.some((row) => row.pane.alive && row.load !== null && row.load.processes === undefined)
  const heading = (value: TaskSort, label: string, className: string): JSX.Element => (
    <button type="button" className={`${className}${sort === value ? ' active' : ''}`} aria-pressed={sort === value} onClick={() => setSort(value)}>{label}</button>
  )
  const asking = askedNow ?? asked
  const menuLabel = menuNow ? `Actions for ${menuNow.process ? programLabel(menuNow.process) : paneTitle(menuNow.row.pane, home)}` : ''
  const menuItems = menuNow && (menuNow.process ? processMenu(menu!, menuNow.row, menuNow.process) : paneMenu(menuNow.row))

  return (
    <>
      <div className="help-overlay" onClick={onClose}>
        <div className="help-card dialog-card sessions-card task-card" role="dialog" aria-modal="true" aria-label="Task manager"
          style={{ colorScheme: 'dark' }}
          onKeyDown={(event) => {
            // A held Enter/Space repeats keydown (and button clicks);
            // swallow repeats aimed at a button so one press fires once.
            if (!isRepeatActivationKey(event)) return
            if ((event.target as HTMLElement).closest?.('button')) event.preventDefault()
          }}
          onClick={(event) => event.stopPropagation()}>
          {/* Escape presses the first of these: it closes the menu before the dialog. */}
          {menu && !mobile && <button type="button" hidden data-dismiss tabIndex={-1} onClick={closeMenu} />}
          <div className="help-head">
            <span className="help-title">Task manager ({rows.length})</span>
            <input className="router-input task-search" type="search" aria-label="Search panes and processes" value={query}
              placeholder={missing ? 'Search name or folder' : 'Search name, folder, process or port'} onChange={(event) => setQuery(event.target.value)} />
            <button type="button" className="icon-btn" aria-label="close" title="close" data-initial-focus onClick={onClose}><Icon name="close" /></button>
          </div>
          <div className="dialog-body">
            {missing && <p className="dialog-text" role="status">Restart Amber to see CPU and processes here.</p>}
            {report && <Machine report={report} />}
            {missing && <MeasuredSummary count={rows.length} summary={index.summary} memoryDetails={memoryDetails} loading={memoryDetailsLoading} nowMs={nowMs} />}
            <div className="task-tools">
              <span className="session-view-tabs" role="group" aria-label="Filter">
                {FILTERS.filter(([value]) => !missing || value !== 'left-behind').map(([value, label]) => (
                  <button key={value} type="button" className={filter === value ? 'active' : ''} aria-pressed={filter === value} onClick={() => setFilter(value)}>{label}</button>
                ))}
              </span>
              <label className="task-group-toggle"><input type="checkbox" checked={grouped} onChange={() => setGrouped(!grouped)} /> Group by tab</label>
              <label className="task-sort">
                Sort{' '}
                <select
                  aria-label={grouped ? 'Sort sessions within workspace and tab' : 'Sort panes'}
                  style={{ colorScheme: 'inherit' }}
                  value={sort}
                  onChange={(event) => setSort(event.target.value as TaskSort)}
                >
                  {SORTS.filter(([value]) => !missing || (value !== 'cpu' && value !== 'processes')).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
                </select>
              </label>
            </div>
            {refusal && <p className="dialog-text dialog-error" role="alert">{refusal}</p>}
            <MemoryReview rows={reviewed} readOnly={readOnly} onFreeze={onFreeze} />
            {rows.length === 0 ? <div className="session-empty">No sessions.</div>
              : found.length === 0 && <div className="session-empty" role="status">{stillLooking ? 'Looking into the panes…' : 'Nothing matches.'}</div>}
            <div className={`task-list${missing ? ' without-load' : ''}`} {...holdHandlers}>
              {found.length > 0 && <div className="task-row task-headings">
                {!missing && <span />}
                {heading('name', 'Pane', 'task-pane-main')}
                <span className="task-state">State</span>
                {!missing && heading('cpu', 'CPU', 'task-cpu')}
                {heading('memory', 'Memory', 'task-memory')}
                {!missing && heading('processes', 'Processes', 'task-count')}
                <span />
              </div>}
              {lists.map((list) => (
                <section key={list.key}>
                  {list.header}
                  <ul className="task-panes">{list.rows.map(paneRow)}</ul>
                </section>
              ))}
            </div>
            {report && <p className="task-note">Processes share memory, so they don't add up to the pane's total.</p>}
            {report && report.outside.length > 0 && (
              <section className="task-outside" aria-label="Other apps">
                <p className="task-note">Other apps on this machine (can't be changed here)</p>
                <ul>
                  {report.outside.map((app, position) => (
                    <li key={`${position} ${app.label}`}><span>{app.label}</span> {cpuLabel(app.cpu)} {sizeLabel(app.memory_kb)}</li>
                  ))}
                </ul>
              </section>
            )}
          </div>
          {menuNow && !mobile && <TaskMenu label={menuLabel} place={menu!.place} onClose={closeMenu}>{menuItems}</TaskMenu>}
        </div>
      </div>
      {menuNow && mobile && !asked && (
        <TaskSheet label={menuLabel} title={menuNow.process ? programLabel(menuNow.process) : paneTitle(menuNow.row.pane, home)}
          detail={menuNow.process
            ? `${paneTitle(menuNow.row.pane, home)} · ${cpuLabel(menuNow.process.cpu)} · ${sizeLabel(menuNow.process.memory_kb)}`
            : `${menuNow.row.pane.kind} · ${shortCwd(menuNow.row.pane.cwd, home)}`}
          onClose={closeMenu}>{menuItems}</TaskSheet>
      )}
      {asked && asking?.process && !askedGone && (
        <TaskQuestion
          sheet={mobile} readOnly={readOnly}
          question={question(asked.action, asking.process, { title: paneTitle(asking.row.pane, home), main: asking.row.load?.main },
            asked.wholeTree ? treeSize(asking.row.load?.processes ?? [], asking.process.pid) : 1)}
          onConfirm={() => { closeQuestion(); void send(asking.row, asking.process ?? asked.process, asked.action, asked.wholeTree) }}
          onFreeze={() => { closeQuestion(); onFreeze(asking.row.pane.name) }}
          onCancel={cancelQuestion}
        />
      )}
    </>
  )
}
