import { renderHook, act } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useSoleSeedFiles } from '../hooks/useSoleSeedFiles';
import type { SoleSeedFile } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

function createDeferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const WORKSPACE_A_FILES: SoleSeedFile[] = [
  { hash: 'a'.repeat(64), name: 'Algorithms/lecture1.pdf', size_bytes: 1024 },
];

const WORKSPACE_B_FILES: SoleSeedFile[] = [
  { hash: 'b'.repeat(64), name: 'Physics/lab-notes.pdf', size_bytes: 2048 },
];

describe('useSoleSeedFiles hook', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('performs initial fetch, supports dismiss, and immediately clears state and resets isDismissed on network-database-switched', async () => {
    const listeners: Record<string, (event: { payload: unknown }) => void> = {};
    const unlistenSwitched = vi.fn();

    vi.mocked(listen).mockImplementation(async (eventName, cb) => {
      listeners[eventName as string] = cb as (event: { payload: unknown }) => void;
      return unlistenSwitched;
    });

    const initialFetch = createDeferred<SoleSeedFile[]>();
    const switchedFetch = createDeferred<SoleSeedFile[]>();
    const fetchQueue = [initialFetch, switchedFetch];

    vi.mocked(invoke).mockImplementation((cmd) => {
      if (cmd === 'get_sole_seed_files') {
        return fetchQueue.shift()?.promise ?? Promise.resolve([]);
      }
      return Promise.resolve(undefined);
    });

    const { result, unmount } = renderHook(() => useSoleSeedFiles(true));

    expect(listen).toHaveBeenCalledWith('network-database-switched', expect.any(Function));
    expect(invoke).toHaveBeenCalledWith('get_sole_seed_files');

    await act(async () => {
      initialFetch.resolve(WORKSPACE_A_FILES);
      await initialFetch.promise;
    });

    expect(result.current.soleSeedFiles).toEqual(WORKSPACE_A_FILES);
    expect(result.current.isDismissed).toBe(false);

    // Dismiss the warning banner
    act(() => {
      result.current.dismiss();
    });
    expect(result.current.isDismissed).toBe(true);

    // Switch workspace -> must immediately clear soleSeedFiles and reset isDismissed BEFORE new fetch resolves
    act(() => {
      listeners['network-database-switched']({ payload: null });
    });

    expect(result.current.soleSeedFiles).toEqual([]);
    expect(result.current.isDismissed).toBe(false);
    expect(invoke).toHaveBeenCalledTimes(2);

    // Resolve the new workspace's sole-seed list
    await act(async () => {
      switchedFetch.resolve(WORKSPACE_B_FILES);
      await switchedFetch.promise;
    });

    expect(result.current.soleSeedFiles).toEqual(WORKSPACE_B_FILES);

    unmount();
    expect(unlistenSwitched).toHaveBeenCalledTimes(1);
  });

  it('drops stale out-of-order get_sole_seed_files responses across workspace switch and overlapping refetch calls', async () => {
    const listeners: Record<string, (event: { payload: unknown }) => void> = {};
    const unlistenSwitched = vi.fn<() => void>();
    vi.mocked(listen).mockImplementation(async (eventName, cb) => {
      listeners[eventName as string] = cb as (event: { payload: unknown }) => void;
      return unlistenSwitched;
    });

    const workspaceAFetch = createDeferred<SoleSeedFile[]>();
    const workspaceBFetch = createDeferred<SoleSeedFile[]>();
    const refetchOld = createDeferred<SoleSeedFile[]>();
    const refetchNew = createDeferred<SoleSeedFile[]>();
    const fetchQueue = [workspaceAFetch, workspaceBFetch, refetchOld, refetchNew];

    vi.mocked(invoke).mockImplementation((cmd) => {
      if (cmd === 'get_sole_seed_files') {
        return fetchQueue.shift()?.promise ?? Promise.resolve([]);
      }
      return Promise.resolve(undefined);
    });

    const { result } = renderHook(() => useSoleSeedFiles(true));

    await act(async () => {
      await Promise.resolve();
    });

    // Switch workspace while workspace A's initial fetch is still in flight
    act(() => {
      listeners['network-database-switched']({ payload: null });
    });

    // Workspace B resolves first
    await act(async () => {
      workspaceBFetch.resolve(WORKSPACE_B_FILES);
      await workspaceBFetch.promise;
    });
    expect(result.current.soleSeedFiles).toEqual(WORKSPACE_B_FILES);

    // Stale Workspace A response arrives late -> must be dropped
    await act(async () => {
      workspaceAFetch.resolve(WORKSPACE_A_FILES);
      await workspaceAFetch.promise;
    });
    expect(result.current.soleSeedFiles).toEqual(WORKSPACE_B_FILES);

    // Overlapping manual refetch calls -> newer response wins over late older response
    act(() => {
      void result.current.refetch();
      void result.current.refetch();
    });

    const newerFiles: SoleSeedFile[] = [
      { hash: 'c'.repeat(64), name: 'Chemistry/summary.pdf', size_bytes: 512 },
    ];

    await act(async () => {
      refetchNew.resolve(newerFiles);
      await refetchNew.promise;
    });
    expect(result.current.soleSeedFiles).toEqual(newerFiles);

    await act(async () => {
      refetchOld.resolve(WORKSPACE_A_FILES);
      await refetchOld.promise;
    });
    expect(result.current.soleSeedFiles).toEqual(newerFiles);
  });

  it('ignores in-flight get_sole_seed_files resolution after unmount and skips fetching when disabled', async () => {
    const unlistenSwitched = vi.fn();
    vi.mocked(listen).mockResolvedValue(unlistenSwitched);

    const pendingFetch = createDeferred<SoleSeedFile[]>();
    vi.mocked(invoke).mockImplementation((cmd) => {
      if (cmd === 'get_sole_seed_files') {
        return pendingFetch.promise;
      }
      return Promise.resolve(undefined);
    });

    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { result, unmount } = renderHook(() => useSoleSeedFiles(true));

    await act(async () => {
      await Promise.resolve();
    });

    unmount();
    expect(unlistenSwitched).toHaveBeenCalledTimes(1);

    // Resolve after unmount -> must not update state or emit React unmount warnings
    await act(async () => {
      pendingFetch.resolve(WORKSPACE_A_FILES);
      await pendingFetch.promise;
    });
    expect(result.current.soleSeedFiles).toEqual([]);
    expect(errorSpy).not.toHaveBeenCalled();

    // Disabled hook should not invoke get_sole_seed_files or register listener
    vi.clearAllMocks();
    const disabled = renderHook(() => useSoleSeedFiles(false));
    await act(async () => {
      await Promise.resolve();
    });
    expect(invoke).not.toHaveBeenCalled();
    expect(listen).not.toHaveBeenCalled();
    expect(disabled.result.current.soleSeedFiles).toEqual([]);
    disabled.unmount();
  });
});
