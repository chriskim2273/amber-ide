import { describe, expect, it } from 'vitest'
import { externalHttpUrl } from './externalLink'

describe('externalHttpUrl', () => {
  it('passes http and https urls through, normalized', () => {
    expect(externalHttpUrl('https://example.com/a?b=1#c')).toBe('https://example.com/a?b=1#c')
    expect(externalHttpUrl('http://localhost:3000')).toBe('http://localhost:3000/')
  })

  it('rejects every other scheme', () => {
    for (const url of ['file:///etc/passwd', 'javascript:alert(1)', 'about:blank', 'data:text/html,x', 'vscode://x', 'mailto:a@b.c']) {
      expect(externalHttpUrl(url)).toBeNull()
    }
  })

  it('rejects malformed and empty input', () => {
    expect(externalHttpUrl('')).toBeNull()
    expect(externalHttpUrl('not a url')).toBeNull()
    expect(externalHttpUrl('//example.com')).toBeNull()
  })
})
