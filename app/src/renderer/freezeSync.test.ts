import { describe, expect, it } from 'vitest'
import { planFreezeRepair, pruneFrozenMap, tabSessionNames } from './freezeSync'

const agent = (name: string, run_state: string | null, alive = true) => ({
  name, kind: 'pi', alive, run_state,
})

describe('pruneFrozenMap', () => {
  it('drops names the daemon no longer lists', () => {
    expect(pruneFrozenMap({ a: {}, b: { note: 'x' } }, ['b'], 1)).toEqual({ b: { note: 'x' } })
  })

  it('does not wipe every freeze when the session list is empty', () => {
    const frozen = { a: {}, b: {} }
    expect(pruneFrozenMap(frozen, [], 0)).toBe(frozen)
  })
})

describe('planFreezeRepair', () => {
  it('re-suspends a sidecar-frozen agent that came back running', () => {
    const plan = planFreezeRepair({
      frozen: { a: {} },
      sessions: [agent('a', 'claude')],
      suspended: new Set(),
      resumePending: new Set(),
    })
    expect(plan.suspend).toEqual(['a'])
    expect(plan.addFrozen).toEqual([])
  })

  it('adds a sidecar freeze for a daemon manual suspend and ignores pressure parks', () => {
    const plan = planFreezeRepair({
      frozen: {},
      sessions: [
        agent('manual', 'suspended'),
        agent('pressure', 'resource-suspended'),
        agent('memory', 'memory-suspended'),
        agent('shellish', 'claude'),
      ],
      suspended: new Set(),
      resumePending: new Set(),
    })
    expect(plan.addFrozen).toEqual(['manual'])
    expect(plan.suspend).toEqual([])
  })

  it('does not snap a freeze back on while unfreeze is still in flight', () => {
    const pending = planFreezeRepair({
      frozen: {},
      sessions: [agent('a', 'suspended')],
      suspended: new Set(),
      resumePending: new Set(['a']),
    })
    expect(pending.addFrozen).toEqual([])
    expect(pending.clearResumePending).toEqual([])
    const done = planFreezeRepair({
      frozen: {},
      sessions: [agent('a', 'claude')],
      suspended: new Set(),
      resumePending: new Set(['a']),
    })
    expect(done.clearResumePending).toEqual(['a'])
    expect(done.suspend).toEqual([])
  })

  it('leaves shells and dead sessions alone', () => {
    const plan = planFreezeRepair({
      frozen: { sh: {}, dead: {} },
      sessions: [
        { name: 'sh', kind: 'shell', alive: true, run_state: null },
        agent('dead', 'claude', false),
      ],
      suspended: new Set(),
      resumePending: new Set(),
    })
    expect(plan).toEqual({ suspend: [], addFrozen: [], clearResumePending: [] })
  })
})

describe('tabSessionNames', () => {
  it('keeps daemon sessions and skips editors and browsers', () => {
    expect(tabSessionNames([
      { name: 'amber-1-1-0-a', kind: 'shell' },
      { name: 'amber-1-1-1-b', kind: 'pi' },
      { name: 'editor-1-1-2-c', kind: 'editor' },
      { name: 'browser-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', kind: 'browser' },
    ])).toEqual(['amber-1-1-0-a', 'amber-1-1-1-b'])
  })
})
