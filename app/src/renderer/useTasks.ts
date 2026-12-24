import { useCallback, useEffect, useRef, useState } from 'react'
import type { ControlMsg } from '../shared/proto'
import type { TaskRequest, TasksReport } from '../shared/tasks'
import { keepHistory } from './taskManager'

const EVERY_MS = 2_000
const NO_ANSWER_MS = 6_000
const ACTION_MS = 10_000
const HISTORY_EVERY = 3

export interface TaskAnswer {
  reached: number
  error: string | null
}

interface Poll {
  /** The request whose answer counts; 0 for none. */
  id: number
  asked: readonly string[]
  ask: () => void
  answered: (report: TasksReport | null) => void
}

/** The daemon's list of panes and processes, kept fresh while `wanted`. */
export function useTasks({ wanted, connected, supported, open }: {
  wanted: boolean
  connected: boolean
  supported: boolean
  /** The panes whose processes are needed. */
  open: readonly string[]
}): {
  report: TasksReport | null
  /** The daemon is too old for this. */
  missing: boolean
  act: (request: TaskRequest) => Promise<TaskAnswer>
  /** True when the message was meant for this hook. */
  onEvent: (msg: ControlMsg) => boolean
} {
  const [report, setReport] = useState<TasksReport | null>(null)
  const [refused, setRefused] = useState(false)
  // Not from 1: after a reload, answers to the page before could still arrive.
  const lastId = useRef(Date.now())
  const poll = useRef<Poll | null>(null)
  const actions = useRef(new Map<number, (answer: TaskAnswer) => void>())
  const openNow = useRef(open)
  openNow.current = open
  const connectedNow = useRef(connected)
  connectedNow.current = connected

  const active = wanted && connected && supported
  useEffect(() => {
    if (!active) return
    let timer: ReturnType<typeof setTimeout> | undefined
    let count = 0
    let withHistory = false
    let known = new Set<string>()
    let newPane = false
    const current: Poll = {
      id: 0,
      asked: [],
      ask: () => {
        clearTimeout(timer)
        if (document.hidden) return
        withHistory = count % HISTORY_EVERY === 0 || newPane
        count += 1
        current.id = ++lastId.current
        current.asked = [...openNow.current]
        window.amber.getTasks?.(current.id, [...openNow.current], withHistory)
        timer = setTimeout(current.ask, NO_ANSWER_MS)
      },
      answered: (next) => {
        clearTimeout(timer)
        current.id = 0
        timer = setTimeout(current.ask, EVERY_MS)
        setRefused(next === null)
        setReport((before) => next && keepHistory(before, next))
        const names = next?.panes.map((pane) => pane.name) ?? []
        if (withHistory) known = new Set(names)
        newPane = names.some((name) => !known.has(name))
      },
    }
    const onVisibility = (): void => { if (!document.hidden) current.ask() }
    document.addEventListener('visibilitychange', onVisibility)
    poll.current = current
    current.ask()
    return () => {
      clearTimeout(timer)
      document.removeEventListener('visibilitychange', onVisibility)
      poll.current = null
      setReport(null)
      setRefused(false)
    }
  }, [active])

  const openKey = open.join('\0')
  useEffect(() => {
    const current = poll.current
    if (current && openNow.current.some((name) => !current.asked.includes(name))) current.ask()
  }, [openKey])

  useEffect(() => {
    if (connected) return
    for (const finish of [...actions.current.values()]) {
      finish({ reached: 0, error: 'The connection to Amber was lost. Check whether it worked.' })
    }
  }, [connected])

  const act = useCallback((request: TaskRequest): Promise<TaskAnswer> => new Promise((resolve) => {
    if (!connectedNow.current) {
      resolve({ reached: 0, error: "Amber isn't connected right now. Nothing was done." })
      return
    }
    const id = ++lastId.current
    const finish = (answer: TaskAnswer): void => {
      clearTimeout(timer)
      actions.current.delete(id)
      resolve(answer)
      // Show at once what became of it.
      poll.current?.ask()
    }
    const timer = setTimeout(() => finish({ reached: 0, error: "Amber didn't answer. Check whether it worked." }), ACTION_MS)
    actions.current.set(id, finish)
    window.amber.taskAction?.(id, request)
  }), [])

  const onEvent = useCallback((msg: ControlMsg): boolean => {
    if (msg.kind === 'Tasks') {
      if (msg.request_id === poll.current?.id) poll.current.answered(msg.report)
      return true
    }
    if (msg.kind === 'TaskActionDone') {
      actions.current.get(msg.request_id)?.({ reached: msg.reached, error: msg.error })
      return true
    }
    return false
  }, [])

  return { report, missing: wanted && connected && (!supported || refused), act, onEvent }
}
