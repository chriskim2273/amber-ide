import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { ClosedHistory } from './ClosedHistory'

describe('ClosedHistory', () => {
  it('says what reopen restores for a shell, an agent, and an editor', () => {
    const html = renderToStaticMarkup(createElement(ClosedHistory, {
      sessions: [
        { id: 'shell1', closed_at: 10, name: 'amber-1-1-0-a', cwd: '/proj', kind: 'shell', resumable: false },
        { id: 'agent1', closed_at: 11, name: 'amber-1-1-1-b', cwd: '/notes', kind: 'pi', title: 'Notes', resumable: true },
        { id: 'fresh1', closed_at: 12, name: 'amber-1-1-2-c', cwd: '/fresh', kind: 'claude', resumable: false },
      ],
      editors: [{ id: 'edit1', closedAt: 1_700_000_000_000, path: '/notes/readme.md', title: 'Readme' }],
      loading: false,
      error: null,
      onClose: () => {},
      onReopenSession: () => {},
      onForgetSession: () => {},
      onReopenEditor: () => {},
      onForgetEditor: () => {},
    }))
    expect(html).toContain('aria-label="Closed panes"')
    expect(html).toContain('Notes')
    expect(html).toContain('/proj')
    expect(html).toContain('Readme')
    expect(html).toContain('Opens a new shell in the same folder. The previous process and its scrollback stay closed.')
    expect(html).toContain('Resumes the recorded conversation when the agent still has it. Scrollback stays closed.')
    expect(html).toContain('Starts a fresh conversation in the same folder. Scrollback stays closed.')
    expect(html).toContain('Opens the file from disk. Unsaved draft text stays closed.')
    expect(html).toContain('Reopen')
    expect(html).toContain('Forget')
    expect(html).toContain('aria-label="close"')
  })
})
