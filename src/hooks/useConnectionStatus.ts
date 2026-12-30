import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { StorageStats, ConnectionStatus } from '../types';
import { useInterval } from './useInterval';
import { areShallowEqual } from '../utils/equality';

interface ConnectionState {
  isOnline: boolean;
  peerCount: number;
  relayConnected: boolean;
  relayUrl: string | null;
  disconnectReason: 'no_internet' | 'relay_unreachable' | null;
}

export function useConnectionStatus(intervalMs = 30000) {
  const [state, setState] = useState<ConnectionState>(() => ({
    isOnline: typeof navigator !== 'undefined' ? navigator.onLine : true,
    peerCount: 0,
    relayConnected: true,
    relayUrl: null,
    disconnectReason: null,
  }));
  const stateRef = useRef<ConnectionState>(state);
  stateRef.current = state;
  const mountedRef = useRef<boolean>(true);
  const requestIdRef = useRef<number>(0);

  const updateState = useCallback((updater: (prev: ConnectionState) => ConnectionState) => {
    if (!mountedRef.current) return;
    const next = updater(stateRef.current);
    if (areShallowEqual(stateRef.current, next)) {
      return;
    }
    stateRef.current = next;
    setState(next);
  }, []);

  const checkStatus = useCallback(async () => {
    const reqId = ++requestIdRef.current;
    if (typeof navigator !== 'undefined' && !navigator.onLine) {
      updateState((prev) => ({
        ...prev,
        isOnline: false,
        disconnectReason: 'no_internet',
      }));
      return;
    }

    try {
      const connStatus = await invoke<ConnectionStatus>('get_connection_status');
      if (!mountedRef.current || requestIdRef.current !== reqId) return;
      updateState((prev) => ({
        ...prev,
        peerCount: connStatus.peer_count,
        relayConnected: connStatus.relay_connected,
        relayUrl: connStatus.relay_url || prev.relayUrl,
        isOnline: connStatus.is_online,
        disconnectReason: connStatus.is_online ? null : 'relay_unreachable',
      }));
    } catch {
      if (!mountedRef.current || requestIdRef.current !== reqId) return;
      // Fallback to storage stats if connection status command fails
      try {
        const stats = await invoke<StorageStats>('get_storage_stats');
        if (!mountedRef.current || requestIdRef.current !== reqId) return;
        updateState((prev) => {
          const nextIsOnline = stats.is_online !== undefined ? stats.is_online : prev.isOnline;
          const nextDisconnectReason =
            stats.is_online !== undefined && !stats.is_online
              ? 'relay_unreachable'
              : prev.disconnectReason;
          return {
            ...prev,
            peerCount: stats.peer_count,
            isOnline: nextIsOnline,
            disconnectReason: nextDisconnectReason,
          };
        });
      } catch (err) {
        console.warn('Failed to fetch storage stats connection:', err);
      }
    }
  }, [updateState]);

  useEffect(() => {
    mountedRef.current = true;
    let active = true;

    const handleOnline = () => {
      checkStatus();
    };
    const handleOffline = () => {
      // Invalidate any in-flight status poll so a stale response cannot overwrite offline state
      requestIdRef.current += 1;
      updateState((prev) => ({
        ...prev,
        isOnline: false,
        disconnectReason: 'no_internet',
      }));
    };

    window.addEventListener('online', handleOnline);
    window.addEventListener('offline', handleOffline);

    checkStatus();

    // Listen for real-time connection status events from Rust
    let unlisten: (() => void) | undefined;
    listen<{ online: boolean; peer_count: number }>('connection-status-changed', (event) => {
      if (!active) return;
      // Bump requestId so any earlier in-flight poll cannot overwrite this fresher push event
      requestIdRef.current += 1;
      updateState((prev) => ({
        ...prev,
        isOnline: event.payload.online,
        peerCount: event.payload.peer_count,
        disconnectReason: event.payload.online ? null : 'relay_unreachable',
      }));
    })
      .then((cleanup) => {
        if (!active) {
          cleanup();
        } else {
          unlisten = cleanup;
        }
      })
      .catch(() => {});

    return () => {
      active = false;
      mountedRef.current = false;
      requestIdRef.current += 1;
      window.removeEventListener('online', handleOnline);
      window.removeEventListener('offline', handleOffline);
      if (unlisten) unlisten();
    };
  }, [checkStatus, updateState]);

  useInterval(checkStatus, intervalMs);

  return state;
}
