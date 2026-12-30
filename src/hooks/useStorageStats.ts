import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { StorageStats } from '../types';
import { useInterval } from './useInterval';
import { areShallowEqual } from '../utils/equality';

export function useStorageStats(intervalMs = 1000) {
  const [stats, setStats] = useState<StorageStats | null>(null);
  const [error, setError] = useState<string | null>(null);
  const statsRef = useRef<StorageStats | null>(null);
  const errorRef = useRef<string | null>(null);
  const mountedRef = useRef<boolean>(true);
  const requestIdRef = useRef<number>(0);
  const appliedIdRef = useRef<number>(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      requestIdRef.current += 1;
    };
  }, []);

  const fetchStats = useCallback(async () => {
    const reqId = ++requestIdRef.current;
    try {
      const data = await invoke<StorageStats>('get_storage_stats');
      if (!mountedRef.current || reqId < appliedIdRef.current) return;
      appliedIdRef.current = reqId;
      if (!areShallowEqual(statsRef.current, data)) {
        statsRef.current = data;
        setStats(data);
      }
      if (errorRef.current !== null) {
        errorRef.current = null;
        setError(null);
      }
    } catch (err: any) {
      if (!mountedRef.current || reqId < appliedIdRef.current) return;
      appliedIdRef.current = reqId;
      const msg = err?.toString() || 'Failed to fetch storage stats';
      if (errorRef.current !== msg) {
        errorRef.current = msg;
        setError(msg);
      }
    }
  }, []);

  useEffect(() => {
    fetchStats();
  }, [fetchStats]);

  useInterval(fetchStats, intervalMs);

  return { stats, error, refetch: fetchStats };
}
