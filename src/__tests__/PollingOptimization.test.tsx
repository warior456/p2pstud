import { Profiler } from 'react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, renderHook, act, fireEvent, screen } from '@testing-library/react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useInterval } from '../hooks/useInterval';
import { useStorageStats } from '../hooks/useStorageStats';
import { usePeerStatus } from '../hooks/usePeerStatus';
import { useConnectionStatus } from '../hooks/useConnectionStatus';
import { NetworkSettings } from '../components/Settings/NetworkSettings';
import App from '../App';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

vi.mock('pdfjs-dist', () => ({
  GlobalWorkerOptions: { workerSrc: '' },
  getDocument: vi.fn(),
}));

type EventHandler = (event: { payload: any }) => void;

function setDocumentHidden(hidden: boolean) {
  Object.defineProperty(document, 'hidden', {
    configurable: true,
    value: hidden,
  });
}

function createDefaultInvokeMock() {
  return async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case 'get_setting':
        if (args?.key === 'onboarding_complete') return 'true';
        if (args?.key === 'update_pending') return 'false';
        return null;
      case 'check_app_update':
        return {
          current_version: '0.1.64',
          version: '0.1.64',
          notes: '',
          download_size_bytes: 0,
          is_pending: false,
          update_available: false,
        };
      case 'get_storage_stats':
        return {
          used_bytes: 1024,
          quota_bytes: 1024 * 1024 * 1024,
          pinned_bytes: 512,
          peer_count: 2,
          full_mirror: false,
          upload_bytes_per_sec: 0,
          download_bytes_per_sec: 0,
          is_online: true,
          relay_connected: true,
        };
      case 'get_node_id':
        return 'a'.repeat(64);
      case 'get_node_ticket':
        return 'node-ticket-abc';
      case 'get_node_addr':
        return '127.0.0.1:4433';
      case 'get_rendezvous_topic':
        return 'p2pstud-open-swarm';
      case 'list_peers':
        return [{ node_id: 'b'.repeat(64), relay_url: 'https://relay.example/' }];
      case 'get_connection_status':
        return {
          is_online: true,
          peer_count: 2,
          relay_connected: true,
          relay_url: 'https://relay.example/',
        };
      case 'get_network_profile':
        return {
          profile: 'trusted',
          ssid: 'HomeWiFi',
          lecture_throttle_active: false,
          override_active: 'auto',
          background_cap_bps: 0,
          is_known_network: true,
        };
      case 'list_ssid_rules':
        return [];
      case 'list_network_databases':
        return [];
      case 'get_app_settings':
        return {
          relay_url: 'https://relay.example/',
          cache_limit_bytes: 1024 * 1024 * 1024,
          full_mirror: false,
          network_secret: '',
        };
      case 'get_sole_seed_files':
        return [];
      case 'list_files':
        return [
          {
            hash: 'filehash1',
            name: 'Lecture1.pdf',
            size_bytes: 2048,
            last_accessed_at: 1700000000,
            is_pinned: false,
            owner_node_id: 'a'.repeat(64),
            delete_votes: [],
            keep_votes: [],
            seed_count: 2,
            is_cached: true,
            is_quarantined: false,
            quarantine_expires_at: null,
            quarantine_report_count: 0,
            upvotes: 1,
            downvotes: 0,
            net_rating: 1,
            is_starred: false,
          },
        ];
      case 'list_folders':
        return ['CS101'];
      default:
        return null;
    }
  };
}

describe('Polling optimization regressions & benchmarks', () => {
  let eventHandlers: Map<string, EventHandler[]>;

  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    setDocumentHidden(false);
    eventHandlers = new Map();

    vi.mocked(listen).mockImplementation((async (eventName: string, handler: EventHandler) => {
      const list = eventHandlers.get(eventName) || [];
      list.push(handler);
      eventHandlers.set(eventName, list);
      return () => {
        const current = eventHandlers.get(eventName) || [];
        eventHandlers.set(
          eventName,
          current.filter((h) => h !== handler)
        );
      };
    }) as any);

    vi.mocked(invoke).mockImplementation(createDefaultInvokeMock() as any);
  });

  afterEach(() => {
    setDocumentHidden(false);
    vi.useRealTimers();
  });

  describe('useInterval visibility & overlap guards', () => {
    it('pauses when document.hidden is true and triggers one refresh on visibilitychange', () => {
      const cb = vi.fn();
      renderHook(() => useInterval(cb, 1000));

      act(() => {
        vi.advanceTimersByTime(2000);
      });
      expect(cb).toHaveBeenCalledTimes(2);

      // Hide window
      act(() => {
        setDocumentHidden(true);
        document.dispatchEvent(new Event('visibilitychange'));
      });

      act(() => {
        vi.advanceTimersByTime(60_000);
      });
      expect(cb).toHaveBeenCalledTimes(2);

      // Show window -> exactly one immediate refresh
      act(() => {
        setDocumentHidden(false);
        document.dispatchEvent(new Event('visibilitychange'));
      });
      expect(cb).toHaveBeenCalledTimes(3);

      // Next scheduled tick happens after a full delay
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(cb).toHaveBeenCalledTimes(4);
    });

    it('skips overlapping async ticks while a previous tick is in flight', async () => {
      let resolveFirst: (() => void) | undefined;
      const cb = vi.fn(
        () =>
          new Promise<void>((resolve) => {
            resolveFirst = resolve;
          })
      );

      renderHook(() => useInterval(cb, 1000));

      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(cb).toHaveBeenCalledTimes(1);

      // Advance through multiple intervals while first promise is still pending
      act(() => {
        vi.advanceTimersByTime(5000);
      });
      expect(cb).toHaveBeenCalledTimes(1);

      // Resolve in-flight promise
      await act(async () => {
        resolveFirst?.();
        await Promise.resolve();
      });

      // Next tick should now execute
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(cb).toHaveBeenCalledTimes(2);
    });
  });

  describe('Hook equality guards & duplicate IPC elimination', () => {
    it('useStorageStats keeps prior stats reference when polled payload is unchanged', async () => {
      let renderCount = 0;
      const { result } = renderHook(() => {
        renderCount++;
        return useStorageStats(1000);
      });

      await act(async () => {
        await Promise.resolve();
      });
      const initialStats = result.current.stats;
      const rendersAfterInit = renderCount;
      expect(initialStats).not.toBeNull();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(10_000);
      });

      expect(result.current.stats).toBe(initialStats);
      expect(renderCount).toBe(rendersAfterInit);
    });

    it('usePeerStatus stops polling get_node_id once resolved and respects pollPeers: false', async () => {
      const { result } = renderHook(() => usePeerStatus(3000, { pollPeers: false }));

      await act(async () => {
        await Promise.resolve();
      });

      expect(result.current.nodeId).toBe('a'.repeat(64));

      await act(async () => {
        await vi.advanceTimersByTimeAsync(30_000);
      });

      const nodeIdCalls = vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === 'get_node_id');
      const listPeersCalls = vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === 'list_peers');

      expect(nodeIdCalls).toHaveLength(1);
      expect(listPeersCalls).toHaveLength(0);
    });

    it('usePeerStatus stops polling get_node_id once resolved while still polling list_peers when enabled', async () => {
      const { result } = renderHook(() => usePeerStatus(3000));

      await act(async () => {
        await Promise.resolve();
      });
      const initialPeers = result.current.peers;

      await act(async () => {
        await vi.advanceTimersByTimeAsync(9000);
      });

      const nodeIdCalls = vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === 'get_node_id');
      const listPeersCalls = vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === 'list_peers');

      expect(nodeIdCalls).toHaveLength(1);
      expect(listPeersCalls.length).toBe(4); // initial + 3 ticks
      // Structural equality preserves reference when peers did not change
      expect(result.current.peers).toBe(initialPeers);
    });

    it('useConnectionStatus uses 30s fallback poll and updates immediately on connection-status-changed', async () => {
      const { result } = renderHook(() => useConnectionStatus());

      await act(async () => {
        await Promise.resolve();
      });
      expect(result.current.isOnline).toBe(true);
      expect(result.current.peerCount).toBe(2);

      // Advancing 15s should NOT trigger another fallback poll
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
      });
      const callsAt15s = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === 'get_connection_status');
      expect(callsAt15s).toHaveLength(1);

      // Real-time event updates immediately
      act(() => {
        const handlers = eventHandlers.get('connection-status-changed') || [];
        handlers.forEach((h) => h({ payload: { online: false, peer_count: 0 } }));
      });
      expect(result.current.isOnline).toBe(false);
      expect(result.current.peerCount).toBe(0);
      expect(result.current.disconnectReason).toBe('relay_unreachable');

      // Advancing another 15s (total 30s) triggers the fallback poll
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
      });
      const callsAt30s = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === 'get_connection_status');
      expect(callsAt30s).toHaveLength(2);
    });
  });

  describe('NetworkSettings static identity & concurrent dynamic polling', () => {
    it('loads static identity once (or on iroh-node-ready) and runs dynamic IPC calls concurrently', async () => {
      const resolvers: Record<string, (() => void)[]> = {};
      const inFlightDynamic = new Set<string>();
      let maxConcurrentDynamic = 0;

      const defaultMock = createDefaultInvokeMock();
      vi.mocked(invoke).mockImplementation(((cmd: string, args?: Record<string, unknown>) => {
        if (cmd === 'get_node_ticket' || cmd === 'get_node_addr' || cmd === 'list_peers') {
          inFlightDynamic.add(cmd);
          maxConcurrentDynamic = Math.max(maxConcurrentDynamic, inFlightDynamic.size);
          return new Promise((resolve) => {
            resolvers[cmd] = resolvers[cmd] || [];
            resolvers[cmd].push(() => {
              inFlightDynamic.delete(cmd);
              resolve(defaultMock(cmd, args));
            });
          });
        }
        return defaultMock(cmd, args);
      }) as any);

      render(<NetworkSettings />);

      // Before any dynamic promise resolves, all 3 dynamic calls should already be in flight concurrently
      expect(maxConcurrentDynamic).toBe(3);

      // Resolve initial dynamic calls
      await act(async () => {
        Object.values(resolvers).forEach((list) => list.splice(0).forEach((fn) => fn()));
        await Promise.resolve();
      });

      const initialNodeIdCalls = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === 'get_node_id').length;
      const initialTopicCalls = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === 'get_rendezvous_topic').length;
      expect(initialNodeIdCalls).toBe(1);
      expect(initialTopicCalls).toBe(1);

      // Advance 3s -> dynamic calls run concurrently, static identity is NOT re-polled
      maxConcurrentDynamic = 0;
      act(() => {
        vi.advanceTimersByTime(3000);
      });
      expect(maxConcurrentDynamic).toBe(3);

      await act(async () => {
        Object.values(resolvers).forEach((list) => list.splice(0).forEach((fn) => fn()));
        await Promise.resolve();
      });

      const postPollNodeIdCalls = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === 'get_node_id').length;
      const postPollTopicCalls = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === 'get_rendezvous_topic').length;
      expect(postPollNodeIdCalls).toBe(1);
      expect(postPollTopicCalls).toBe(1);

      // iroh-node-ready reloads static identity
      await act(async () => {
        const handlers = eventHandlers.get('iroh-node-ready') || [];
        handlers.forEach((h) => h({ payload: undefined }));
        await Promise.resolve();
        Object.values(resolvers).forEach((list) => list.splice(0).forEach((fn) => fn()));
        await Promise.resolve();
      });

      const afterReadyNodeIdCalls = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === 'get_node_id').length;
      expect(afterReadyNodeIdCalls).toBe(2);
    });
  });

  describe('App hidden-window, idle-render, view-gating, and 60s benchmark', () => {
    async function mountAndSettleApp() {
      let appRenderCount = 0;
      const onRender = () => {
        appRenderCount++;
      };

      const view = render(
        <Profiler id="App" onRender={onRender}>
          <App />
        </Profiler>
      );

      // Flush initial mount IPC calls and startup update check timer (3500ms)
      await act(async () => {
        await vi.advanceTimersByTimeAsync(4000);
      });

      const getRenderCount = () => appRenderCount;
      const resetCounters = () => {
        appRenderCount = 0;
        vi.mocked(invoke).mockClear();
      };

      return { ...view, getRenderCount, resetCounters };
    }

    it('emits zero invoke calls while document.hidden is true and refreshes once on visibilitychange', async () => {
      const { resetCounters } = await mountAndSettleApp();

      // Hide window and reset invoke counter
      act(() => {
        setDocumentHidden(true);
        document.dispatchEvent(new Event('visibilitychange'));
      });
      resetCounters();

      // Simulate 60 seconds while hidden
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });

      expect(vi.mocked(invoke).mock.calls).toHaveLength(0);

      // Return visibility -> triggers one immediate refresh per active interval
      await act(async () => {
        setDocumentHidden(false);
        document.dispatchEvent(new Event('visibilitychange'));
        await Promise.resolve();
      });

      const resumedCommands = vi.mocked(invoke).mock.calls.map(([cmd]) => cmd);
      expect(resumedCommands.filter((c) => c === 'get_storage_stats')).toHaveLength(1);
      expect(resumedCommands.filter((c) => c === 'list_files')).toHaveLength(1);
      expect(resumedCommands.filter((c) => c === 'list_folders')).toHaveLength(1);
      expect(resumedCommands.filter((c) => c === 'get_connection_status')).toHaveLength(1);
      expect(resumedCommands.filter((c) => c === 'get_node_id')).toHaveLength(0);
      expect(resumedCommands.filter((c) => c === 'list_peers')).toHaveLength(0);
    });

    it('causes zero extra App re-renders over a 60-second visible idle window when payloads are unchanged', async () => {
      const { getRenderCount, resetCounters } = await mountAndSettleApp();
      resetCounters();

      // Simulate 60 seconds visible while idle
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });

      const visibleIpcCount = vi.mocked(invoke).mock.calls.length;
      const visibleRenderCount = getRenderCount();

      // Zero extra root App re-renders despite 60s of polling
      expect(visibleRenderCount).toBe(0);
      // Verify duplicate/unused IPCs are absent
      const commands = vi.mocked(invoke).mock.calls.map(([cmd]) => cmd);
      expect(commands.filter((c) => c === 'get_node_id')).toHaveLength(0);
      expect(commands.filter((c) => c === 'list_peers')).toHaveLength(0);
      expect(commands.filter((c) => c === 'get_connection_status')).toHaveLength(2);
      // Baseline was ~182 IPC calls/min (60 stats + 30 files + 30 folders + 20 node_id + 20 peers + 20 conn + 2 60s polls)
      expect(visibleIpcCount).toBeLessThanOrEqual(125);
    });

    it('gates list_files and list_folders polling when switching away from explorer view', async () => {
      const { resetCounters } = await mountAndSettleApp();

      // Switch to Settings view
      const settingsButton = screen.getByTitle('Application Settings');
      await act(async () => {
        fireEvent.click(settingsButton);
        await Promise.resolve();
      });
      resetCounters();

      // Advance 20 seconds while on Settings view
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20_000);
      });

      const settingsCommands = vi.mocked(invoke).mock.calls.map(([cmd]) => cmd);
      expect(settingsCommands.filter((c) => c === 'list_files')).toHaveLength(0);
      expect(settingsCommands.filter((c) => c === 'list_folders')).toHaveLength(0);

      // Switch back to Explorer view -> immediate refresh and polling resumes
      resetCounters();
      const backToExplorerButton = screen.getByTitle('Return to Files Explorer');
      await act(async () => {
        fireEvent.click(backToExplorerButton);
        await Promise.resolve();
      });

      const afterReturnImmediate = vi.mocked(invoke).mock.calls.map(([cmd]) => cmd);
      expect(afterReturnImmediate.filter((c) => c === 'list_files')).toHaveLength(1);
      expect(afterReturnImmediate.filter((c) => c === 'list_folders')).toHaveLength(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(4000);
      });
      const afterReturnPolled = vi.mocked(invoke).mock.calls.map(([cmd]) => cmd);
      expect(afterReturnPolled.filter((c) => c === 'list_files')).toHaveLength(3);
      expect(afterReturnPolled.filter((c) => c === 'list_folders')).toHaveLength(3);
    });

    it('records 60-second idle benchmark metrics (visible explorer, visible settings, hidden)', async () => {
      const { getRenderCount, resetCounters } = await mountAndSettleApp();

      // 1. 60s Visible Explorer
      resetCounters();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
      const visibleExplorerIpc = vi.mocked(invoke).mock.calls.length;
      const visibleExplorerRenders = getRenderCount();

      // 2. 60s Visible Non-Explorer (Settings -> Cache tab)
      await act(async () => {
        fireEvent.click(screen.getByTitle('Application Settings'));
        await Promise.resolve();
      });
      resetCounters();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
      const visibleSettingsIpc = vi.mocked(invoke).mock.calls.length;
      const visibleSettingsRenders = getRenderCount();

      // 3. 60s Hidden Window
      act(() => {
        setDocumentHidden(true);
        document.dispatchEvent(new Event('visibilitychange'));
      });
      resetCounters();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
      const hiddenIpc = vi.mocked(invoke).mock.calls.length;
      const hiddenRenders = getRenderCount();

      console.info(
        JSON.stringify({
          benchmark: '60s-idle-polling',
          baseline: {
            visibleExplorerIpcPerMin: 182,
            hiddenIpcPerMin: 182,
            idleAppRendersPerMin: 60,
          },
          postFix: {
            visibleExplorerIpcPerMin: visibleExplorerIpc,
            visibleExplorerAppRendersPerMin: visibleExplorerRenders,
            visibleSettingsIpcPerMin: visibleSettingsIpc,
            visibleSettingsAppRendersPerMin: visibleSettingsRenders,
            hiddenIpcPerMin: hiddenIpc,
            hiddenAppRendersPerMin: hiddenRenders,
          },
        })
      );

      expect(visibleExplorerRenders).toBe(0);
      expect(visibleSettingsRenders).toBe(0);
      expect(hiddenIpc).toBe(0);
      expect(hiddenRenders).toBe(0);
      expect(visibleSettingsIpc).toBeLessThanOrEqual(65);
    });
  });
});
