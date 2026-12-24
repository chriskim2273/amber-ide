import { describe, expect, it } from 'vitest'
import { act, createElement, useState } from 'react'
import { backLevels, createBackLevels, useBackLevel, type BackLevels } from './backLevels'
import { FakeHistory, withFakeDom } from './mountedTestDom'

const settled = (): Promise<void> => new Promise((resolve) => { setTimeout(resolve, 5) })

async function lab(body: (levels: BackLevels, history: FakeHistory, log: string[]) => Promise<void>): Promise<void> {
  await withFakeDom(async () => {
    const history = new FakeHistory(window as never)
    Object.assign(window, { history })
    history.pushState({ amberZoom: true })
    await body(createBackLevels(window), history, [])
  })
}

describe('back levels', () => {
  it('closes one level for each press, the top one first', async () => {
    await lab(async (levels, history, log) => {
      levels.open(() => log.push('window'))
      levels.open(() => log.push('sheet'))
      levels.open(() => log.push('question'))
      await settled()
      // What lies below stays readable from every level.
      expect(history.state).toEqual({ amberZoom: true, amberPocketSheet: 3 })
      for (const expected of [['question'], ['question', 'sheet'], ['question', 'sheet', 'window']]) {
        history.back()
        await settled()
        expect(log).toEqual(expected)
      }
      expect(history.state).toEqual({ amberZoom: true })
    })
  })

  it('takes a level back that was closed on the screen', async () => {
    await lab(async (levels, history, log) => {
      levels.open(() => log.push('window'))
      const close = levels.open(() => log.push('sheet'))
      await settled()
      close()
      close()
      await settled()
      expect(history.at).toBe(2)
      expect(log).toEqual([])
      history.back()
      await settled()
      expect(log).toEqual(['window'])
    })
  })

  it('leaves the history alone when one level replaces another', async () => {
    await lab(async (levels, history, log) => {
      const close = levels.open(() => log.push('sheet'))
      await settled()
      const before = history.entries
      close()
      levels.open(() => log.push('question'))
      await settled()
      expect(history.entries).toBe(before)
      history.back()
      await settled()
      expect(log).toEqual(['question'])
    })
  })

  it('opens a level again while the last one is still going', async () => {
    await lab(async (levels, history, log) => {
      levels.open(() => log.push('window'))
      const close = levels.open(() => log.push('sheet'))
      await settled()
      close()
      await Promise.resolve()
      levels.open(() => log.push('next'))
      await settled()
      expect(history.state).toMatchObject({ amberPocketSheet: 2 })
      expect(history.entries).toHaveLength(4)
      history.back()
      await settled()
      expect(log).toEqual(['next'])
    })
  })

  it('still closes the first level after the page was reloaded inside one', async () => {
    await lab(async (_levels, history, log) => {
      history.pushState({ amberPocketSheet: 1 })
      const levels = createBackLevels(window)
      levels.open(() => log.push('window'))
      await settled()
      history.back()
      await settled()
      expect(log).toEqual(['window'])
    })
  })

  it('still works after the forward gesture', async () => {
    await lab(async (levels, history, log) => {
      levels.open(() => log.push('window'))
      const close = levels.open(() => log.push('first'))
      await settled()
      close()
      await settled()
      // The sheet is gone, so there is nothing to go forward to.
      history.go(1)
      await settled()
      await settled()
      expect(history.state).toMatchObject({ amberPocketSheet: 1 })
      expect(log).toEqual([])

      for (const name of ['second', 'third']) {
        const done = levels.open(() => log.push(name))
        await settled()
        done()
        await settled()
        await settled()
      }
      levels.closeAll(() => log.push('then'))
      await settled()
      expect(log).toEqual(['window', 'then'])
      expect(history.at).toBe(1)
    })
  })

  it('still works after a reload inside the second level', async () => {
    await lab(async (_levels, history, log) => {
      history.pushState({ amberZoom: true })
      history.pushState({ amberZoom: true, amberPocketSheet: 1 })
      history.pushState({ amberZoom: true, amberPocketSheet: 2 })
      const levels = createBackLevels(window)
      history.back()
      await settled()
      await settled()
      // Both sheets are gone, so one gesture leaves both entries.
      expect(history.state).toEqual({ amberZoom: true })
      for (const name of ['first', 'second']) {
        levels.open(() => log.push(name))
        await settled()
        levels.closeAll(() => log.push('then'))
        await settled()
        await settled()
      }
      expect(log).toEqual(['first', 'then', 'second', 'then'])
    })
  })

  it('closes everything and then goes on, also from a level that is just closing', async () => {
    await lab(async (levels, history, log) => {
      levels.open(() => log.push('window'))
      const close = levels.open(() => log.push('sheet'))
      await settled()
      close()
      await Promise.resolve()
      levels.closeAll(() => log.push(`then at ${history.at}`))
      await settled()
      await settled()
      expect(log).toEqual(['window', 'then at 1'])
      levels.closeAll(() => log.push('nothing open'))
      expect(log.at(-1)).toBe('nothing open')
      expect(history.at).toBe(1)
    })
  })

  it('has a way back from a sheet that opens as soon as the last one is closed', async () => {
    await withFakeDom(async ({ container }) => {
      const history = new FakeHistory(window as never)
      Object.assign(window, { history })
      let setSheet: (sheet: string | null) => void = () => {}
      const Phone = (): JSX.Element => {
        const [sheet, set] = useState<string | null>('actions')
        setSheet = set
        useBackLevel(sheet !== null, () => set(null))
        return createElement('p', null, sheet ?? 'nothing')
      }
      const { createRoot } = await import('react-dom/client')
      const root = createRoot(container as unknown as Element)
      const settle = (): Promise<void> => act(async () => { await settled() })
      await act(async () => { root.render(createElement(Phone)) })
      await settle()
      backLevels().closeAll(() => setSheet('limit'))
      await settle()
      expect(container.textContent).toBe('limit')
      expect(history.at).toBe(1)
      history.back()
      await settle()
      expect(container.textContent).toBe('nothing')
      expect(history.at).toBe(0)
      await act(async () => { root.unmount() })
    })
  })
})
