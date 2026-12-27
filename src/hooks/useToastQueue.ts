import { useState, useCallback, useRef, useEffect, useMemo } from 'react';
import type { StatusBannerUrgency } from '../components/ui/StatusBanner';

export type ToastVariant = 'info' | 'success' | 'warning' | 'error';

export type ToastPauseReason = 'hover' | 'focus';

export interface ToastItem {
  id: string;
  message: string;
  variant: ToastVariant;
  /** Auto-dismiss duration in ms; null means manual dismiss only. */
  durationMs: number | null;
  urgency: StatusBannerUrgency;
  createdAt: number;
}

export interface EnqueueToastOptions {
  /** Optional stable ID to update/replace an existing toast in-place. */
  id?: string;
  /** Visual and timing category. Defaults to 'info'. */
  variant?: ToastVariant;
  /**
   * Explicit auto-dismiss duration in ms.
   * Pass `null` or `0` for manual-dismiss-only.
   * Omit to use the variant default (info/success: 4000ms, warning: 6000ms, error: manual).
   */
  durationMs?: number | null;
}

export const MAX_VISIBLE_TOASTS = 2;

export const DEFAULT_TOAST_DURATION_MS: Record<ToastVariant, number | null> = {
  info: 4000,
  success: 4000,
  warning: 6000,
  error: null,
};

interface TimerEntry {
  timerId: ReturnType<typeof setTimeout> | null;
  remainingMs: number;
  startedAt: number | null;
  pauseReasons: Set<ToastPauseReason>;
}

function resolveDuration(variant: ToastVariant, durationMs?: number | null): number | null {
  if (durationMs === undefined) {
    return DEFAULT_TOAST_DURATION_MS[variant];
  }
  if (durationMs === null || durationMs <= 0) {
    return null;
  }
  return durationMs;
}

function resolveUrgency(variant: ToastVariant): StatusBannerUrgency {
  return variant === 'error' ? 'assertive' : 'polite';
}

export function useToastQueue() {
  const [queue, setQueue] = useState<ToastItem[]>([]);
  const timersRef = useRef<Map<string, TimerEntry>>(new Map());
  const idCounterRef = useRef<number>(0);

  const clearTimerEntry = useCallback((id: string) => {
    const entry = timersRef.current.get(id);
    if (entry?.timerId != null) {
      clearTimeout(entry.timerId);
    }
    timersRef.current.delete(id);
  }, []);

  const dismissToast = useCallback(
    (id: string) => {
      clearTimerEntry(id);
      setQueue((prev) => prev.filter((item) => item.id !== id));
    },
    [clearTimerEntry]
  );

  const scheduleTimer = useCallback(
    (id: string, durationMs: number) => {
      const existing = timersRef.current.get(id);
      if (existing?.timerId != null) {
        clearTimeout(existing.timerId);
      }

      const pauseReasons = existing ? new Set(existing.pauseReasons) : new Set<ToastPauseReason>();
      const entry: TimerEntry = {
        timerId: null,
        remainingMs: durationMs,
        startedAt: null,
        pauseReasons,
      };

      if (pauseReasons.size === 0) {
        entry.startedAt = Date.now();
        entry.timerId = setTimeout(() => {
          timersRef.current.delete(id);
          setQueue((prev) => prev.filter((item) => item.id !== id));
        }, durationMs);
      }

      timersRef.current.set(id, entry);
    },
    []
  );

  const enqueueToast = useCallback(
    (message: string, options: EnqueueToastOptions = {}): string => {
      const variant: ToastVariant = options.variant ?? 'info';
      const durationMs = resolveDuration(variant, options.durationMs);
      const urgency = resolveUrgency(variant);
      const id = options.id ?? `toast-${++idCounterRef.current}`;

      // If replacing an existing toast with the same ID, clear its previous timer first
      // so the old timeout can never fire and dismiss the updated toast.
      clearTimerEntry(id);

      const nextItem: ToastItem = {
        id,
        message,
        variant,
        durationMs,
        urgency,
        createdAt: Date.now(),
      };

      setQueue((prev) => {
        const existingIndex = prev.findIndex((item) => item.id === id);
        if (existingIndex !== -1) {
          const updated = [...prev];
          updated[existingIndex] = nextItem;
          return updated;
        }
        return [...prev, nextItem];
      });

      return id;
    },
    [clearTimerEntry]
  );

  const clearToasts = useCallback(() => {
    for (const entry of timersRef.current.values()) {
      if (entry.timerId != null) {
        clearTimeout(entry.timerId);
      }
    }
    timersRef.current.clear();
    setQueue([]);
  }, []);

  const pauseToast = useCallback((id: string, reason: ToastPauseReason) => {
    const entry = timersRef.current.get(id);
    if (!entry) return;

    if (!entry.pauseReasons.has(reason)) {
      entry.pauseReasons.add(reason);
    }

    if (entry.timerId != null) {
      clearTimeout(entry.timerId);
      entry.timerId = null;
      if (entry.startedAt != null) {
        const elapsed = Date.now() - entry.startedAt;
        entry.remainingMs = Math.max(0, entry.remainingMs - elapsed);
        entry.startedAt = null;
      }
    }
  }, []);

  const resumeToast = useCallback(
    (id: string, reason: ToastPauseReason) => {
      const entry = timersRef.current.get(id);
      if (!entry) return;

      entry.pauseReasons.delete(reason);
      if (entry.pauseReasons.size > 0 || entry.timerId != null) {
        return;
      }

      if (entry.remainingMs <= 0) {
        timersRef.current.delete(id);
        setQueue((prev) => prev.filter((item) => item.id !== id));
        return;
      }

      entry.startedAt = Date.now();
      entry.timerId = setTimeout(() => {
        timersRef.current.delete(id);
        setQueue((prev) => prev.filter((item) => item.id !== id));
      }, entry.remainingMs);
    },
    []
  );

  const visibleToasts = useMemo(() => queue.slice(0, MAX_VISIBLE_TOASTS), [queue]);
  const queuedCount = Math.max(0, queue.length - MAX_VISIBLE_TOASTS);

  // Start timers only for currently visible toasts that have an auto-dismiss duration
  // and don't already have an active/paused timer entry.
  useEffect(() => {
    const visibleIds = new Set(visibleToasts.map((t) => t.id));

    // Clean up any stale timers for toasts no longer in the visible slice
    for (const id of Array.from(timersRef.current.keys())) {
      if (!visibleIds.has(id)) {
        clearTimerEntry(id);
      }
    }

    for (const toast of visibleToasts) {
      if (toast.durationMs != null && !timersRef.current.has(toast.id)) {
        scheduleTimer(toast.id, toast.durationMs);
      }
    }
  }, [visibleToasts, clearTimerEntry, scheduleTimer]);

  // Clear all timers on unmount
  useEffect(() => {
    const timers = timersRef.current;
    return () => {
      for (const entry of timers.values()) {
        if (entry.timerId != null) {
          clearTimeout(entry.timerId);
        }
      }
      timers.clear();
    };
  }, []);

  return {
    visibleToasts,
    queuedCount,
    enqueueToast,
    dismissToast,
    clearToasts,
    pauseToast,
    resumeToast,
  };
}
