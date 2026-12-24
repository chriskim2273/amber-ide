import type { TaskProcess } from '../shared/tasks'
import { Icon } from './Icon'
import { shortCwd } from './tabView'
import { ageLabel, cpuLabel, processTree, programLabel, sizeLabel, type ProcessNode } from './taskManager'

const DEEPEST_INDENT = 8

/** A number is used again; with the start time it means one process. */
export function processKey(process: Pick<TaskProcess, 'pid' | 'start_time'>): string {
  return `${process.pid}:${process.start_time}`
}

export function TaskProcesses({ processes, notListed, home, readOnly, stillRunning, menuFor, onMenu, onForceEnd }: {
  /** In the order to show, or undefined until the daemon sent them. */
  processes: readonly TaskProcess[] | undefined
  notListed: number
  home: string
  readOnly: boolean
  /** Processes that an End didn't end, by key. */
  stillRunning: ReadonlySet<string>
  menuFor: string | null
  onMenu: (process: TaskProcess, button: HTMLElement) => void
  onForceEnd: (process: TaskProcess, button: HTMLElement) => void
}): JSX.Element {
  if (!processes) return <p className="task-note">Loading processes…</p>
  const row = (node: ProcessNode, depth: number): JSX.Element[] => {
    const { process, children } = node
    const name = programLabel(process)
    const key = processKey(process)
    return [
      <li key={key} className={`task-process${process.left_behind ? ' left-behind' : ''}`}>
        <span className="task-process-main" style={{ paddingLeft: Math.min(depth, DEEPEST_INDENT) * 14 }}>
          <span className="task-process-name">{name}</span>
          {process.ports.map((port) => <span key={port} className="task-port">:{port}</span>)}
          {process.paused && <span className="session-tag">Paused</span>}
          {process.left_behind && <span className="session-tag task-warn" title="What started it is gone">left behind</span>}
          {stillRunning.has(key) && <span className="task-still-running">
            Still running{' '}
            <button type="button" className="btn danger-btn" disabled={readOnly} onClick={(event) => onForceEnd(process, event.currentTarget)}>Force end</button>
          </span>}
        </span>
        <span className="task-process-facts">
          <span>{process.pid}</span>
          <span>{ageLabel(process.age_s)}</span>
          <span className="task-folder" title={process.folder}>{process.folder ? shortCwd(process.folder, home) : ''}</span>
        </span>
        <span className="task-cpu">{cpuLabel(process.cpu)}</span>
        <span className="task-memory">{sizeLabel(process.memory_kb)}</span>
        <button type="button" className="icon-btn task-more" aria-label={`Actions for ${name}, process ${process.pid}`} aria-haspopup="menu"
          aria-expanded={menuFor === key} disabled={readOnly} onClick={(event) => onMenu(process, event.currentTarget)}><Icon name="more" /></button>
      </li>,
      ...children.flatMap((child) => row(child, depth + 1)),
    ]
  }
  return (
    <>
      {processes.length === 0 && <p className="task-note">No processes.</p>}
      <ul className="task-processes">{processTree(processes).flatMap((node) => row(node, 0))}</ul>
      {notListed > 0 && <p className="task-note">{notListed} more {notListed === 1 ? 'process isn’t' : 'processes aren’t'} listed.</p>}
    </>
  )
}
