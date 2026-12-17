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

  const fetchStats = useCallback(async () => {
    try {
      const data = await invoke<StorageStats>('get_storage_stats');
      if (!areShallowEqual(statsRef.current, data)) {
        statsRef.current = data;
        setStats(data);
      }
      if (errorRef.current !== null) {
        errorRef.current = null;
        setError(null);
      }
    } catch (err: any) {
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

