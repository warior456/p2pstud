import { renderHook, act } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { useStorageStats } from '../hooks/useStorageStats';
import { StorageStats } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

const sampleStats: StorageStats = {
  used_bytes: 1_073_741_824,
  quota_bytes: 5_368_709_120,
  pinned_bytes: 268_435_456,
  peer_count: 3,
  full_mirror: false,
  upload_bytes_per_sec: 1024,
  download_bytes_per_sec: 2048,
};

describe('useStorageStats hook', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('fetches storage stats on mount and polls on interval', async () => {
    vi.useFakeTimers();
    const updatedStats: StorageStats = { ...sampleStats, used_bytes: 2_147_483_648, peer_count: 5 };
    vi.mocked(invoke)
      .mockResolvedValueOnce(sampleStats)
      .mockResolvedValueOnce(updatedStats);

    const { result, unmount } = renderHook(() => useStorageStats(1000));

    await act(async () => {
      await Promise.resolve();
    });

    expect(invoke).toHaveBeenCalledWith('get_storage_stats');
    expect(result.current.stats).toEqual(sampleStats);
    expect(result.current.error).toBeNull();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });

    expect(invoke).toHaveBeenCalledTimes(2);
    expect(result.current.stats).toEqual(updatedStats);

    unmount();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  it('captures errors when get_storage_stats fails and clears error on refetch', async () => {
    vi.mocked(invoke)
      .mockRejectedValueOnce(new Error('disk unavailable'))
      .mockResolvedValueOnce(sampleStats);

    const { result } = renderHook(() => useStorageStats(60_000));

    await act(async () => {
      await Promise.resolve();
    });

    expect(result.current.stats).toBeNull();
    expect(result.current.error).toContain('disk unavailable');

    await act(async () => {
      await result.current.refetch();
    });

    expect(result.current.stats).toEqual(sampleStats);
    expect(result.current.error).toBeNull();
  });
});
