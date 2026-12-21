/** Daemon-reported KiB as chrome text. The per-session value's source is not
 *  identified on this connection (cgroup charge on delegated hosts,
 *  process-tree RSS elsewhere), so callers must not label it "resident".
 *  The store drops memory events that format to the same string, so this
 *  function is the only rounding the header and the pressure banner use. */
export function memoryLabel(rssKb: number): string {
  const mb = rssKb / 1024
  return mb < 1024 ? `${Math.round(mb)} MB` : `${(mb / 1024).toFixed(1)} GB`
}
