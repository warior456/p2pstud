import { renderHook } from '@testing-library/react';
import { describe, it, expect, vi, afterEach } from 'vitest';
import { useInterval } from '../hooks/useInterval';

describe('useInterval hook', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('invokes callback repeatedly at the configured interval', () => {
    vi.useFakeTimers();
    const callback = vi.fn();

    renderHook(() => useInterval(callback, 500));

    expect(callback).not.toHaveBeenCalled();

    vi.advanceTimersByTime(500);
    expect(callback).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(1000);
    expect(callback).toHaveBeenCalledTimes(3);
  });

  it('pauses execution when delay is null', () => {
    vi.useFakeTimers();
    const callback = vi.fn();

    const { rerender } = renderHook(
      ({ delay }: { delay: number | null }) => useInterval(callback, delay),
      { initialProps: { delay: null as number | null } }
    );

    vi.advanceTimersByTime(2000);
    expect(callback).not.toHaveBeenCalled();

    rerender({ delay: 300 });
    vi.advanceTimersByTime(600);
    expect(callback).toHaveBeenCalledTimes(2);

    rerender({ delay: null });
    vi.advanceTimersByTime(1000);
    expect(callback).toHaveBeenCalledTimes(2);
  });

  it('uses the latest callback without resetting the active interval', () => {
    vi.useFakeTimers();
    const first = vi.fn();
    const second = vi.fn();

    const { rerender } = renderHook(
      ({ cb }: { cb: () => void }) => useInterval(cb, 1000),
      { initialProps: { cb: first } }
    );

    vi.advanceTimersByTime(600);
    rerender({ cb: second });

    vi.advanceTimersByTime(400);
    expect(first).not.toHaveBeenCalled();
    expect(second).toHaveBeenCalledTimes(1);
  });

  it('clears the interval on unmount', () => {
    vi.useFakeTimers();
    const callback = vi.fn();

    const { unmount } = renderHook(() => useInterval(callback, 200));

    vi.advanceTimersByTime(200);
    expect(callback).toHaveBeenCalledTimes(1);

    unmount();
    vi.advanceTimersByTime(1000);
    expect(callback).toHaveBeenCalledTimes(1);
  });
});
