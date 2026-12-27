import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';
import {
  useToastQueue,
  DEFAULT_TOAST_DURATION_MS,
  MAX_VISIBLE_TOASTS,
} from '../hooks/useToastQueue';

describe('useToastQueue', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('applies consistent default auto-dismiss rules per variant (4s info/success, 6s warning, manual error)', () => {
    expect(DEFAULT_TOAST_DURATION_MS).toEqual({
      info: 4000,
      success: 4000,
      warning: 6000,
      error: null,
    });

    const { result } = renderHook(() => useToastQueue());

    act(() => {
      result.current.enqueueToast('Info notice', { variant: 'info' });
      result.current.enqueueToast('Success notice', { variant: 'success' });
    });

    expect(result.current.visibleToasts).toHaveLength(2);

    act(() => {
      vi.advanceTimersByTime(3999);
    });
    expect(result.current.visibleToasts).toHaveLength(2);

    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(result.current.visibleToasts).toHaveLength(0);

    act(() => {
      result.current.enqueueToast('Warning notice', { variant: 'warning' });
      result.current.enqueueToast('Actionable error', { variant: 'error' });
    });

    expect(result.current.visibleToasts).toHaveLength(2);
    expect(result.current.visibleToasts[1].urgency).toBe('assertive');

    act(() => {
      vi.advanceTimersByTime(5999);
    });
    expect(result.current.visibleToasts).toHaveLength(2);

    act(() => {
      vi.advanceTimersByTime(1);
    });
    // Warning dismissed at 6000ms; error remains pinned until manually dismissed
    expect(result.current.visibleToasts).toHaveLength(1);
    expect(result.current.visibleToasts[0].message).toBe('Actionable error');

    act(() => {
      vi.advanceTimersByTime(60000);
    });
    expect(result.current.visibleToasts).toHaveLength(1);

    act(() => {
      result.current.dismissToast(result.current.visibleToasts[0].id);
    });
    expect(result.current.visibleToasts).toHaveLength(0);
  });

  it('keeps second toast visible for its full duration when dispatched 500ms after first toast', () => {
    const { result } = renderHook(() => useToastQueue());

    act(() => {
      result.current.enqueueToast('Copied share link', { variant: 'success' });
    });

    act(() => {
      vi.advanceTimersByTime(500);
    });

    act(() => {
      result.current.enqueueToast('Highlighted sole-seeded files', { variant: 'info' });
    });

    expect(result.current.visibleToasts.map((t) => t.message)).toEqual([
      'Copied share link',
      'Highlighted sole-seeded files',
    ]);

    // At t = 4000ms, first toast expires, second toast still has 500ms left
    act(() => {
      vi.advanceTimersByTime(3500);
    });
    expect(result.current.visibleToasts.map((t) => t.message)).toEqual([
      'Highlighted sole-seeded files',
    ]);

    // At t = 4499ms, second toast is still visible
    act(() => {
      vi.advanceTimersByTime(499);
    });
    expect(result.current.visibleToasts).toHaveLength(1);

    // At t = 4500ms, second toast expires
    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(result.current.visibleToasts).toHaveLength(0);
  });

  it('caps visible toasts at 2 and queues excess notices in FIFO order', () => {
    expect(MAX_VISIBLE_TOASTS).toBe(2);
    const { result } = renderHook(() => useToastQueue());

    act(() => {
      result.current.enqueueToast('First', { variant: 'info' });
      result.current.enqueueToast('Second', { variant: 'info' });
      result.current.enqueueToast('Third', { variant: 'info' });
      result.current.enqueueToast('Fourth', { variant: 'info' });
    });

    expect(result.current.visibleToasts.map((t) => t.message)).toEqual(['First', 'Second']);
    expect(result.current.queuedCount).toBe(2);

    // Dismissing First promotes Third immediately and starts its full 4000ms timer
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    act(() => {
      result.current.dismissToast(result.current.visibleToasts[0].id);
    });

    expect(result.current.visibleToasts.map((t) => t.message)).toEqual(['Second', 'Third']);
    expect(result.current.queuedCount).toBe(1);

    // After 2000ms more, Second expires and Fourth promotes; Third still has 2000ms left
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(result.current.visibleToasts.map((t) => t.message)).toEqual(['Third', 'Fourth']);
    expect(result.current.queuedCount).toBe(0);
  });

  it('pauses auto-dismiss on hover and keyboard focus and resumes with remaining time', () => {
    const { result } = renderHook(() => useToastQueue());

    let toastId = '';
    act(() => {
      toastId = result.current.enqueueToast('Hoverable notice', { variant: 'info' });
    });

    // Advance 1500ms (2500ms remaining), then hover
    act(() => {
      vi.advanceTimersByTime(1500);
      result.current.pauseToast(toastId, 'hover');
    });

    // Even after 10s while hovered, toast stays visible
    act(() => {
      vi.advanceTimersByTime(10000);
    });
    expect(result.current.visibleToasts).toHaveLength(1);

    // Focus while hovered, then unhover -> still paused because focus is active
    act(() => {
      result.current.pauseToast(toastId, 'focus');
      result.current.resumeToast(toastId, 'hover');
      vi.advanceTimersByTime(10000);
    });
    expect(result.current.visibleToasts).toHaveLength(1);

    // Blur -> resumes with 2500ms remaining
    act(() => {
      result.current.resumeToast(toastId, 'focus');
      vi.advanceTimersByTime(2499);
    });
    expect(result.current.visibleToasts).toHaveLength(1);

    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(result.current.visibleToasts).toHaveLength(0);
  });

  it('cancels previous timer cleanly when replacing a toast by id or unmounting', () => {
    const clearTimeoutSpy = vi.spyOn(globalThis, 'clearTimeout');
    const { result, unmount } = renderHook(() => useToastQueue());

    act(() => {
      result.current.enqueueToast('Step 1', { id: 'op', variant: 'info' });
    });

    act(() => {
      vi.advanceTimersByTime(3000);
    });

    // Replace same id with fresh 4000ms timer
    act(() => {
      result.current.enqueueToast('Step 2', { id: 'op', variant: 'success' });
    });

    // Old timer would have fired at +1000ms; replacement must remain visible
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(result.current.visibleToasts).toHaveLength(1);
    expect(result.current.visibleToasts[0].message).toBe('Step 2');

    // Unmount clears active timers without errors
    const callsBeforeUnmount = clearTimeoutSpy.mock.calls.length;
    unmount();
    expect(clearTimeoutSpy.mock.calls.length).toBeGreaterThan(callsBeforeUnmount);
    clearTimeoutSpy.mockRestore();
  });
});
