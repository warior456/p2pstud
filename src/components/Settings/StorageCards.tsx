import React, { useState, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  HardDrive,
  ShieldCheck,
  Zap,
  FolderOpen,
  Trash,
  Power,
  Laptop,
  Database as DatabaseIcon,
  Sparkles,
  ShieldExclamationPoint,
  RotateCcw,
} from 'lucide-react';
import { StorageStats, BlockedFileRecord } from '../../types';
import { formatGigabytes } from '../../utils/formatters';
import { FormField, RestartRequiredBanner, StatusBanner } from '../ui';
import { useAutoSaveSetting } from '../../hooks/useAutoSaveSetting';
import { SaveStatusPill, combineSaveStatuses } from './SaveStatusPill';
import { useDialog } from '../Modals/DialogProvider';

export interface StorageCardProps {
  stats: StorageStats | null;
  onStatsUpdated?: () => void;
}

export const CacheAllocationCard: React.FC<StorageCardProps> = ({ stats, onStatsUpdated }) => {
  const [actionFeedback, setActionFeedback] = useState<{ msg: string; isError: boolean } | null>(null);
  const sliderGbRef = useRef<number>(5);
  const fullMirrorRef = useRef<boolean>(false);
  const { confirm, dialogHost } = useDialog();

  const sliderSetting = useAutoSaveSetting<number>({
    initialValue: 5,
    debounceMs: 300,
    onSave: async (newGb) => {
      if (fullMirrorRef.current) return;
      const bytes = newGb * 1024 * 1024 * 1024;
      await invoke('set_cache_limit', { bytes, fullMirror: false });
      onStatsUpdated?.();
    },
    formatError: (err) => `Failed to update cache limit: ${String(err)}`,
  });
  sliderGbRef.current = sliderSetting.value;

  const fullMirrorSetting = useAutoSaveSetting<boolean>({
    initialValue: false,
    onSave: async (nextMirror) => {
      fullMirrorRef.current = nextMirror;
      sliderSetting.cancelPending();
      await invoke('set_cache_limit', {
        bytes: nextMirror ? null : sliderGbRef.current * 1024 * 1024 * 1024,
        fullMirror: nextMirror,
      });
      onStatsUpdated?.();
    },
    formatError: (err) => `Failed to toggle full mirror: ${String(err)}`,
  });
  fullMirrorRef.current = fullMirrorSetting.value;

  const autoHostSetting = useAutoSaveSetting<boolean>({
    initialValue: false,
    onSave: async (enabled) => {
      await invoke('set_auto_host_public_files', { enabled });
    },
    formatError: (err) => `Failed to update public auto-hosting: ${String(err)}`,
  });

  useEffect(() => {
    let active = true;
    invoke<string | null>('get_setting', { key: 'auto_host_public_files' })
      .then((val) => {
        if (active) {
          autoHostSetting.syncValue(val === 'true');
        }
      })
      .catch((err) => console.warn('Could not read auto_host_public_files:', err));
    return () => {
      active = false;
    };
  }, [autoHostSetting.syncValue]);

  const lastSyncedQuotaRef = useRef<number | null>(null);
  const lastSyncedMirrorRef = useRef<boolean | null>(null);

  useEffect(() => {
    if (!stats) return;
    if (!fullMirrorSetting.isSaving && lastSyncedMirrorRef.current !== stats.full_mirror) {
      lastSyncedMirrorRef.current = stats.full_mirror;
      fullMirrorSetting.syncValue(stats.full_mirror);
    }
    if (
      !sliderSetting.isSaving &&
      !stats.full_mirror &&
      stats.quota_bytes < 1000 * 1024 * 1024 * 1024 &&
      lastSyncedQuotaRef.current !== stats.quota_bytes
    ) {
      lastSyncedQuotaRef.current = stats.quota_bytes;
      const gb = Math.round(stats.quota_bytes / (1024 * 1024 * 1024));
      sliderSetting.syncValue(Math.max(3, Math.min(50, gb)));
    }
  }, [stats, fullMirrorSetting.isSaving, fullMirrorSetting.syncValue, sliderSetting.isSaving, sliderSetting.syncValue]);

  const handlePurgeCache = async () => {
    const accepted = await confirm({
      title: 'Purge Unpinned Cache',
      message:
        'Are you sure you want to purge unpinned cached blobs? Pinned files and cloud files will remain safe.',
      confirmLabel: 'Purge Cache',
      cancelLabel: 'Cancel',
      variant: 'danger',
    });
    if (accepted) {
      setActionFeedback(null);
      try {
        const freed = await invoke<number>('purge_unpinned_cache');
        const freedMb = (freed / (1024 * 1024)).toFixed(1);
        setActionFeedback({ msg: `Purged unpinned cache! Freed ${freedMb} MB.`, isError: false });
        onStatsUpdated?.();
      } catch (err) {
        setActionFeedback({ msg: `Failed to purge cache: ${String(err)}`, isError: true });
      }
    }
  };

  const handleOpenDataDir = async () => {
    setActionFeedback(null);
    try {
      await invoke('open_data_dir');
    } catch (err) {
      setActionFeedback({ msg: `Failed to open data directory: ${String(err)}`, isError: true });
    }
  };

  const cardStatus = combineSaveStatuses([sliderSetting, fullMirrorSetting, autoHostSetting]);
  const targetHostGb = (sliderSetting.value * 0.8).toFixed(1);

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-5">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div>
          <h3 className="text-sm font-bold text-slate-900">Host-to-Play Cache Allocation</h3>
          <p className="text-xs text-slate-500 mt-0.5">
            Dedicating local disk space seeds course materials to classmates on campus.
          </p>
        </div>
        <SaveStatusPill status={cardStatus.status} error={cardStatus.error} />
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
        <div className="p-4 bg-slate-50 rounded-lg border border-slate-100">
          <div className="text-xs font-medium text-slate-500">Currently Used</div>
          <div className="text-2xl font-bold text-slate-900 mt-1">{formatGigabytes(stats?.used_bytes || 0, 2)} GB</div>
          <div className="text-[11px] text-fg-muted mt-0.5">
            ~{((stats?.used_bytes || 0) / 1_000_000_000).toFixed(2)} decimal GB (binary {formatGigabytes(stats?.used_bytes || 0, 2)} GiB)
          </div>
        </div>
        <div className="p-4 bg-slate-50 rounded-lg border border-slate-100">
          <div className="text-xs font-medium text-slate-500">Pinned (Protected)</div>
          <div className="text-2xl font-bold text-emerald-600 mt-1">{formatGigabytes(stats?.pinned_bytes || 0, 2)} GB</div>
          <div className="text-[11px] text-fg-muted mt-0.5">
            ~{((stats?.pinned_bytes || 0) / 1_000_000_000).toFixed(2)} decimal GB (binary {formatGigabytes(stats?.pinned_bytes || 0, 2)} GiB)
          </div>
        </div>
      </div>

      <div className="p-4 bg-blue-50/70 border border-blue-200 rounded-lg">
        <div className="flex items-center gap-2 text-xs font-semibold text-blue-900">
          <Zap className="w-4 h-4 text-blue-600" />
          <span>Active Cooperative Swarm Seeding (~80% target)</span>
        </div>
        <p className="text-[11px] text-blue-700 mt-1 leading-relaxed">
          Your node actively pre-fetches and hosts course files up to <strong>~{targetHostGb} GB</strong> (80% of quota).
          This ensures unpinned files are seeded across campus so classmates can download them at LAN speeds.
        </p>
      </div>

      <div className="space-y-3 pt-1">
        <FormField
          label="Cache Quota Limit"
          labelClassName="font-semibold text-slate-700"
          labelRight={<span className="font-bold text-blue-600 text-sm">{sliderSetting.value} GB</span>}
          className="space-y-3"
        >
          {(controlProps) => (
            <input
              {...controlProps}
              type="range"
              min="3"
              max="50"
              value={sliderSetting.value}
              disabled={fullMirrorSetting.value || fullMirrorSetting.isSaving}
              onChange={(e) => sliderSetting.setValue(parseInt(e.target.value, 10))}
              className="w-full h-2 bg-slate-200 rounded-lg appearance-none cursor-pointer accent-blue-600 disabled:opacity-50"
            />
          )}
        </FormField>

        <div className="flex justify-between text-[11px] text-fg-muted">
          <span>Min: 3 GB</span>
          <span>Recommended: 5 GB</span>
          <span>50 GB</span>
        </div>
      </div>

      <div className="p-4 bg-slate-50 rounded-lg border border-slate-200 flex items-start gap-3">
        <input
          type="checkbox"
          id="full-mirror"
          checked={fullMirrorSetting.value}
          disabled={fullMirrorSetting.isSaving}
          onChange={() => fullMirrorSetting.setValue(!fullMirrorSetting.value)}
          className="mt-1 h-4 w-4 rounded border-slate-300 text-blue-600 focus:ring-blue-500 cursor-pointer"
        />
        <label htmlFor="full-mirror" className="cursor-pointer">
          <div className="flex items-center gap-1.5 text-xs font-bold text-slate-900">
            <Zap className="w-3.5 h-3.5 text-amber-500 fill-amber-500" />
            Enable Full Mirror Mode
          </div>
          <p className="text-[11px] text-slate-500 mt-0.5">
            Disables the automatic LRU eviction worker and auto-downloads all course workspace blobs locally to provide 100% offline redundancy.
          </p>
        </label>
      </div>

      <div className="p-4 bg-slate-50 rounded-lg border border-slate-200 flex items-start gap-3">
        <input
          type="checkbox"
          id="auto-host-public"
          checked={autoHostSetting.value}
          disabled={autoHostSetting.isSaving}
          onChange={() => autoHostSetting.setValue(!autoHostSetting.value)}
          className="mt-1 h-4 w-4 rounded border-slate-300 text-blue-600 focus:ring-blue-500 cursor-pointer"
        />
        <label htmlFor="auto-host-public" className="cursor-pointer">
          <div className="flex items-center gap-1.5 text-xs font-bold text-slate-900">
            <ShieldCheck className="w-3.5 h-3.5 text-emerald-600" />
            Auto-Seed Public Swarm Files (Zero-Trust Guard)
          </div>
          <p className="text-[11px] text-slate-500 mt-0.5 leading-relaxed">
            When disabled (recommended for public use), background cache auto-fill and scarcity replication only run in password-protected cohorts. In public swarms, files are only cached when you explicitly open, download, or pin them to prevent liability from unvetted content.
          </p>
        </label>
      </div>

      <div className="flex items-center gap-2 text-xs text-slate-600">
        <ShieldCheck className="w-4 h-4 text-emerald-600 shrink-0" />
        <span>Oldest unpinned items are automatically evicted when cache exceeds 90% capacity.</span>
      </div>

      <StatusBanner
        urgency={actionFeedback?.isError ? 'assertive' : 'polite'}
        visible={Boolean(actionFeedback)}
        keepMounted
        className={`p-2.5 rounded-lg text-xs font-medium ${
          actionFeedback?.isError
            ? 'bg-red-50 text-red-700 border border-red-200'
            : 'bg-emerald-50 text-emerald-800 border border-emerald-200'
        }`}
      >
        {actionFeedback?.msg}
      </StatusBanner>

      <div className="pt-3 border-t border-slate-100 flex flex-wrap gap-3">
        <button
          type="button"
          onClick={handleOpenDataDir}
          className="px-3 py-2 bg-slate-100 hover:bg-slate-200 text-slate-700 rounded-lg text-xs font-semibold flex items-center gap-1.5 transition-colors cursor-pointer"
        >
          <FolderOpen className="w-3.5 h-3.5 text-slate-600" />
          Open Data Folder
        </button>

        <button
          type="button"
          onClick={handlePurgeCache}
          className="px-3 py-2 bg-red-50 hover:bg-red-100 text-red-700 rounded-lg text-xs font-semibold flex items-center gap-1.5 transition-colors cursor-pointer"
        >
          <Trash className="w-3.5 h-3.5 text-red-600" />
          Purge Unpinned Cache
        </button>
      </div>
      {dialogHost}
    </div>
  );
};

export const CacheLocationCard: React.FC = () => {
  const [customCacheDirInput, setCustomCacheDirInput] = useState<string>('');
  const [savingCacheDir, setSavingCacheDir] = useState<boolean>(false);
  const [cacheDirFeedback, setCacheDirFeedback] = useState<{ msg: string; isError: boolean } | null>(null);

  useEffect(() => {
    let active = true;
    invoke<string>('get_cache_directory')
      .then((dir) => {
        if (active) {
          setCustomCacheDirInput(dir || '');
        }
      })
      .catch((err) => console.warn('Could not read cache directory:', err));
    return () => {
      active = false;
    };
  }, []);

  const handlePickCacheDir = async () => {
    setSavingCacheDir(true);
    setCacheDirFeedback(null);
    try {
      const picked = await invoke<string | null>('pick_cache_directory');
      if (!picked) {
        return;
      }
      const res = await invoke<string>('set_cache_directory', { path: picked });
      const updatedDir = await invoke<string>('get_cache_directory');
      setCustomCacheDirInput(updatedDir || '');
      setCacheDirFeedback({
        msg: `Storage location updated to: ${res}. Restart app to apply.`,
        isError: false,
      });
    } catch (err) {
      setCacheDirFeedback({ msg: `Failed to update location: ${String(err)}`, isError: true });
    } finally {
      setSavingCacheDir(false);
    }
  };

  const handleResetCacheDir = async () => {
    setSavingCacheDir(true);
    setCacheDirFeedback(null);
    try {
      await invoke<string>('set_cache_directory', { path: '' });
      const updatedDir = await invoke<string>('get_cache_directory');
      setCustomCacheDirInput(updatedDir || '');
      setCacheDirFeedback({
        msg: 'Reset to default location. Restart app to apply.',
        isError: false,
      });
    } catch (err) {
      setCacheDirFeedback({ msg: `Failed to update location: ${String(err)}`, isError: true });
    } finally {
      setSavingCacheDir(false);
    }
  };

  return (
    <div className="bg-white p-5 rounded-xl border border-slate-200 shadow-xs space-y-3">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <HardDrive className="w-4 h-4 text-slate-700" />
          <h3 className="text-sm font-bold text-slate-900">Cache Storage Location</h3>
        </div>
        <span className="text-[10px] font-mono bg-slate-100 text-slate-700 border border-slate-200 px-2 py-0.5 rounded">
          Active Storage Path
        </span>
      </div>
      <p className="text-xs text-slate-500 leading-relaxed">
        Configure where cached course files and seeding chunks are stored on disk (e.g. on a secondary drive or external SSD).
      </p>
      <div className="space-y-2">
        <FormField label="Cache Storage Location" visuallyHiddenLabel>
          {(controlProps) => (
            <div className="flex flex-wrap gap-2">
              <input
                {...controlProps}
                type="text"
                readOnly
                value={customCacheDirInput}
                placeholder="Select a folder via native picker"
                className="flex-1 min-w-[180px] bg-slate-50 border border-slate-300 rounded-lg px-3 py-1.5 text-xs font-mono text-slate-800 placeholder-slate-400 shadow-2xs"
              />
              <button
                type="button"
                onClick={handlePickCacheDir}
                disabled={savingCacheDir}
                className="px-3 py-1.5 bg-blue-600 hover:bg-blue-700 disabled:opacity-50 text-white rounded-lg text-xs font-semibold transition cursor-pointer shadow-2xs"
              >
                {savingCacheDir ? 'Saving...' : 'Choose Folder...'}
              </button>
              <button
                type="button"
                onClick={handleResetCacheDir}
                disabled={savingCacheDir}
                className="px-2.5 py-1.5 bg-slate-100 hover:bg-slate-200 text-slate-700 rounded-lg text-xs font-medium transition cursor-pointer"
                title="Reset to default AppData path"
              >
                Reset Default
              </button>
            </div>
          )}
        </FormField>
        {cacheDirFeedback && !cacheDirFeedback.isError ? (
          <RestartRequiredBanner message={cacheDirFeedback.msg} />
        ) : (
          <StatusBanner
            urgency="assertive"
            visible={Boolean(cacheDirFeedback?.isError)}
            keepMounted
            className="p-2 rounded text-[11px] font-medium bg-red-50 text-red-700 border border-red-200"
          >
            {cacheDirFeedback?.msg}
          </StatusBanner>
        )}
      </div>
    </div>
  );
};

export const DatabaseStorageCard: React.FC<StorageCardProps> = ({ stats, onStatsUpdated }) => {
  const [optimizingDb, setOptimizingDb] = useState<boolean>(false);
  const [dbFeedback, setDbFeedback] = useState<{ msg: string; isError: boolean } | null>(null);

  const handleOptimizeDb = async () => {
    setOptimizingDb(true);
    setDbFeedback(null);
    try {
      const newSizeBytes = await invoke<number>('optimize_database');
      const mb = (newSizeBytes / (1024 * 1024)).toFixed(1);
      setDbFeedback({
        msg: `Database optimized! WAL flushed and truncated. Total DB footprint: ${mb} MB.`,
        isError: false,
      });
      onStatsUpdated?.();
    } catch (err) {
      setDbFeedback({
        msg: `Database optimization failed: ${String(err)}`,
        isError: true,
      });
    } finally {
      setOptimizingDb(false);
    }
  };

  const formatMb = (bytes?: number) => {
    if (!bytes || bytes === 0) return '0.0 MB';
    return (bytes / (1024 * 1024)).toFixed(2) + ' MB';
  };

  return (
    <div className="bg-white p-5 rounded-xl border border-slate-200 shadow-xs space-y-3">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <DatabaseIcon className="w-4 h-4 text-indigo-600" />
          <h3 className="text-sm font-bold text-slate-900">Database & Journal Storage</h3>
        </div>
        <span className="text-[10px] font-mono bg-indigo-50 text-indigo-700 border border-indigo-200 px-2 py-0.5 rounded">
          SQLite WAL
        </span>
      </div>
      <p className="text-xs text-slate-500 leading-relaxed">
        Index metadata, peer discovery timestamps, and tombstone records. Background checkpointing automatically truncates journal files so WAL never inflates disk consumption.
      </p>
      <div className="flex flex-wrap items-center justify-between gap-3 pt-1">
        <div className="flex items-center gap-4 text-xs font-mono text-slate-700">
          <div>
            <span className="text-fg-muted text-[10px] block font-sans">Database File</span>
            <strong>{formatMb(stats?.db_bytes)}</strong>
          </div>
          <div className="h-6 w-px bg-slate-200" />
          <div>
            <span className="text-fg-muted text-[10px] block font-sans">WAL Journal</span>
            <strong className={stats?.wal_bytes && stats.wal_bytes > 50 * 1024 * 1024 ? 'text-amber-600 font-bold' : 'text-slate-700'}>
              {formatMb(stats?.wal_bytes)}
            </strong>
          </div>
        </div>
        <button
          type="button"
          onClick={handleOptimizeDb}
          disabled={optimizingDb}
          className="px-3 py-1.5 bg-indigo-600 hover:bg-indigo-700 disabled:opacity-50 text-white rounded-lg text-xs font-semibold flex items-center gap-1.5 transition cursor-pointer shadow-2xs"
        >
          <Sparkles className="w-3.5 h-3.5" />
          {optimizingDb ? 'Optimizing...' : 'Flush WAL & Optimize Database'}
        </button>
      </div>
      <StatusBanner
        urgency={dbFeedback?.isError ? 'assertive' : 'polite'}
        visible={Boolean(dbFeedback)}
        keepMounted
        className={`p-2 rounded text-[11px] font-medium ${
          dbFeedback?.isError
            ? 'bg-red-50 text-red-700 border border-red-200'
            : 'bg-emerald-50 text-emerald-800 border border-emerald-200'
        }`}
      >
        {dbFeedback?.msg}
      </StatusBanner>
    </div>
  );
};

export const BlockedContentCard: React.FC = () => {
  const [blockedFiles, setBlockedFiles] = useState<BlockedFileRecord[]>([]);
  const [unblockingHash, setUnblockingHash] = useState<string | null>(null);
  const [blockFeedback, setBlockFeedback] = useState<{ msg: string; isError: boolean } | null>(null);

  useEffect(() => {
    let active = true;
    invoke<BlockedFileRecord[]>('list_blocked_files_detailed')
      .then((items) => {
        if (active) {
          setBlockedFiles(Array.isArray(items) ? items : []);
        }
      })
      .catch((err) => console.warn('Could not read blocked files:', err));
    return () => {
      active = false;
    };
  }, []);

  const handleUnblockFile = async (hash: string) => {
    setUnblockingHash(hash);
    setBlockFeedback(null);
    try {
      await invoke('unblock_file', { hash });
      setBlockedFiles((prev) => prev.filter((item) => item.hash !== hash));
      setBlockFeedback({ msg: 'File unblocked and allowed back into workspace sync.', isError: false });
    } catch (err) {
      setBlockFeedback({ msg: `Failed to unblock file: ${String(err)}`, isError: true });
    } finally {
      setUnblockingHash(null);
    }
  };

  return (
    <div className="bg-white p-5 rounded-xl border border-slate-200 shadow-xs space-y-3">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <ShieldExclamationPoint className="w-4 h-4 text-red-600" />
          <h3 className="text-sm font-bold text-slate-900">Locally Blocked Content</h3>
        </div>
        <span className="text-[10px] font-mono bg-red-50 text-red-700 border border-red-200 px-2 py-0.5 rounded">
          {blockedFiles.length} blocked
        </span>
      </div>
      <p className="text-xs text-slate-500 leading-relaxed">
        Hashes you blocked are purged from disk and ignored during P2P catalog sync. Unblock an item here if you want to allow it back into your workspace.
      </p>
      {blockedFiles.length === 0 ? (
        <div className="text-xs text-fg-muted italic py-1">No locally blocked files.</div>
      ) : (
        <div className="space-y-1.5 max-h-40 overflow-y-auto pr-1">
          {blockedFiles.map((item) => (
            <div
              key={item.hash}
              className="flex items-center justify-between gap-2 p-2 bg-slate-50 border border-slate-200 rounded-lg text-xs"
            >
              <div className="min-w-0 flex-1">
                <div className="font-mono text-[11px] text-slate-800 truncate" title={item.hash}>
                  {item.hash.slice(0, 16)}…{item.hash.slice(-8)}
                </div>
                <div className="text-[10px] text-slate-500 truncate">
                  {item.reason || 'user_blocked'} • {new Date(item.blocked_at * 1000).toLocaleDateString()}
                </div>
              </div>
              <button
                type="button"
                onClick={() => handleUnblockFile(item.hash)}
                disabled={unblockingHash === item.hash}
                className="inline-flex items-center gap-1 px-2.5 py-1 bg-white hover:bg-slate-100 text-slate-700 border border-slate-200 rounded-md text-[11px] font-semibold transition cursor-pointer disabled:opacity-50 shrink-0"
              >
                <RotateCcw className="w-3 h-3" />
                {unblockingHash === item.hash ? 'Unblocking...' : 'Unblock'}
              </button>
            </div>
          ))}
        </div>
      )}
      <StatusBanner
        urgency={blockFeedback?.isError ? 'assertive' : 'polite'}
        visible={Boolean(blockFeedback)}
        keepMounted
        className={`p-2 rounded text-[11px] font-medium ${
          blockFeedback?.isError
            ? 'bg-red-50 text-red-700 border border-red-200'
            : 'bg-emerald-50 text-emerald-800 border border-emerald-200'
        }`}
      >
        {blockFeedback?.msg}
      </StatusBanner>
    </div>
  );
};

export const SystemStartupCard: React.FC = () => {
  const autostart = useAutoSaveSetting<boolean>({
    initialValue: false,
    onSave: async (enabled) => {
      await invoke('set_autostart_enabled', { enabled });
    },
    formatError: (err) => `Failed to update autostart setting: ${String(err)}`,
  });

  useEffect(() => {
    let active = true;
    invoke<boolean>('is_autostart_enabled')
      .then((val) => {
        if (active) {
          autostart.syncValue(Boolean(val));
        }
      })
      .catch((err) => console.warn('Could not read autostart status:', err));
    return () => {
      active = false;
    };
  }, [autostart.syncValue]);

  return (
    <div className="bg-white p-5 rounded-xl border border-slate-200 shadow-xs space-y-3">
      <div className="flex items-start justify-between gap-3">
        <div className="flex items-start gap-3">
          <div className="w-9 h-9 rounded-lg bg-indigo-50 text-indigo-600 flex items-center justify-center border border-indigo-200 shrink-0 mt-0.5">
            <Power className="w-4 h-4" />
          </div>
          <div>
            <div className="flex flex-wrap items-center gap-2">
              <h3 className="text-sm font-bold text-slate-900">System Startup</h3>
              <SaveStatusPill status={autostart.status} error={autostart.error} />
            </div>
            <div className="text-xs font-semibold text-slate-700 mt-1">Start on System Boot</div>
            <p className="text-xs text-slate-500 mt-0.5 leading-relaxed">
              Automatically launch P2P Campus Workspace in the background on computer startup (Windows, Linux, macOS) so course materials continue seeding to classmates.
            </p>
          </div>
        </div>
        <label className="relative inline-flex items-center cursor-pointer shrink-0 ml-2 mt-1">
          <input
            type="checkbox"
            aria-label="Start on System Boot"
            checked={autostart.value}
            disabled={autostart.isSaving}
            onChange={() => autostart.setValue(!autostart.value)}
            className="sr-only peer"
          />
          <div className="w-9 h-5 bg-slate-300 focus-ring-peer rounded-full peer peer-checked:after:translate-x-full peer-checked:after:border-white after:content-[''] after:absolute after:top-[2px] after:left-[2px] after:bg-white after:border-slate-300 after:border after:rounded-full after:h-4 after:w-4 after:transition-all peer-checked:bg-indigo-600" />
        </label>
      </div>
      <div className="text-[11px] text-fg-muted pl-12 flex items-center gap-1.5">
        <Laptop className="w-3.5 h-3.5 text-slate-500 shrink-0" />
        <span>Platform support: Windows (Registry Run), Linux (XDG Autostart), macOS (LaunchAgent).</span>
      </div>
    </div>
  );
};
