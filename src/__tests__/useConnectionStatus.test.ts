import { renderHook, act } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useConnectionStatus } from '../hooks/useConnectionStatus';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

function setNavigatorOnline(online: boolean) {
  Object.defineProperty(window.navigator, 'onLine', {
    configurable: true,
    value: online,
  });
}

describe('useConnectionStatus hook', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setNavigatorOnline(true);
  });

  afterEach(() => {
    vi.useRealTimers();
    setNavigatorOnline(true);
  });

  it('loads connection status from get_connection_status and handles connection-status-changed events', async () => {
    vi.useFakeTimers();

    const listeners: Record<string, (event: { payload: { online: boolean; peer_count: number } }) => void> = {};
    const unlisten = vi.fn();

    vi.mocked(listen).mockImplementation(async (eventName, cb) => {
      listeners[eventName as string] = cb as (event: { payload: { online: boolean; peer_count: number } }) => void;
      return unlisten;
    });

    vi.mocked(invoke).mockResolvedValue({
      is_online: true,
      peer_count: 4,
      relay_connected: true,
      relay_url: 'https://relay.campus.edu',
    });

    const { result, unmount } = renderHook(() => useConnectionStatus());

    await act(async () => {
      await Promise.resolve();
    });

    expect(invoke).toHaveBeenCalledWith('get_connection_status');
    expect(result.current.isOnline).toBe(true);
    expect(result.current.peerCount).toBe(4);
    expect(result.current.relayConnected).toBe(true);
    expect(result.current.relayUrl).toBe('https://relay.campus.edu');
    expect(result.current.disconnectReason).toBeNull();

    // Real-time offline event from Rust
    await act(async () => {
      listeners['connection-status-changed']({ payload: { online: false, peer_count: 0 } });
    });

    expect(result.current.isOnline).toBe(false);
    expect(result.current.peerCount).toBe(0);
    expect(result.current.disconnectReason).toBe('relay_unreachable');

    // Real-time recovery event from Rust
    await act(async () => {
      listeners['connection-status-changed']({ payload: { online: true, peer_count: 6 } });
    });

    expect(result.current.isOnline).toBe(true);
    expect(result.current.peerCount).toBe(6);
    expect(result.current.disconnectReason).toBeNull();

    const callsBeforeUnmount = vi.mocked(invoke).mock.calls.length;
    unmount();
    expect(unlisten).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(9000);
    });
    expect(vi.mocked(invoke).mock.calls.length).toBe(callsBeforeUnmount);
  });

  it('falls back from get_connection_status to get_storage_stats when primary command fails', async () => {
    vi.mocked(listen).mockResolvedValue(vi.fn());

    vi.mocked(invoke).mockImplementation(async (cmd) => {
      if (cmd === 'get_connection_status') {
        throw new Error('command unavailable');
      }
      if (cmd === 'get_storage_stats') {
        return {
          used_bytes: 0,
          quota_bytes: 5_000_000_000,
          pinned_bytes: 0,
          peer_count: 7,
          full_mirror: false,
          upload_bytes_per_sec: 0,
          download_bytes_per_sec: 0,
          is_online: false,
        };
      }
      return undefined;
    });

    const { result } = renderHook(() => useConnectionStatus());

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(invoke).toHaveBeenCalledWith('get_connection_status');
    expect(invoke).toHaveBeenCalledWith('get_storage_stats');
    expect(result.current.peerCount).toBe(7);
    expect(result.current.isOnline).toBe(false);
    expect(result.current.disconnectReason).toBe('relay_unreachable');
  });

  it('reacts to browser offline and online events', async () => {
    vi.mocked(listen).mockResolvedValue(vi.fn());
    vi.mocked(invoke).mockResolvedValue({
      is_online: true,
      peer_count: 2,
      relay_connected: true,
      relay_url: null,
    });

    const { result } = renderHook(() => useConnectionStatus());

    await act(async () => {
      await Promise.resolve();
    });

    expect(result.current.isOnline).toBe(true);
    expect(result.current.disconnectReason).toBeNull();

    // Browser goes offline
    await act(async () => {
      setNavigatorOnline(false);
      window.dispatchEvent(new Event('offline'));
    });

    expect(result.current.isOnline).toBe(false);
    expect(result.current.disconnectReason).toBe('no_internet');

    // Browser comes back online and triggers recheck
    await act(async () => {
      setNavigatorOnline(true);
      window.dispatchEvent(new Event('online'));
      await Promise.resolve();
    });

    expect(result.current.isOnline).toBe(true);
    expect(result.current.disconnectReason).toBeNull();
  });
});
