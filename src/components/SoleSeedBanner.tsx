import { useState, useEffect, useCallback, useRef } from 'react';
import { Zap, X } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { SoleSeedFile } from '../types';
import { useInterval } from '../hooks/useInterval';
import { areArraysEqual, areShallowEqual } from '../utils/equality';
import { StatusBanner } from './ui';

interface SoleSeedBannerProps {
  onShowSoleSeeds?: () => void;
}

export function SoleSeedBanner({ onShowSoleSeeds }: SoleSeedBannerProps) {
  const [soleSeedFiles, setSoleSeedFiles] = useState<SoleSeedFile[]>([]);
  const [isDismissed, setIsDismissed] = useState<boolean>(false);
  const soleSeedFilesRef = useRef<SoleSeedFile[]>([]);

  const fetchSoleSeeds = useCallback(async () => {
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
  }, []);

  useEffect(() => {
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
  }, [fetchSoleSeeds]);

  useInterval(fetchSoleSeeds, 60000);

  if (isDismissed || soleSeedFiles.length === 0) {
    return null;
  }

  const count = soleSeedFiles.length;

  return (
    <StatusBanner
      urgency="polite"
      className="bg-amber-50 border-b border-amber-200 px-4 py-2 flex flex-wrap items-center justify-between gap-2 text-xs text-amber-900 shadow-2xs"
    >
      <div className="flex items-center gap-2 min-w-0">
        <Zap className="w-4 h-4 text-amber-600 animate-pulse motion-reduce:animate-none shrink-0" />
        <span className="font-semibold text-amber-900">
          ⚡ You are the only online copy of {count} course {count === 1 ? 'file' : 'files'}. Keep the app running to protect them.
        </span>
      </div>
      <div className="flex items-center gap-2 shrink-0">
        {onShowSoleSeeds && (
          <button
            onClick={onShowSoleSeeds}
            className="px-2.5 py-1 bg-amber-100 hover:bg-amber-200 text-amber-900 border border-amber-300 rounded font-medium text-xs transition cursor-pointer select-none"
          >
            Show Files
          </button>
        )}
        <button
          onClick={() => setIsDismissed(true)}
          className="p-1 hover:bg-amber-200/70 text-amber-800 rounded transition cursor-pointer select-none"
          title="Dismiss alert for this session"
        >
          <X className="w-4 h-4" />
        </button>
      </div>
    </StatusBanner>
  );
}
