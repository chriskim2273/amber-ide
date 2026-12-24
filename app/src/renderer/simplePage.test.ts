import { readFileSync } from 'node:fs'
import { describe, expect, it } from 'vitest'
import { memoryOf, processTree, programLabel, question, treeSize, type ProcessNode } from './taskManager'
import type { TaskProcess } from '../shared/tasks'

/** The page without a bundler can't import these, so it has its own copies. */
const page = new Function(
  `${readFileSync(new URL('../../../crates/amber/assets/app.js', import.meta.url), 'utf8')}
  return { taskQuestion, taskTree, taskMemory, taskPanes }`,
)() as {
  taskQuestion: (action: string, process: TaskProcess, pane: { title: string; main?: object | undefined }, count: number) => unknown
  taskTree: (processes: TaskProcess[]) => { process: TaskProcess; depth: number; size: number }[]
  taskMemory: (usedKb: number | null | undefined, limitKb: number | null | undefined) => string
  taskPanes: (panes: { name: string; slot: number; cpu?: number }[]) => { name: string }[]
}

const process = (pid: number, parent: number, more: Partial<TaskProcess> = {}): TaskProcess =>
  ({ pid, parent, start_time: pid, name: `p${pid}`, ports: [], memory_kb: 1, paused: false, left_behind: false, ...more })

describe('the simple page', () => {
  it('asks in the words of the app', () => {
    const node = process(5, 1, { name: 'node', script: 'vite.js' })
    const mains = [undefined, { pid: 5, is_agent: true }, { pid: 5, is_agent: false }, { pid: 1, is_agent: true }]
    for (const action of ['interrupt', 'end', 'force-end'] as const) {
      for (const main of mains) {
        for (const count of [1, 3]) {
          for (const it of [node, process(5, 1)]) {
            const pane = { title: '#1 Shop', main }
            expect(page.taskQuestion(action, it, pane, count)).toEqual(question(action, it, pane, count))
          }
        }
      }
    }
  })

  it('puts processes below the one that started them, like the app', () => {
    const flat = (nodes: ProcessNode[], depth = 0): [string, number][] =>
      nodes.flatMap((node) => [[programLabel(node.process), depth] as [string, number], ...flat(node.children, depth + 1)])
    const lists = [
      [process(3, 2), process(1, 0), process(2, 1), process(4, 1), process(9, 8)],
      // Broken data must not hang the page.
      [process(1, 1), process(2, 3), process(3, 2)],
      [],
    ]
    for (const list of lists) {
      const rows = page.taskTree(list)
      expect(rows.map((row) => [row.process.name, row.depth])).toEqual(flat(processTree(list)))
    }
    const rows = page.taskTree(lists[0]!)
    for (const row of rows) expect(row.size).toBe(treeSize(lists[0]!, row.process.pid))
  })

  it('writes sizes like the app', () => {
    for (const [used, limit] of [[139_264, 8_388_608], [2_202_009, 8_388_608], [512, 0], [1_048_000, null]] as const) {
      expect(page.taskMemory(used, limit)).toBe(memoryOf(used, limit || null))
    }
    expect(page.taskMemory(undefined, 8_388_608)).toBe('—')
  })

  it('lists the busiest pane first and what was not measured last', () => {
    const panes = [{ name: 'a', slot: 1 }, { name: 'b', slot: 3, cpu: 0 }, { name: 'c', slot: 2, cpu: 0 }, { name: 'd', slot: 4, cpu: 900 }]
    expect(page.taskPanes(panes).map((pane) => pane.name)).toEqual(['d', 'c', 'b', 'a'])
    expect(panes[0]!.name).toBe('a')
  })
})
