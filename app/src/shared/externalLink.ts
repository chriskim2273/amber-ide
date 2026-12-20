// A link the app hands to the OS default browser. http/https only: `file:`,
// `javascript:` and custom schemes must never reach `shell.openExternal`, which
// would launch whatever handler the OS has registered for them.
export function externalHttpUrl(raw: string): string | null {
  try {
    const url = new URL(raw)
    return url.protocol === 'http:' || url.protocol === 'https:' ? url.href : null
  } catch {
    return null
  }
}
