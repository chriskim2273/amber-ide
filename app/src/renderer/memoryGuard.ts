// What the app says when the daemon protects the machine's memory: a pane was
// paused, or a job, an agent or an app outside Amber was the cause.
import {
  FEATURE_MEMORY_GUARD, hasDaemonCapability, type JobInfo, type MemoryGuardEvent, type PauseInfo, type SessionInfo,
} from '../shared/proto'
import { isAgentKind } from './store'

const GB_IN_KB = 1024 * 1024

/** One decimal, none when whole. Small sizes in MB, as "0 GB" says nothing. */
export function formatGb(kb: number): string {
  if (kb < GB_IN_KB / 10) return `${Math.round(kb / 1024)} MB`
  return `${Number((kb / GB_IN_KB).toFixed(1))} GB`
}

export const PAUSE_TITLE = 'Paused: the machine is almost out of memory'

function biggestJob(job: JobInfo | null | undefined): string | null {
  return job ? `Biggest job: ${job.label}, ${formatGb(job.rss_kb)}` : null
}

export function pauseText(info: PauseInfo): { title: string; detail: string; job: string | null } {
  const seconds = Math.max(1, Math.round(info.over_ms / 1000))
  const grew = info.grew_kb > 0
    ? `grew ${formatGb(info.grew_kb)} in ${seconds} second${seconds === 1 ? '' : 's'} and `
    : ''
  return {
    title: PAUSE_TITLE,
    detail: `This pane ${grew}holds ${formatGb(info.current_kb)}.`,
    job: biggestJob(info.biggest),
  }
}

function stoppedJob(job: JobInfo | null): string {
  if (!job || job.rss_kb === 0) return 'Amber stopped a job.'
  const which = job.certain ? `: ${job.label}` : `, likely ${job.label}`
  return `Amber stopped a job${which}, about ${formatGb(job.rss_kb)}.`
}

export interface NoticeText {
  title: string
  body: string
  /** The higher limit to offer, in MiB. */
  raiseToMb: number | null
}

type RunState = string | null | undefined

/** The notice for an event, or null when the pane itself already shows it. */
export function noticeText(event: MemoryGuardEvent, kind: string, runState?: RunState): NoticeText | null {
  const raiseToMb = event.suggested_limit_kb > 0 ? Math.round(event.suggested_limit_kb / 1024) : null
  switch (event.kind) {
    case 'job-killed': {
      const cause = event.limit_kb > 0
        ? `This pane reached its ${formatGb(event.limit_kb)} limit.`
        : 'The machine ran out of memory.'
      const survivor = isAgentKind(kind) && runState !== 'shell-fallback' ? 'agent' : 'shell'
      return { title: stoppedJob(event.job), body: `${cause} The ${survivor} is still running.`, raiseToMb }
    }
    case 'agent-killed':
      return {
        title: "This pane's agent ran out of memory.",
        body: 'Amber is reopening the same conversation.',
        raiseToMb,
      }
    case 'agent-parked':
      return {
        title: 'This agent ran out of memory twice in 10 minutes, so Amber put it to sleep.',
        body: 'Open the pane to try again.',
        raiseToMb,
      }
    case 'outside-pressure':
      return {
        title: 'The machine is low on memory, and the cause is outside Amber.',
        body: event.job ? `Largest app: ${event.job.label}, ${formatGb(event.job.rss_kb)}.` : '',
        raiseToMb: null,
      }
    case 'paused':
    case 'resumed':
    case 'limit-unavailable':
      return null
  }
}

/** The desktop notification for an event, or null when it can wait. */
export function guardNotification(event: MemoryGuardEvent, kind: string, runState?: RunState): { title: string; body: string } | null {
  if (event.kind === 'paused') return { title: PAUSE_TITLE, body: biggestJob(event.job) ?? 'Open the pane to continue it.' }
  if (event.kind !== 'job-killed' && event.kind !== 'agent-parked') return null
  const text = noticeText(event, kind, runState)
  return text && { title: text.title, body: text.body }
}

export type GuardNotices = Readonly<Record<string, MemoryGuardEvent>>

const isParked = (session: SessionInfo | undefined): boolean =>
  session?.run_state === 'resource-suspended' || session?.run_state === 'memory-suspended'

/** Drop notices whose pane is gone, or whose agent was opened again. */
export function pruneNotices(
  notices: GuardNotices, before: readonly SessionInfo[], now: readonly SessionInfo[],
): GuardNotices {
  const find = (sessions: readonly SessionInfo[], name: string): SessionInfo | undefined =>
    sessions.find((session) => session.name === name)
  const kept = Object.entries(notices).filter(([name, event]) => {
    const session = find(now, name)
    if (!session) return false
    return event.kind !== 'agent-parked' || isParked(session) || !isParked(find(before, name))
  })
  return kept.length === Object.keys(notices).length ? notices : Object.fromEntries(kept)
}

/** Whether the daemon limits the memory of panes. */
export function hasPaneLimits(features: readonly string[], sessions: readonly SessionInfo[]): boolean {
  return hasDaemonCapability(features, FEATURE_MEMORY_GUARD) || sessions.some((session) => !!session.memory_limit_kb)
}

export interface LimitRequest {
  name: string
  /** MiB, or null for the default. */
  mb: number | null
}

/** What became of a requested limit. The listing is what counts. */
export function limitAnswer(request: LimitRequest, sessions: readonly SessionInfo[]): 'waiting' | 'done' | 'gone' {
  const session = sessions.find((candidate) => candidate.name === request.name)
  if (!session) return 'gone'
  const custom = session.memory_limit_custom ?? false
  if (request.mb === null) return custom ? 'waiting' : 'done'
  return custom && session.memory_limit_kb === request.mb * 1024 ? 'done' : 'waiting'
}
