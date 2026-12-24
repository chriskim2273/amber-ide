import { describe, expect, it } from 'vitest'
import type { MemoryGuardEvent, PauseInfo, SessionInfo } from '../shared/proto'
import { FEATURE_MEMORY_GUARD } from '../shared/proto'
import { formatGb, guardNotification, hasPaneLimits, limitAnswer, noticeText, pauseText, pruneNotices } from './memoryGuard'

const GB = 1024 * 1024
const PANE = 'amber-1-1-0-a'

const paused: PauseInfo = {
  since: 1, grew_kb: 6.2 * GB, over_ms: 40_100, current_kb: 7.4 * GB,
  biggest: { label: 'vitest', rss_kb: 5.1 * GB, certain: true }, can_freeze: true, auto_resume: true,
}
const killed: MemoryGuardEvent = {
  kind: 'job-killed', name: PANE, job: { label: 'vitest', rss_kb: 5.1 * GB, certain: true },
  limit_kb: 8 * GB, suggested_limit_kb: 16 * GB, at: 1,
}

describe('memory guard wording', () => {
  it('shows one decimal, and none for whole sizes', () => {
    expect(formatGb(8 * GB)).toBe('8 GB')
    expect(formatGb(5.1 * GB)).toBe('5.1 GB')
    expect(formatGb(7.98 * GB)).toBe('8 GB')
    // "0 GB" would say nothing about a small pane.
    expect(formatGb(20 * 1024)).toBe('20 MB')
  })

  it('says why a pane is paused', () => {
    expect(pauseText(paused)).toEqual({
      title: 'Paused: the machine is almost out of memory',
      detail: 'This pane grew 6.2 GB in 40 seconds and holds 7.4 GB.',
      job: 'Biggest job: vitest, 5.1 GB',
    })
    expect(pauseText({ ...paused, over_ms: 900, biggest: null })).toMatchObject({
      detail: 'This pane grew 6.2 GB in 1 second and holds 7.4 GB.', job: null,
    })
    expect(pauseText({ ...paused, grew_kb: 0 }).detail).toBe('This pane holds 7.4 GB.')
  })

  it('says which job was stopped, and how sure that is', () => {
    expect(noticeText(killed, 'claude')).toEqual({
      title: 'Amber stopped a job: vitest, about 5.1 GB.',
      body: 'This pane reached its 8 GB limit. The agent is still running.',
      raiseToMb: 16 * 1024,
    })
    expect(noticeText({ ...killed, job: { ...killed.job!, certain: false } }, 'shell')).toMatchObject({
      title: 'Amber stopped a job, likely vitest, about 5.1 GB.',
      body: 'This pane reached its 8 GB limit. The shell is still running.',
    })
    expect(noticeText({ ...killed, job: { ...killed.job!, rss_kb: 0 } }, 'claude')?.title).toBe('Amber stopped a job.')
    expect(noticeText({ ...killed, job: null, suggested_limit_kb: 0 }, 'claude')).toMatchObject({
      title: 'Amber stopped a job.', raiseToMb: null,
    })
  })

  it('does not claim an agent is running that gave way to a shell', () => {
    const body = 'This pane reached its 8 GB limit. The shell is still running.'
    expect(noticeText(killed, 'claude', 'shell-fallback')?.body).toBe(body)
    expect(guardNotification(killed, 'claude', 'shell-fallback')?.body).toBe(body)
    expect(noticeText(killed, 'claude', 'claude')?.body).toContain('The agent is')
  })

  it('does not blame the limit of the pane when the whole machine ran out', () => {
    expect(noticeText({ ...killed, limit_kb: 0, suggested_limit_kb: 0 }, 'claude')).toEqual({
      title: 'Amber stopped a job: vitest, about 5.1 GB.',
      body: 'The machine ran out of memory. The agent is still running.',
      raiseToMb: null,
    })
  })

  it('explains what happened to an agent', () => {
    const whole = (kind: MemoryGuardEvent['kind']): string => {
      const text = noticeText({ ...killed, kind, suggested_limit_kb: 0 }, 'claude')!
      return `${text.title} ${text.body}`
    }
    expect(whole('agent-killed')).toBe(
      "This pane's agent ran out of memory. Amber is reopening the same conversation.")
    expect(whole('agent-parked')).toBe(
      'This agent ran out of memory twice in 10 minutes, so Amber put it to sleep. Open the pane to try again.')
  })

  it('names the largest app when the cause is outside Amber', () => {
    const event: MemoryGuardEvent = {
      kind: 'outside-pressure', name: null, job: { label: 'google-chrome', rss_kb: 6.1 * GB, certain: false },
      limit_kb: 0, suggested_limit_kb: 0, at: 1,
    }
    const text = noticeText(event, 'shell')!
    expect(`${text.title} ${text.body}`).toBe(
      'The machine is low on memory, and the cause is outside Amber. Largest app: google-chrome, 6.1 GB.')
    expect(noticeText({ ...event, job: null }, 'shell')).toEqual({
      title: 'The machine is low on memory, and the cause is outside Amber.', body: '', raiseToMb: null,
    })
  })

  it('has no notice for what the pane itself shows', () => {
    for (const kind of ['paused', 'resumed', 'limit-unavailable'] as const) {
      expect(noticeText({ ...killed, kind }, 'claude')).toBeNull()
    }
  })

  it('notifies only about what needs the user', () => {
    expect(guardNotification(killed, 'claude')).toEqual({
      title: 'Amber stopped a job: vitest, about 5.1 GB.',
      body: 'This pane reached its 8 GB limit. The agent is still running.',
    })
    expect(guardNotification({ ...killed, kind: 'paused' }, 'claude')).toEqual({
      title: 'Paused: the machine is almost out of memory',
      body: 'Biggest job: vitest, 5.1 GB',
    })
    expect(guardNotification({ ...killed, kind: 'agent-parked' }, 'claude')?.body).toBe('Open the pane to try again.')
    for (const kind of ['resumed', 'agent-killed', 'outside-pressure', 'limit-unavailable'] as const) {
      expect(guardNotification({ ...killed, kind }, 'claude')).toBeNull()
    }
  })
})

describe('notices over panes', () => {
  const session = (run_state: string): SessionInfo => ({ name: PANE, cwd: '/', kind: 'claude', alive: true, run_state })
  const notices = { [PANE]: { ...killed, kind: 'agent-parked' as const } }

  it('drops the notice of a pane that is gone', () => {
    expect(pruneNotices(notices, [], [])).toEqual({})
  })

  it('keeps "put to sleep" until the agent was opened again', () => {
    const asleep = [session('resource-suspended')]
    const awake = [session('claude')]
    // The listing may still be the one from before it was put to sleep.
    expect(pruneNotices(notices, awake, awake)).toBe(notices)
    expect(pruneNotices(notices, awake, asleep)).toBe(notices)
    expect(pruneNotices(notices, asleep, awake)).toEqual({})
    const job = { [PANE]: killed }
    expect(pruneNotices(job, asleep, awake)).toBe(job)
  })
})

describe('the answer to a new limit', () => {
  const session: SessionInfo = {
    name: PANE, cwd: '/', kind: 'shell', alive: true, memory_limit_kb: 8 * GB, memory_limit_custom: false,
  }

  it('is possible when the daemon says so or a pane has a limit', () => {
    expect(hasPaneLimits([], [])).toBe(false)
    expect(hasPaneLimits([], [{ ...session, memory_limit_kb: 0 }])).toBe(false)
    expect(hasPaneLimits([FEATURE_MEMORY_GUARD], [])).toBe(true)
    // A browser doesn't learn what the daemon can do.
    expect(hasPaneLimits([], [session])).toBe(true)
  })

  it('is there once the listing shows it', () => {
    expect(limitAnswer({ name: PANE, mb: 4096 }, [session])).toBe('waiting')
    const changed = { ...session, memory_limit_kb: 4 * GB, memory_limit_custom: true }
    expect(limitAnswer({ name: PANE, mb: 4096 }, [changed])).toBe('done')
    expect(limitAnswer({ name: PANE, mb: null }, [changed])).toBe('waiting')
    expect(limitAnswer({ name: PANE, mb: null }, [session])).toBe('done')
    expect(limitAnswer({ name: PANE, mb: 4096 }, [])).toBe('gone')
  })
})
