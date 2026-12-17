import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { PeerInfo } from '../types';
import { useInterval } from './useInterval';
import { areArraysEqual, areShallowEqual } from '../utils/equality';

export interface UsePeerStatusOptions {
  pollPeers?: boolean;
}

export function usePeerStatus(intervalMs = 3000, options: UsePeerStatusOptions = {}) {
  const { pollPeers = true } = options;
  const [peers, setPeers] = useState<PeerInfo[]>([]);
  const [nodeId, setNodeId] = useState<string>('');
  const [error, setError] = useState<string | null>(null);
  const nodeIdRef = useRef<string>('');
  const peersRef = useRef<PeerInfo[]>([]);
  const errorRef = useRef<string | null>(null);

  const fetchNodeId = useCallback(async () => {
    try {
      const id = await invoke<string>('get_node_id');
      if (id && nodeIdRef.current !== id) {
        nodeIdRef.current = id;
        setNodeId(id);
      }
    } catch {
      // Node may still be booting up
    }
  }, []);

  const fetchPeers = useCallback(async () => {
    try {
      const data = await invoke<PeerInfo[]>('list_peers');
      if (!areArraysEqual(peersRef.current, data, areShallowEqual)) {
        peersRef.current = data;
        setPeers(data);
      }
      if (errorRef.current !== null) {
        errorRef.current = null;
        setError(null);
      }
    } catch (err: any) {
      const msg = err?.toString() || 'Failed to list peers';
      if (errorRef.current !== msg) {
        errorRef.current = msg;
        setError(msg);
      }
    }
  }, []);

  useEffect(() => {
    let active = true;
    fetchNodeId();
    if (pollPeers) {
      fetchPeers();
    }

    let unlistenReady: (() => void) | undefined;
    listen('iroh-node-ready', () => {
      fetchNodeId();
      if (pollPeers) {
        fetchPeers();
      }
    })
      .then((unlisten) => {
        if (!active) {
          unlisten();
        } else {
          unlistenReady = unlisten;
        }
      })
      .catch(() => {});

    return () => {
      active = false;
      if (unlistenReady) unlistenReady();
    };
  }, [fetchNodeId, fetchPeers, pollPeers]);

  const shouldPoll = pollPeers || !nodeId;

  // Poll get_node_id only until resolved, and list_peers only when enabled
  useInterval(
    async () => {
      const tasks: Promise<void>[] = [];
      if (!nodeIdRef.current) {
        tasks.push(fetchNodeId());
      }
      if (pollPeers) {
        tasks.push(fetchPeers());
      }
      if (tasks.length > 0) {
        await Promise.all(tasks);
      }
    },
    shouldPoll ? intervalMs : null
  );

  return { peers, nodeId, error, refetch: fetchPeers, refetchNodeId: fetchNodeId };
}
