import { describe, it, expect } from 'vitest'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { resolveSocketPath } from './socketPath'

describe('resolveSocketPath', () => {
  it('lets AMBER_SOCKET override every derivation', () => {
    // SSH remote windows point a client at a tunnel's local end, and an
    // isolated verification run steers the app off the real daemon with this.
    expect(resolveSocketPath(
      { AMBER_SOCKET: '/tmp/w/remote.sock', XDG_RUNTIME_DIR: '/run/user/1000' },
      'linux',
    ))
      .toBe('/tmp/w/remote.sock')
  })
  it('ignores an EMPTY AMBER_SOCKET rather than returning nothing', () => {
    expect(resolveSocketPath({ AMBER_SOCKET: '', XDG_RUNTIME_DIR: '/run/user/1000' }, 'linux'))
      .toBe('/run/user/1000/amber-ide/amberd.sock')
  })
  it('prefers XDG_RUNTIME_DIR', () => {
    expect(resolveSocketPath({ XDG_RUNTIME_DIR: '/run/user/1000' }, 'linux'))
      .toBe('/run/user/1000/amber-ide/amberd.sock')
  })
  it('falls back to XDG_STATE_HOME when runtime dir is empty', () => {
    expect(resolveSocketPath({ XDG_RUNTIME_DIR: '', XDG_STATE_HOME: '/x/state' }, 'linux'))
      .toBe('/x/state/amber-ide/amberd.sock')
  })
  it('falls back to HOME/.local/state when neither set', () => {
    expect(resolveSocketPath({ HOME: '/home/u' }, 'linux'))
      .toBe('/home/u/.local/state/amber-ide/amberd.sock')
  })

  it('finds the login session daemon when XDG_RUNTIME_DIR is missing', () => {
    // SSH and agent shells often drop the variable. Same rule as Rust's `login_socket`.
    const dir = mkdtempSync(join(tmpdir(), 'amber-socket-'))
    try {
      const account = { home: join(dir, 'home'), runtimeDir: join(dir, 'run') }
      const own = join(account.home, '.local/state/amber-ide/amberd.sock')
      const live = join(account.runtimeDir, 'amber-ide/amberd.sock')
      expect(resolveSocketPath({ HOME: account.home }, 'linux', account)).toBe(own)
      mkdirSync(join(account.runtimeDir, 'amber-ide'), { recursive: true })
      writeFileSync(live, '')
      expect(resolveSocketPath({ HOME: account.home }, 'linux', account)).toBe(live)
      expect(resolveSocketPath({ HOME: account.home }, 'darwin', account)).toBe(own)
      // A run that was sent elsewhere must never reach the user's daemon.
      expect(resolveSocketPath({ HOME: '/fake' }, 'linux', account)).toBe('/fake/.local/state/amber-ide/amberd.sock')
      expect(resolveSocketPath({ HOME: account.home, XDG_STATE_HOME: '/x' }, 'linux', account)).toBe('/x/amber-ide/amberd.sock')
      expect(resolveSocketPath({ HOME: account.home }, 'linux', null)).toBe(own)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  it('uses the exact Windows pipe endpoint accepted by the daemon', () => {
    // The DACL and first-instance ownership isolate this pipe; adding a
    // username suffix would no longer byte-match Rust's endpoint.
    expect(resolveSocketPath({ USERNAME: 'alice' }, 'win32')).toBe('\\\\.\\pipe\\amber-ide')
  })
})
