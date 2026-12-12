import { Component, type ReactNode } from 'react'

/** A failed optional panel must never unmount the terminal layers. */
export class PanelBoundary extends Component<{ children: ReactNode; onDismiss: () => void }, { failed: boolean }> {
  override state = { failed: false }
  static getDerivedStateFromError(): { failed: true } { return { failed: true } }
  override render(): ReactNode {
    if (!this.state.failed) return this.props.children
    return <div className="help-overlay">
      <div className="help-card dialog-card" role="dialog" aria-modal="true" aria-label="Panel unavailable">
        <p role="alert">This panel could not open. Your sessions are still available.</p>
        <button data-dismiss className="btn" onClick={() => {
          this.props.onDismiss()
          this.setState({ failed: false })
        }}>Return to workspace</button>
      </div>
    </div>
  }
}
