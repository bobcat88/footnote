import { Component } from "react";

export class ErrorBoundary extends Component {
  constructor(props) {
    super(props);
    this.state = { error: null, attempt: 0 };
    this.retry = this.retry.bind(this);
  }

  static getDerivedStateFromError(error) {
    return { error };
  }

  componentDidCatch(error, info) {
    console.error("Launcher render error:", error, info?.componentStack ?? "");
  }

  retry() {
    this.setState((s) => ({ error: null, attempt: s.attempt + 1 }));
    this.props.onRetry?.();
  }

  render() {
    if (this.state.error) {
      const detail = this.state.error?.message || String(this.state.error);
      return (
        <div className="body" role="alert">
          <div className="msg">
            <h2>Something went wrong</h2>
            <p className="mono">{detail}</p>
            <div className="actions">
              <button type="button" className="btn primary" onClick={this.retry}>
                Retry
              </button>
            </div>
          </div>
        </div>
      );
    }
    return <div key={this.state.attempt} style={{ display: "contents" }}>{this.props.children}</div>;
  }
}

export default ErrorBoundary;
