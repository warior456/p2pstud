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

  const fetchSoleSeeds = useCallback(async () => {
    if (!enabled) return;
    try {
      const files = await invoke<SoleSeedFile[]>('get_sole_seed_files');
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
    if (!enabled) return;
    fetchSoleSeeds();

    let active = true;
    let unlistenSwitched: (() => void) | undefined;
    listen('network-database-switched', () => {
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
