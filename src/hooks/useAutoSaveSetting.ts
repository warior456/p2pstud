import { useState, useRef, useCallback, useEffect } from 'react';

export type AutoSaveStatus = 'idle' | 'saving' | 'saved' | 'error';

export interface UseAutoSaveSettingOptions<T> {
  initialValue: T;
  onSave: (value: T) => Promise<void>;
  debounceMs?: number;
  savedDurationMs?: number;
  formatError?: (err: unknown) => string;
}

export interface UseAutoSaveSettingResult<T> {
  value: T;
  setValue: (nextValue: T) => void;
  syncValue: (externalValue: T) => void;
  status: AutoSaveStatus;
  error: string | null;
  isSaving: boolean;
  resetFeedback: () => void;
  cancelPending: () => void;
}

function defaultFormatError(err: unknown): string {
  if (err instanceof Error) return err.message;
  return String(err);
}

export function useAutoSaveSetting<T>({
  initialValue,
  onSave,
  debounceMs = 0,
  savedDurationMs = 2500,
  formatError = defaultFormatError,
}: UseAutoSaveSettingOptions<T>): UseAutoSaveSettingResult<T> {
  const [value, setValueState] = useState<T>(initialValue);
  const [status, setStatus] = useState<AutoSaveStatus>('idle');
  const [error, setError] = useState<string | null>(null);

  const lastCommittedRef = useRef<T>(initialValue);
  const onSaveRef = useRef(onSave);
  onSaveRef.current = onSave;
  const formatErrorRef = useRef(formatError);
  formatErrorRef.current = formatError;

  const requestIdRef = useRef<number>(0);
  const debounceTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const savedTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const pendingDebouncedRef = useRef<{ value: T } | null>(null);
  const mountedRef = useRef<boolean>(true);

  const clearTimers = useCallback(() => {
    if (debounceTimerRef.current !== null) {
      clearTimeout(debounceTimerRef.current);
      debounceTimerRef.current = null;
    }
    if (savedTimerRef.current !== null) {
      clearTimeout(savedTimerRef.current);
      savedTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      const pending = pendingDebouncedRef.current;
      pendingDebouncedRef.current = null;
      clearTimers();
      if (pending !== null) {
        try {
          void Promise.resolve(onSaveRef.current(pending.value)).catch(() => {
            // Component is unmounted; avoid unhandled rejections or post-unmount state updates.
          });
        } catch {
          // Component is unmounted; ignore synchronous errors.
        }
      }
    };
  }, [clearTimers]);

  const executeSave = useCallback(
    async (nextValue: T, reqId: number) => {
      try {
        await onSaveRef.current(nextValue);
        if (!mountedRef.current || requestIdRef.current !== reqId) return;
        lastCommittedRef.current = nextValue;
        setStatus('saved');
        setError(null);

        if (savedTimerRef.current !== null) {
          clearTimeout(savedTimerRef.current);
        }
        if (savedDurationMs > 0) {
          savedTimerRef.current = setTimeout(() => {
            if (mountedRef.current && requestIdRef.current === reqId) {
              setStatus('idle');
            }
          }, savedDurationMs);
        }
      } catch (err) {
        if (!mountedRef.current || requestIdRef.current !== reqId) return;
        setValueState(lastCommittedRef.current);
        setStatus('error');
        setError(formatErrorRef.current(err));
      }
    },
    [savedDurationMs]
  );

  const setValue = useCallback(
    (nextValue: T) => {
      if (debounceTimerRef.current !== null) {
        clearTimeout(debounceTimerRef.current);
        debounceTimerRef.current = null;
      }
      pendingDebouncedRef.current = null;
      if (savedTimerRef.current !== null) {
        clearTimeout(savedTimerRef.current);
        savedTimerRef.current = null;
      }

      const reqId = ++requestIdRef.current;
      setValueState(nextValue);
      setStatus('saving');
      setError(null);

      if (debounceMs > 0) {
        pendingDebouncedRef.current = { value: nextValue };
        debounceTimerRef.current = setTimeout(() => {
          debounceTimerRef.current = null;
          pendingDebouncedRef.current = null;
          void executeSave(nextValue, reqId);
        }, debounceMs);
      } else {
        void executeSave(nextValue, reqId);
      }
    },
    [debounceMs, executeSave]
  );

  const syncValue = useCallback((externalValue: T) => {
    lastCommittedRef.current = externalValue;
    setValueState(externalValue);
  }, []);

  const resetFeedback = useCallback(() => {
    if (savedTimerRef.current !== null) {
      clearTimeout(savedTimerRef.current);
      savedTimerRef.current = null;
    }
    setStatus('idle');
    setError(null);
  }, []);

  const cancelPending = useCallback(() => {
    pendingDebouncedRef.current = null;
    requestIdRef.current += 1;
    clearTimers();
    setStatus((prev) => (prev === 'saving' ? 'idle' : prev));
  }, [clearTimers]);

  return {
    value,
    setValue,
    syncValue,
    status,
    error,
    isSaving: status === 'saving',
    resetFeedback,
    cancelPending,
  };
}
