import { renderHook, act } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { usePeerStatus } from '../hooks/usePeerStatus';
import { PeerInfo } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

const initialPeers: PeerInfo[] = [
  { node_id: 'peer-1', relay_url: 'https://relay.example.com', latency_ms: 12 },
];

describe('usePeerStatus hook', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('performs initial fetch, refetches on iroh-node-ready event, and cleans up on unmount', async () => {
    vi.useFakeTimers();

    const listeners: Record<string, (event: { payload: unknown }) => void> = {};
    const unlistenReady = vi.fn();

    vi.mocked(listen).mockImplementation(async (eventName, cb) => {
      listeners[eventName as string] = cb as (event: { payload: unknown }) => void;
      return unlistenReady;
    });

    let peerList: PeerInfo[] = initialPeers;
    let currentNodeId = 'node-initial';

    vi.mocked(invoke).mockImplementation(async (cmd) => {
      if (cmd === 'get_node_id') return currentNodeId;
      if (cmd === 'list_peers') return peerList;
      return undefined;
    });

    const { result, unmount } = renderHook(() => usePeerStatus(3000));

    await act(async () => {
      await Promise.resolve();
    });

    expect(result.current.nodeId).toBe('node-initial');
    expect(result.current.peers).toEqual(initialPeers);
    expect(result.current.error).toBeNull();
    expect(listen).toHaveBeenCalledWith('iroh-node-ready', expect.any(Function));

    // Trigger iroh-node-ready event with updated nodeId and peers
    currentNodeId = 'node-ready-123';
    peerList = [
      ...initialPeers,
      { node_id: 'peer-2', relay_url: 'https://relay.example.com', latency_ms: 25 },
    ];

    await act(async () => {
      listeners['iroh-node-ready']({ payload: null });
      await Promise.resolve();
    });

    expect(result.current.nodeId).toBe('node-ready-123');
    expect(result.current.peers).toHaveLength(2);

    // Advance interval to verify periodic polling
    const callsBeforePoll = vi.mocked(invoke).mock.calls.length;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    expect(vi.mocked(invoke).mock.calls.length).toBeGreaterThan(callsBeforePoll);

    // Unmount should unlisten and stop interval polling
    const callsBeforeUnmount = vi.mocked(invoke).mock.calls.length;
    unmount();
    expect(unlistenReady).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(9000);
    });
    expect(vi.mocked(invoke).mock.calls.length).toBe(callsBeforeUnmount);
  });

  it('handles list_peers errors and ignores get_node_id boot errors gracefully', async () => {
    vi.mocked(listen).mockResolvedValue(vi.fn());

    let failPeers = true;
    vi.mocked(invoke).mockImplementation(async (cmd) => {
      if (cmd === 'get_node_id') throw new Error('node still booting');
      if (cmd === 'list_peers') {
        if (failPeers) throw new Error('peer rpc failed');
        return initialPeers;
      }
      return undefined;
    });

    const { result } = renderHook(() => usePeerStatus(60_000));

    await act(async () => {
      await Promise.resolve();
    });

    expect(result.current.nodeId).toBe('');
    expect(result.current.peers).toEqual([]);
    expect(result.current.error).toContain('peer rpc failed');

    failPeers = false;
    await act(async () => {
      await result.current.refetch();
    });

    expect(result.current.peers).toEqual(initialPeers);
    expect(result.current.error).toBeNull();
  });
});
