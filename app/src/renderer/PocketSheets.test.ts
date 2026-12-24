import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { PocketNewSessionSheet, PocketSessionSheet } from './PocketSheets'
import type { CommandCenterItem } from './commandCenter'
import type { PauseInfo } from '../shared/proto'

const item: CommandCenterItem = {
  pane: {
    name: 'amber-1-2-0-x', cwd: '/home/u/api', kind: 'claude', alive: true,
    ord: 0, deadCode: null, runState: 'claude', slot: 4,
  },
  ws: 1,
  tab: 2,
  group: 'working',
  stateLabel: 'Claude working',
  unseenActivity: false,
  activitySeq: 0,
  urgency: 0,
}

describe('PocketSessionSheet', () => {
  it('names the session and exposes ordered, explicit actions', () => {
    const html = renderToStaticMarkup(createElement(PocketSessionSheet, {
      item,
      title: 'api-refactor',
      parked: false,
      onOpen: () => {},
      onTogglePark: () => {},
      onCopyCwd: () => {},
      onShowMosaic: () => {},
      onCloseSession: () => {},
      onDismiss: () => {},
    }))
    expect(html).toContain('aria-label="Actions for api-refactor"')
    expect(html.indexOf('Open terminal')).toBeLessThan(html.indexOf('Freeze session'))
    expect(html.indexOf('Freeze session')).toBeLessThan(html.indexOf('Copy working directory'))
    expect(html.indexOf('Copy working directory')).toBeLessThan(html.indexOf('Close session'))
    expect(html).toContain('/home/u/api')
  })

  it('puts what a paused session needs first', () => {
    const sheet = (paused: PauseInfo | undefined): string => renderToStaticMarkup(createElement(PocketSessionSheet, {
      item: { ...item, pane: { ...item.pane, paused } }, title: 'api', parked: false,
      onOpen: () => {}, onTogglePark: () => {}, onCopyCwd: () => {}, onShowMosaic: () => {},
      onCloseSession: () => {}, onDismiss: () => {}, onResolvePause: () => {}, onMemoryLimit: () => {},
    }))
    const info: PauseInfo = {
      since: 1, grew_kb: 1, over_ms: 1, current_kb: 7.4 * 1024 * 1024, can_freeze: true, auto_resume: true,
      biggest: { label: 'vitest', rss_kb: 5.1 * 1024 * 1024, certain: true },
    }
    const html = sheet(info)
    const order = ['<strong>Continue', '<strong>Stop biggest job', '<strong>Freeze<', '<strong>Open terminal'].map((label) => html.indexOf(label))
    expect(order).toEqual([...order].sort((a, b) => a - b))
    expect(order[0]).toBeGreaterThan(0)
    expect(html).toContain('vitest, 5.1 GB')
    // One freeze is enough.
    expect(html).not.toContain('Freeze session')
    expect(html).toContain('Memory limit')
    const shell = sheet({ ...info, biggest: null, can_freeze: false })
    expect(shell).not.toContain('Stop biggest job')
    expect(shell).not.toContain('<strong>Freeze<')
    expect(sheet(undefined)).not.toContain('<strong>Continue')
  })

  it('does not offer freeze to a shell or an agent that already fell back to one', () => {
    const shell = { ...item, pane: { ...item.pane, kind: 'shell', runState: 'claude' } }
    const shellHtml = renderToStaticMarkup(createElement(PocketSessionSheet, {
      item: shell,
      title: 'shell',
      parked: false,
      onOpen: () => {},
      onTogglePark: () => {},
      onCopyCwd: () => {},
      onShowMosaic: () => {},
      onCloseSession: () => {},
      onDismiss: () => {},
    }))
    expect(shellHtml).not.toContain('Freeze session')

    const fallback = { ...item, pane: { ...item.pane, runState: 'shell-fallback' } }
    const html = renderToStaticMarkup(createElement(PocketSessionSheet, {
      item: fallback,
      title: 'api-refactor',
      parked: false,
      onOpen: () => {},
      onTogglePark: () => {},
      onCopyCwd: () => {},
      onShowMosaic: () => {},
      onCloseSession: () => {},
      onDismiss: () => {},
    }))
    expect(html).not.toContain('Freeze session')
    expect(html).not.toContain('Resume session')
  })

  it('offers freeze from agent capability even before run-state telemetry arrives', () => {
    const starting = { ...item, pane: { ...item.pane } }
    delete starting.pane.runState
    const html = renderToStaticMarkup(createElement(PocketSessionSheet, {
      item: starting,
      title: 'api-refactor',
      parked: false,
      onOpen: () => {},
      onTogglePark: () => {},
      onCopyCwd: () => {},
      onShowMosaic: () => {},
      onCloseSession: () => {},
      onDismiss: () => {},
    }))
    expect(html).toContain('Freeze session')
  })

  it('offers resume for a parked agent', () => {
    const html = renderToStaticMarkup(createElement(PocketSessionSheet, {
      item,
      title: 'api-refactor',
      parked: true,
      onOpen: () => {},
      onTogglePark: () => {},
      onCopyCwd: () => {},
      onShowMosaic: () => {},
      onCloseSession: () => {},
      onDismiss: () => {},
    }))
    expect(html).toContain('Resume session')
    expect(html).not.toContain('Freeze session')
  })
})

describe('PocketNewSessionSheet', () => {
  it('lists only daemon-backed mobile kinds and names the destination', () => {
    const html = renderToStaticMarkup(createElement(PocketNewSessionSheet, {
      defaultKind: 'shell',
      cwd: '/home/u/api',
      destination: 'platform / release',
      onChooseCwd: () => {},
      onCreate: () => {},
      onDismiss: () => {},
    }))
    for (const kind of ['Shell', 'Claude', 'Grok', 'Codex', 'OpenCode', 'Hermes', 'Pi']) {
      expect(html).toContain(kind)
    }
    expect(html).not.toContain('Browser')
    expect(html).not.toContain('Editor')
    expect(html).toContain('A persistent terminal session')
    expect(html).toContain('Create Shell')
    expect(html).toContain('platform / release')
    expect(html).toContain('/home/u/api')
  })
})
