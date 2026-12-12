import { useState } from 'react'

export function validHostFolder(value: string): boolean {
  return value.startsWith('/') && !/[\0\n\r]/.test(value)
}

export function HostFolder({ value, folders, onChange }: {
  value: string; folders: string[]; onChange: (value: string) => void
}): JSX.Element {
  const invalid = !validHostFolder(value)
  return <label className="host-folder">
    Working directory on {window.amber.machineName}
    <input list="host-folders" autoComplete="off" spellCheck={false} autoCapitalize="none"
      value={value} onChange={(event) => onChange(event.target.value)} aria-invalid={invalid} />
    <datalist id="host-folders">{[...new Set([window.amber.homeDir, ...folders])].map((folder) =>
      <option key={folder} value={folder} />)}</datalist>
    {invalid && <span role="alert">Enter an absolute folder path starting with /.</span>}
  </label>
}

export function FolderDialog({ current, folders, onSave, onClose }: {
  current: string; folders: string[]; onSave: (path: string) => void; onClose: () => void
}): JSX.Element {
  const [draft, setDraft] = useState(current)
  return <div className="help-overlay" onClick={onClose}>
    <form role="dialog" aria-modal="true" aria-label="Choose host folder" className="help-card dialog-card"
      onClick={(event) => event.stopPropagation()} onSubmit={(event) => {
        event.preventDefault()
        if (validHostFolder(draft)) { onSave(draft); onClose() }
      }}>
      <div className="dialog-body">
        <HostFolder value={draft} onChange={setDraft} folders={folders} />
        <div className="dialog-actions">
          <button type="button" className="btn" onClick={() => setDraft(window.amber.homeDir)}>Home</button>
          <button type="button" className="btn" data-dismiss onClick={onClose}>Cancel</button>
          <button type="submit" className="btn btn-accent" disabled={!validHostFolder(draft)}>Use folder</button>
        </div>
      </div>
    </form>
  </div>
}
