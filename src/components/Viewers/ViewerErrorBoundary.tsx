import React from 'react';
import { TriangleExclamationPoint, RefreshCw } from 'lucide-react';

interface ViewerErrorBoundaryProps {
  viewerName: string;
  resetKey?: string | number;
  onRetry?: () => void;
  onClose: () => void;
  children: React.ReactNode;
}

interface ViewerErrorBoundaryState {
  hasError: boolean;
  errorMessage: string | null;
}

export class ViewerErrorBoundary extends React.Component<
  ViewerErrorBoundaryProps,
  ViewerErrorBoundaryState
> {
  constructor(props: ViewerErrorBoundaryProps) {
    super(props);
    this.state = { hasError: false, errorMessage: null };
  }

  static getDerivedStateFromError(error: unknown): ViewerErrorBoundaryState {
    const message =
      error instanceof Error && error.message
        ? error.message
        : 'The viewer module failed to load.';
    return { hasError: true, errorMessage: message };
  }

  componentDidUpdate(prevProps: ViewerErrorBoundaryProps) {
    if (this.state.hasError && prevProps.resetKey !== this.props.resetKey) {
      this.setState({ hasError: false, errorMessage: null });
    }
  }

  componentDidCatch(error: unknown) {
    console.error(`Failed to load ${this.props.viewerName}:`, error);
  }

  handleRetry = () => {
    this.setState({ hasError: false, errorMessage: null });
    this.props.onRetry?.();
  };

  render() {
    if (this.state.hasError) {
      return (
        <div
          role="alert"
          className="flex-1 flex items-center justify-center p-6 bg-gray-50"
        >
          <div className="max-w-md w-full bg-white border border-red-200 rounded-xl shadow-sm p-6 text-center space-y-4">
            <div className="mx-auto w-10 h-10 rounded-full bg-red-50 flex items-center justify-center">
              <TriangleExclamationPoint className="w-5 h-5 text-red-600" />
            </div>
            <div className="space-y-1">
              <h2 className="text-sm font-semibold text-gray-900">
                Could not load {this.props.viewerName}
              </h2>
              <p className="text-xs text-gray-500">
                {this.state.errorMessage || 'A chunk load error occurred. Try reloading the viewer.'}
              </p>
            </div>
            <div className="flex items-center justify-center gap-2">
              <button
                type="button"
                onClick={this.handleRetry}
                className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-white bg-blue-600 hover:bg-blue-700 rounded-lg transition-colors"
              >
                <RefreshCw className="w-3.5 h-3.5" />
                Retry
              </button>
              <button
                type="button"
                onClick={this.props.onClose}
                className="px-3 py-1.5 text-xs font-medium text-gray-700 bg-gray-100 hover:bg-gray-200 rounded-lg transition-colors"
              >
                Return to Explorer
              </button>
            </div>
          </div>
        </div>
      );
    }

    return this.props.children;
  }
}
