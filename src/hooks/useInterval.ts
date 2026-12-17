import { useEffect, useRef } from 'react';

export interface UseIntervalOptions {
  pauseWhenHidden?: boolean;
  refreshOnVisible?: boolean;
}

export function useInterval(
  callback: () => void | Promise<void>,
  delay: number | null,
  options: UseIntervalOptions = {}
) {
  const { pauseWhenHidden = true, refreshOnVisible = true } = options;
  const savedCallback = useRef(callback);
  const inFlightRef = useRef(false);

  useEffect(() => {
    savedCallback.current = callback;
  }, [callback]);

  useEffect(() => {
    if (delay === null) return;

    let intervalId: ReturnType<typeof setInterval> | null = null;
    let wasHidden = pauseWhenHidden && typeof document !== 'undefined' && document.hidden;

    const runTick = () => {
      if (pauseWhenHidden && typeof document !== 'undefined' && document.hidden) {
        wasHidden = true;
        return;
      }
      if (inFlightRef.current) {
        return;
      }

      inFlightRef.current = true;
      try {
        const result = savedCallback.current();
        if (result && typeof (result as Promise<void>).then === 'function') {
          (result as Promise<void>).then(
            () => {
              inFlightRef.current = false;
            },
            () => {
              inFlightRef.current = false;
            }
          );
        } else {
          inFlightRef.current = false;
        }
      } catch (err) {
        inFlightRef.current = false;
        throw err;
      }
    };

    const startTimer = () => {
      if (intervalId !== null) return;
      intervalId = setInterval(runTick, delay);
    };

    const stopTimer = () => {
      if (intervalId !== null) {
        clearInterval(intervalId);
        intervalId = null;
      }
    };

    if (!wasHidden) {
      startTimer();
    }

    const handleVisibilityChange = () => {
      if (!pauseWhenHidden || typeof document === 'undefined') return;
      if (document.hidden) {
        wasHidden = true;
        stopTimer();
      } else if (wasHidden || intervalId === null) {
        wasHidden = false;
        stopTimer();
        if (refreshOnVisible) {
          runTick();
        }
        startTimer();
      }
    };

    if (pauseWhenHidden && typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', handleVisibilityChange);
    }

    return () => {
      stopTimer();
      if (pauseWhenHidden && typeof document !== 'undefined') {
        document.removeEventListener('visibilitychange', handleVisibilityChange);
      }
    };
  }, [delay, pauseWhenHidden, refreshOnVisible]);
}

