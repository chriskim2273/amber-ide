import { Children, useEffect, useState, type ReactNode } from 'react'
import { resourcePressureMessage, shouldResumeParkedPane, type ResourcePressure } from './store'

// The caller orders conditions by priority. Keep the live pane layout
// independent of both the number of conditions and the details disclosure.
export function StatusBanners({ children }: { children: ReactNode }): JSX.Element {
  const messages = Children.toArray(children)
  const [expanded, setExpanded] = useState(false)
  useEffect(() => { if (!messages.length) setExpanded(false) }, [messages.length])
  return <div className={'banner-host' + (expanded ? ' expanded' : '')}>
    {messages.length > 0 && <div className="banner-primary">
      {messages[0]}
      <button className="banner-details" aria-expanded={expanded}
        aria-label={expanded ? 'Collapse status' : 'Show status details, ' + messages.length + ' messages'}
        onClick={() => setExpanded(value => !value)}>
        {expanded ? 'Less' : messages.length > 1 ? '+' + (messages.length - 1) : 'More'}
      </button>
    </div>}
    {expanded && messages.slice(1)}
  </div>
}

export function ResourcePressureBanner({ pressure }: { pressure: ResourcePressure }): JSX.Element {
  return (
    <div className="banner memory-banner critical" role="alert">
      <span className="dot" />
      <span className="banner-msg">{resourcePressureMessage(pressure)}</span>
    </div>
  )
}

export function ParkedOverlay(
  { text, active, onResume }: { text: string; active: boolean; onResume: () => void },
): JSX.Element {
  return (
    <div className="memory-parked-overlay" role="status" tabIndex={0}
      aria-label={`${text}; focus to resume`}>
      <span>{text}</span>
      <button type="button" onClick={(e) => {
        if (shouldResumeParkedPane(active, e.isTrusted)) onResume()
      }}>Resume</button>
    </div>
  )
}
