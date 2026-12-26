import { Component, type ReactNode } from "react"
import i18n from "../../i18n"
import { Button } from "../controls/Button"

/// Renders children; a render error swaps in a visible error card instead of
/// unmounting the whole tree (React's default → blank/dark window).
/// `key` on the boundary resets it after a recovery (route change, save).
export class ErrorBoundary extends Component<
  { children: ReactNode; onReset?: () => void },
  { error: Error | null }
> {
  state = { error: null as Error | null }

  static getDerivedStateFromError(error: Error) {
    return { error }
  }

  private reset = () => {
    this.setState({ error: null })
    this.props.onReset?.()
  }

  render() {
    if (this.state.error === null) return this.props.children
    const err = this.state.error
    // Class component (no hooks) → the global i18n instance.
    const t = i18n.t
    return (
      <div role="alert" className="mx-auto my-10 max-w-xl border border-danger-border bg-danger-soft p-4">
        <div className="text-sm font-semibold text-danger">{t("common.renderError")}</div>
        <pre className="mt-2 overflow-auto whitespace-pre-wrap font-mono text-xs text-muted">
          {err.message || String(err)}
        </pre>
        <Button variant="ghost" size="sm" className="mt-3 text-accent" onClick={this.reset}>
          {t("common.retry")}
        </Button>
      </div>
    )
  }
}
