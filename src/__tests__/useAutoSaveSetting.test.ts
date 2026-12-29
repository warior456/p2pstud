import { describe, it, expect, vi, afterEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';
import { useAutoSaveSetting } from '../hooks/useAutoSaveSetting';

function createDeferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('useAutoSaveSetting', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('performs immediate saves when debounceMs is 0 and transitions idle -> saving -> saved -> idle', async () => {
    vi.useFakeTimers();
    const deferred = createDeferred<void>();
    const onSave = vi.fn().mockReturnValue(deferred.promise);

    const { result } = renderHook(() =>
      useAutoSaveSetting<string>({
        initialValue: 'auto',
        onSave,
        savedDurationMs: 1200,
      })
    );

    expect(result.current.value).toBe('auto');
    expect(result.current.status).toBe('idle');
    expect(result.current.isSaving).toBe(false);
    expect(result.current.error).toBeNull();

    act(() => {
      result.current.setValue('trusted');
    });

    expect(result.current.value).toBe('trusted');
    expect(result.current.status).toBe('saving');
    expect(result.current.isSaving).toBe(true);
    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith('trusted');

    await act(async () => {
      deferred.resolve();
      await deferred.promise;
    });

    expect(result.current.status).toBe('saved');
    expect(result.current.isSaving).toBe(false);
    expect(result.current.error).toBeNull();

    // Status stays saved until savedDurationMs elapses
    act(() => {
      vi.advanceTimersByTime(1199);
    });
    expect(result.current.status).toBe('saved');

    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(result.current.status).toBe('idle');
  });

  it('coalesces rapid debounced updates into a single onSave call with the latest value', async () => {
    vi.useFakeTimers();
    const onSave = vi.fn().mockResolvedValue(undefined);

    const { result } = renderHook(() =>
      useAutoSaveSetting<number>({
        initialValue: 5,
        onSave,
        debounceMs: 300,
        savedDurationMs: 0,
      })
    );

    act(() => {
      result.current.setValue(8);
    });
    act(() => {
      vi.advanceTimersByTime(150);
      result.current.setValue(12);
    });
    act(() => {
      vi.advanceTimersByTime(200);
      result.current.setValue(16);
    });

    expect(result.current.value).toBe(16);
    expect(result.current.status).toBe('saving');
    expect(onSave).not.toHaveBeenCalled();

    await act(async () => {
      vi.advanceTimersByTime(300);
      await Promise.resolve();
    });

    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith(16);
    expect(result.current.status).toBe('saved');

    // savedDurationMs: 0 keeps status in saved without transitioning back to idle
    act(() => {
      vi.advanceTimersByTime(10_000);
    });
    expect(result.current.status).toBe('saved');
  });

  it('ignores out-of-order resolutions and rejections from superseded requests', async () => {
    const first = createDeferred<void>();
    const second = createDeferred<void>();
    const third = createDeferred<void>();
    const onSave = vi
      .fn()
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise)
      .mockReturnValueOnce(third.promise);

    const { result } = renderHook(() =>
      useAutoSaveSetting<string>({
        initialValue: 'initial',
        onSave,
      })
    );

    act(() => {
      result.current.setValue('first');
    });
    act(() => {
      result.current.setValue('second');
    });

    // Second request finishes first -> becomes committed value
    await act(async () => {
      second.resolve();
      await second.promise;
    });

    expect(result.current.value).toBe('second');
    expect(result.current.status).toBe('saved');
    expect(result.current.error).toBeNull();

    // First (stale) request now rejects -> must NOT roll back or set error
    await act(async () => {
      first.reject(new Error('stale failure'));
      await Promise.resolve();
    });

    expect(result.current.value).toBe('second');
    expect(result.current.status).toBe('saved');
    expect(result.current.error).toBeNull();

    // Start a third request, then resolve a stale fourth scenario by superseding
    act(() => {
      result.current.setValue('third');
    });
    const fourth = createDeferred<void>();
    onSave.mockReturnValueOnce(fourth.promise);
    act(() => {
      result.current.setValue('fourth');
    });

    // Stale third resolves while fourth is still in flight -> must remain saving with value 'fourth'
    await act(async () => {
      third.resolve();
      await third.promise;
    });

    expect(result.current.value).toBe('fourth');
    expect(result.current.status).toBe('saving');

    await act(async () => {
      fourth.resolve();
      await fourth.promise;
    });

    expect(result.current.value).toBe('fourth');
    expect(result.current.status).toBe('saved');
  });

  it('rolls back to lastCommittedRef on error and formats error messages', async () => {
    const onSave = vi
      .fn()
      .mockResolvedValueOnce(undefined)
      .mockRejectedValueOnce(new Error('Disk full'))
      .mockRejectedValueOnce('raw-string-error');

    const { result } = renderHook(() =>
      useAutoSaveSetting<number>({
        initialValue: 5,
        onSave,
        formatError: (err) => `Save failed: ${err instanceof Error ? err.message : String(err)}`,
      })
    );

    // First save succeeds -> lastCommittedRef becomes 10
    await act(async () => {
      result.current.setValue(10);
      await Promise.resolve();
    });
    expect(result.current.value).toBe(10);
    expect(result.current.status).toBe('saved');

    // Second save fails -> rolls back to 10 (not initial 5)
    await act(async () => {
      result.current.setValue(25);
      await Promise.resolve();
    });
    expect(result.current.value).toBe(10);
    expect(result.current.status).toBe('error');
    expect(result.current.error).toBe('Save failed: Disk full');

    // Third save fails with non-Error -> rolls back to 10
    await act(async () => {
      result.current.setValue(30);
      await Promise.resolve();
    });
    expect(result.current.value).toBe(10);
    expect(result.current.status).toBe('error');
    expect(result.current.error).toBe('Save failed: raw-string-error');
  });

  it('updates value and lastCommittedRef via syncValue without invoking onSave', async () => {
    const onSave = vi.fn().mockRejectedValue(new Error('IPC error'));

    const { result } = renderHook(() =>
      useAutoSaveSetting<boolean>({
        initialValue: false,
        onSave,
      })
    );

    act(() => {
      result.current.syncValue(true);
    });

    expect(result.current.value).toBe(true);
    expect(result.current.status).toBe('idle');
    expect(onSave).not.toHaveBeenCalled();

    // Subsequent failed save rolls back to synced value (true)
    await act(async () => {
      result.current.setValue(false);
      await Promise.resolve();
    });

    expect(result.current.value).toBe(true);
    expect(result.current.status).toBe('error');
    expect(result.current.error).toBe('IPC error');
  });

  it('resets status, error, and saved timer via resetFeedback', async () => {
    vi.useFakeTimers();
    const onSave = vi
      .fn()
      .mockRejectedValueOnce(new Error('Temporary failure'))
      .mockResolvedValueOnce(undefined);

    const { result } = renderHook(() =>
      useAutoSaveSetting<string>({
        initialValue: 'a',
        onSave,
        savedDurationMs: 2500,
      })
    );

    await act(async () => {
      result.current.setValue('b');
      await Promise.resolve();
    });
    expect(result.current.status).toBe('error');
    expect(result.current.error).toBe('Temporary failure');

    act(() => {
      result.current.resetFeedback();
    });
    expect(result.current.status).toBe('idle');
    expect(result.current.error).toBeNull();

    // Save succeeds, then resetFeedback immediately returns to idle
    await act(async () => {
      result.current.setValue('c');
      await Promise.resolve();
    });
    expect(result.current.status).toBe('saved');

    act(() => {
      result.current.resetFeedback();
    });
    expect(result.current.status).toBe('idle');
    expect(result.current.error).toBeNull();
  });

  it('flushes pending debounced value on unmount once without calling state setters or double-saving', async () => {
    vi.useFakeTimers();
    const onSave = vi.fn().mockResolvedValue(undefined);

    const { result, unmount } = renderHook(() =>
      useAutoSaveSetting<number>({
        initialValue: 5,
        onSave,
        debounceMs: 300,
      })
    );

    act(() => {
      result.current.setValue(14);
      result.current.setValue(22);
    });
    expect(onSave).not.toHaveBeenCalled();

    // Unmount before debounce elapses -> flushes latest pending value (22)
    unmount();

    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith(22);

    // Advancing past debounce window must NOT invoke onSave again
    await act(async () => {
      vi.advanceTimersByTime(500);
      await Promise.resolve();
    });
    expect(onSave).toHaveBeenCalledTimes(1);
  });

  it('swallows rejected unmount flush promises cleanly and does not flush if already saved', async () => {
    vi.useFakeTimers();
    const onSaveReject = vi.fn().mockRejectedValue(new Error('flush error'));

    const first = renderHook(() =>
      useAutoSaveSetting<number>({
        initialValue: 5,
        onSave: onSaveReject,
        debounceMs: 300,
      })
    );

    act(() => {
      first.result.current.setValue(18);
    });
    first.unmount();

    await act(async () => {
      await Promise.resolve();
    });
    expect(onSaveReject).toHaveBeenCalledTimes(1);
    expect(onSaveReject).toHaveBeenCalledWith(18);

    // If debounce already fired before unmount, unmount must NOT flush again
    const onSaveResolved = vi.fn().mockResolvedValue(undefined);
    const second = renderHook(() =>
      useAutoSaveSetting<number>({
        initialValue: 5,
        onSave: onSaveResolved,
        debounceMs: 300,
      })
    );

    act(() => {
      second.result.current.setValue(9);
    });
    await act(async () => {
      vi.advanceTimersByTime(300);
      await Promise.resolve();
    });
    expect(onSaveResolved).toHaveBeenCalledTimes(1);

    second.unmount();
    expect(onSaveResolved).toHaveBeenCalledTimes(1);
  });

  it('cancelPending clears pending debounced saves, prevents onSave after timer elapses, and skips unmount flush', async () => {
    vi.useFakeTimers();
    const onSave = vi.fn().mockResolvedValue(undefined);

    const { result, unmount } = renderHook(() =>
      useAutoSaveSetting<number>({
        initialValue: 5,
        onSave,
        debounceMs: 300,
      })
    );

    act(() => {
      result.current.setValue(20);
    });
    expect(result.current.value).toBe(20);
    expect(result.current.status).toBe('saving');
    expect(result.current.isSaving).toBe(true);
    expect(onSave).not.toHaveBeenCalled();

    act(() => {
      vi.advanceTimersByTime(150);
      result.current.cancelPending();
    });

    expect(result.current.status).toBe('idle');
    expect(result.current.isSaving).toBe(false);

    await act(async () => {
      vi.advanceTimersByTime(500);
      await Promise.resolve();
    });
    expect(onSave).not.toHaveBeenCalled();
    expect(result.current.status).toBe('idle');

    // Unmounting after cancelPending must not flush the cancelled value
    unmount();
    expect(onSave).not.toHaveBeenCalled();
  });

  it('cancelPending drops in-flight completion and rejection updates and resets status from saving to idle', async () => {
    const first = createDeferred<void>();
    const second = createDeferred<void>();
    const onSave = vi
      .fn()
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);

    const { result } = renderHook(() =>
      useAutoSaveSetting<string>({
        initialValue: 'initial',
        onSave,
      })
    );

    // 1. In-flight save cancelled before resolution
    act(() => {
      result.current.setValue('first-draft');
    });
    expect(result.current.status).toBe('saving');
    expect(onSave).toHaveBeenCalledTimes(1);

    act(() => {
      result.current.cancelPending();
    });
    expect(result.current.status).toBe('idle');
    expect(result.current.isSaving).toBe(false);

    await act(async () => {
      first.resolve();
      await first.promise;
    });
    // Late resolution must be dropped (status remains idle, not saved)
    expect(result.current.status).toBe('idle');
    expect(result.current.error).toBeNull();

    // 2. In-flight save cancelled before rejection
    act(() => {
      result.current.setValue('second-draft');
    });
    expect(result.current.status).toBe('saving');
    expect(onSave).toHaveBeenCalledTimes(2);

    act(() => {
      result.current.cancelPending();
    });
    expect(result.current.status).toBe('idle');

    await act(async () => {
      second.reject(new Error('Cancelled IPC failed'));
      await Promise.resolve();
    });
    // Late rejection must be dropped (no error status, no rollback)
    expect(result.current.status).toBe('idle');
    expect(result.current.error).toBeNull();
    expect(result.current.value).toBe('second-draft');
  });
});
