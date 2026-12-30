import React from 'react';
import { toast } from 'sonner';
import { X } from 'lucide-react';
import { StatusBanner } from '../components/ui/StatusBanner';
import type { EnqueueToastOptions, ToastVariant } from '../hooks/useToastQueue';
import { DEFAULT_TOAST_DURATION_MS } from '../hooks/useToastQueue';

export type { EnqueueToastOptions, ToastVariant };

const TOAST_STYLES: Record<ToastVariant, { container: string; closeBtn: string }> = {
  info: {
    container: 'bg-blue-600 text-white border border-blue-500/40',
    closeBtn: 'text-blue-100 hover:text-white focus-visible:ring-white',
  },
  success: {
    container: 'bg-emerald-700 text-white border border-emerald-600/40',
    closeBtn: 'text-emerald-100 hover:text-white focus-visible:ring-white',
  },
  warning: {
    container: 'bg-amber-600 text-white border border-amber-500/40',
    closeBtn: 'text-amber-100 hover:text-white focus-visible:ring-white',
  },
  error: {
    container: 'bg-rose-700 text-white border border-rose-600/40',
    closeBtn: 'text-rose-100 hover:text-white focus-visible:ring-white',
  },
};

function resolveSonnerDuration(variant: ToastVariant, durationMs?: number | null): number {
  if (durationMs === undefined) {
    const def = DEFAULT_TOAST_DURATION_MS[variant];
    return def === null ? Number.POSITIVE_INFINITY : def;
  }
  if (durationMs === null || durationMs <= 0) {
    return Number.POSITIVE_INFINITY;
  }
  return durationMs;
}

/**
 * Standardized non-blocking notification helper backed by Sonner.
 * Uses WCAG-compliant assertive (`role="alert"`) for errors and polite (`role="status"`)
 * for info/success/warning, with variant timing defaults (4s/4s/6s/manual).
 */
export function notifyToast(message: string, options: EnqueueToastOptions = {}): string {
  const variant: ToastVariant = options.variant ?? 'info';
  const duration = resolveSonnerDuration(variant, options.durationMs);
  const urgency = variant === 'error' ? 'assertive' : 'polite';
  const styles = TOAST_STYLES[variant];

  const id = toast.custom(
    (toastId) =>
      React.createElement(
        StatusBanner,
        {
          urgency,
          className: `w-80 sm:w-96 max-w-[calc(100vw-2rem)] px-3.5 py-2.5 rounded-lg shadow-lg flex items-start justify-between gap-2 text-xs font-medium pointer-events-auto ${styles.container}`,
        },
        React.createElement(
          'span',
          { className: 'min-w-0 flex-1 whitespace-pre-line break-words leading-snug' },
          message
        ),
        React.createElement(
          'button',
          {
            type: 'button',
            'aria-label': 'Dismiss notification',
            title: 'Dismiss',
            onClick: () => toast.dismiss(toastId),
            className: `shrink-0 rounded p-0.5 transition-colors cursor-pointer select-none focus-visible:outline-none focus-visible:ring-2 ${styles.closeBtn}`,
          },
          React.createElement(X, { className: 'w-4 h-4', 'aria-hidden': 'true' })
        )
      ),
    {
      id: options.id,
      duration,
    }
  );

  return String(id);
}

export function dismissToastById(id?: string): void {
  toast.dismiss(id);
}
