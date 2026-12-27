import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { SoleSeedFile } from '../types';
import { useInterval } from './useInterval';
import { areArraysEqual, areShallowEqual } from '../utils/equality';

export function useSoleSeedFiles(enabled = true) {
  const [soleSeedFiles, setSoleSeedFiles] = useState<SoleSeedFile[]>([]);
  const [isDismissed, setIsDismissed] = useState<boolean>(false);
  const soleSeedFilesRef = useRef<SoleSeedFile[]>([]);
  const mountedRef = useRef<boolean>(true);
  const requestIdRef = useRef<number>(0);

  const fetchSoleSeeds = useCallback(async () => {
    if (!enabled) return;
    const reqId = ++requestIdRef.current;
    try {
      const files = await invoke<SoleSeedFile[]>('get_sole_seed_files');
      if (!mountedRef.current || requestIdRef.current !== reqId) return;
      const next = files || [];
      if (!areArraysEqual(soleSeedFilesRef.current, next, areShallowEqual)) {
        soleSeedFilesRef.current = next;
        setSoleSeedFiles(next);
      }
    } catch (err) {
      console.warn('Failed to fetch sole seed files:', err);
    }
  }, [enabled]);

  useEffect(() => {
    mountedRef.current = true;
    if (!enabled) {
      return () => {
        mountedRef.current = false;
      };
    }
    fetchSoleSeeds();

    let active = true;
    let unlistenSwitched: (() => void) | undefined;
    listen('network-database-switched', () => {
      if (!active) return;
      requestIdRef.current += 1;
      soleSeedFilesRef.current = [];
      setSoleSeedFiles([]);
      setIsDismissed(false);
      fetchSoleSeeds();
    })
      .then((unlisten) => {
        if (!active) {
          unlisten();
        } else {
          unlistenSwitched = unlisten;
        }
      })
      .catch(() => {});

    return () => {
      active = false;
      mountedRef.current = false;
      requestIdRef.current += 1;
      if (unlistenSwitched) unlistenSwitched();
    };
  }, [enabled, fetchSoleSeeds]);

  useInterval(fetchSoleSeeds, enabled ? 60000 : null);

  const dismiss = useCallback(() => {
    setIsDismissed(true);
  }, []);

  return {
    soleSeedFiles,
    isDismissed,
    dismiss,
    refetch: fetchSoleSeeds,
  };
}
