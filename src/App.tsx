import React, { useState, useEffect, useRef, useMemo, useCallback, lazy, Suspense } from 'react';
import { 
  FolderGit2, 
  Settings, 
  RefreshCw,
  Search,
  Upload,
  FileArchive,
  Wifi,
  Sparkles,
  AlertTriangle,
  X,
  Power,
  Plus,
  Trash2,
  Filter,
  Loader2,
  Menu,
  Lock,
  Globe,
  Pencil,
  Check
} from 'lucide-react';
import { 
  FileEntry, 
  UploadItem, 
  ZipImportSummary, 
  NetworkProfileInfo, 
  NetworkDatabaseInfo,
  ImportProgress,
  UpdateInfo,
  UpdateDownloadProgress,
  ExportPreflightInfo,
  SoleSeedFile,
  isActiveUploadStage,
  getSafeWorkspaceLabel
} from './types';
import { useStorageStats } from './hooks/useStorageStats';
import { usePeerStatus } from './hooks/usePeerStatus';
import { useConnectionStatus } from './hooks/useConnectionStatus';
import { useInterval } from './hooks/useInterval';
import { areFileEntriesEqual, areShallowEqual, areStringArraysEqual } from './utils/equality';
import { Breadcrumbs } from './components/Explorer/Breadcrumbs';
import { FileTree } from './components/Explorer/FileTree';
import { isDangerousFile } from './components/Explorer/FileRow';
import { ViewerErrorBoundary } from './components/Viewers/ViewerErrorBoundary';
import { SettingsWorkbench } from './components/Settings/SettingsWorkbench';
import type { SettingsSectionId } from './components/Settings/settingsRegistry';
import { UploadQueueDrawer } from './components/Explorer/UploadQueueDrawer';
import { TelemetryBar } from './components/Footer/TelemetryBar';
import { readFileBytes } from './utils/readFileBytes';
import { OfflineBanner } from './components/OfflineBanner';
import { SoleSeedBanner } from './components/SoleSeedBanner';
import { FormField, IconButton, ProgressBar, StatusBanner } from './components/ui';
import { ImportingBanner } from './components/ImportingBanner';
import { OnboardingWizard } from './components/Onboarding/OnboardingWizard';
import { ZipImportModal, ZipFileItem } from './components/Explorer/ZipImportModal';
import { SecurityDetailsModal } from './components/Modals/SecurityDetailsModal';
import { ModalDialog } from './components/Modals/ModalDialog';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { isSameNodeId, toCanonicalHexNodeId } from './utils/nodeId';

interface SelectedFileInfo {
  path: string;
  name: string;
  size_bytes: number;
}

interface BlobRecord {
  hash: string;
  name: string | null;
  size_bytes: number;
  last_accessed_at: number;
  is_pinned: boolean;
  owner_node_id: string | null;
  delete_votes?: string[];
  keep_votes?: string[];
  deletion_scheduled_at?: number | null;
  seed_count?: number;
  is_cached?: boolean;
  is_quarantined?: boolean;
  quarantine_expires_at?: number | null;
  quarantine_report_count?: number;
  upvotes?: number;
  downvotes?: number;
  net_rating?: number;
  user_rating?: number | null;
  is_starred?: boolean;
}

type ToastVariant = 'info' | 'success' | 'error';

interface ToastNotification {
  message: string;
  variant: ToastVariant;
}

export interface QuickFilter {
  id: string;
  name: string;
  extensions: string[];
  isCustom?: boolean;
}

const MAX_RETRY_FILE_BYTES = 25 * 1024 * 1024; // 25 MiB per file
const MAX_TOTAL_RETRY_BYTES = 50 * 1024 * 1024; // 50 MiB total across uploadQueue

function getRetainedRetryBytes(queue: UploadItem[], excludeId?: string): number {
  let total = 0;
  for (const item of queue) {
    if (excludeId && item.id === excludeId) continue;
    if (item.retryFile) {
      total += item.retryFile.size;
    } else if (item.retryBytes) {
      total += item.retryBytes.byteLength;
    }
  }
  return total;
}

function canRetainRetryPayload(
  queue: UploadItem[],
  payloadSize: number,
  excludeId?: string
): boolean {
  if (payloadSize > MAX_RETRY_FILE_BYTES) return false;
  return getRetainedRetryBytes(queue, excludeId) + payloadSize <= MAX_TOTAL_RETRY_BYTES;
}

const DEFAULT_QUICK_FILTERS: QuickFilter[] = [
  { id: 'documents', name: 'Documents', extensions: ['.pdf', '.doc', '.docx', '.odt', '.rtf'] },
  { id: 'notes', name: 'Notes', extensions: ['.md', '.txt'] },
  { id: 'code', name: 'Code', extensions: ['.rs', '.ts', '.tsx', '.js', '.jsx', '.py', '.json', '.toml', '.html', '.css', '.c', '.cpp', '.h'] },
  { id: 'archives', name: 'Archives', extensions: ['.zip', '.tar', '.gz', '.7z', '.rar'] },
  { id: 'media', name: 'Media', extensions: ['.png', '.jpg', '.jpeg', '.gif', '.svg', '.webp', '.mp4', '.mp3'] },
];

const loadPdfViewer = () =>
  import('./components/Viewers/PdfViewer').then((module) => ({
    default: module.PdfViewer,
  }));

const loadMarkdownEditor = () =>
  import('./components/Viewers/MarkdownEditor').then((module) => ({
    default: module.MarkdownEditor,
  }));

let LazyPdfViewer = lazy(loadPdfViewer);
let LazyMarkdownEditor = lazy(loadMarkdownEditor);

function ViewerLoadingFallback({ label }: { label: string }) {
  return (
    <div
      role="status"
      aria-live="polite"
      className="flex-1 flex flex-col items-center justify-center gap-2 bg-gray-50 text-gray-500 p-6"
    >
      <Loader2 className="w-8 h-8 animate-spin text-blue-500" />
      <p className="text-sm font-medium">{label}</p>
    </div>
  );
}

export default function App() {
  const [onboardingComplete, setOnboardingComplete] = useState<boolean | null>(null);
  const [showOnboardingModal, setShowOnboardingModal] = useState<boolean>(false);
  const [workspaces, setWorkspaces] = useState<NetworkDatabaseInfo[]>([]);
  const [switchingWorkspaceDb, setSwitchingWorkspaceDb] = useState<string | null>(null);
  const [togglingSyncDb, setTogglingSyncDb] = useState<string | null>(null);
  const [renamingWorkspaceDb, setRenamingWorkspaceDb] = useState<string | null>(null);
  const [renameWorkspaceDraft, setRenameWorkspaceDraft] = useState<string>('');
  const [savingWorkspaceRename, setSavingWorkspaceRename] = useState<boolean>(false);
  const switchingWorkspaceRef = useRef<string | null>(null);
  const workspaceGenRef = useRef<number>(0);
  const [workspaceSwitchNonce, setWorkspaceSwitchNonce] = useState<number>(0);
  const activeWorkspaceRef = useRef<NetworkDatabaseInfo | null>(null);
  const downloadingHashesRef = useRef<Set<string>>(new Set());
  const retryingIdsRef = useRef<Set<string>>(new Set());
  const pendingRetryDismissIdRef = useRef<string | null>(null);
  const zipActionInFlightRef = useRef<boolean>(false);
  const toastTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [paths, setPaths] = useState<string[]>(['Default Network (Open Swarm)']);
  const [files, setFiles] = useState<FileEntry[]>([]);
  const [customFolders, setCustomFolders] = useState<string[]>([]);
  const [uploadQueue, setUploadQueue] = useState<UploadItem[]>([]);
  const uploadQueueRef = useRef<UploadItem[]>([]);
  uploadQueueRef.current = uploadQueue;
  const [selectedHash, setSelectedHash] = useState<string | null>(null);
  const [currentView, setCurrentView] = useState<'explorer' | 'pdf' | 'markdown' | 'settings'>('explorer');
  const [settingsSection, setSettingsSection] = useState<SettingsSectionId>('storage-cache');
  const [settingsSectionNonce, setSettingsSectionNonce] = useState<number>(0);
  const openSettingsSection = useCallback((section: SettingsSectionId) => {
    setCurrentView('settings');
    setSettingsSection(section);
    setSettingsSectionNonce((n) => n + 1);
  }, []);
  const [searchQuery, setSearchQuery] = useState('');
  const [showAllFavorites, setShowAllFavorites] = useState(false);
  const [activeFilterId, setActiveFilterId] = useState<string | null>(null);
  const [customQuickFilters, setCustomQuickFilters] = useState<QuickFilter[]>(() => {
    try {
      const saved = localStorage.getItem('p2pstud_custom_quick_filters');
      return saved ? JSON.parse(saved) : [];
    } catch {
      return [];
    }
  });
  const [showAddFilterModal, setShowAddFilterModal] = useState<boolean>(false);
  const filterNameInputRef = useRef<HTMLInputElement>(null);
  const [newFilterName, setNewFilterName] = useState('');
  const [newFilterExts, setNewFilterExts] = useState('');
  const [pdfData, setPdfData] = useState<Uint8Array | null>(null);
  const [pdfLoading, setPdfLoading] = useState(false);
  const [markdownHash, setMarkdownHash] = useState<string | null>(null);
  const [markdownName, setMarkdownName] = useState<string>('');
  const [viewerRetryKey, setViewerRetryKey] = useState(0);
  const pdfLoadRequestIdRef = useRef(0);
  const [networkProfile, setNetworkProfile] = useState<NetworkProfileInfo | null>(null);
  const [toast, setToast] = useState<ToastNotification | null>(null);
  const [catalogError, setCatalogErrorState] = useState<string | null>(null);
  const catalogErrorRef = useRef<string | null>(null);
  const setCatalogError = useCallback((next: string | null) => {
    if (catalogErrorRef.current !== next) {
      catalogErrorRef.current = next;
      setCatalogErrorState(next);
    }
  }, []);

  const showToast = useCallback(
    (msg: string, durationMs = 5000, variant: ToastVariant = 'info') => {
      if (toastTimerRef.current !== null) {
        clearTimeout(toastTimerRef.current);
        toastTimerRef.current = null;
      }
      setToast({ message: msg, variant });
      if (durationMs > 0) {
        toastTimerRef.current = setTimeout(() => {
          toastTimerRef.current = null;
          setToast(null);
        }, durationMs);
      }
    },
    []
  );

  const dismissToast = useCallback(() => {
    if (toastTimerRef.current !== null) {
      clearTimeout(toastTimerRef.current);
      toastTimerRef.current = null;
    }
    setToast(null);
  }, []);

  const handleNotify = useCallback(
    (message: string, variant: ToastVariant = 'info') => {
      showToast(message, variant === 'error' ? 5000 : 3000, variant);
    },
    [showToast]
  );

  useEffect(() => {
    return () => {
      if (toastTimerRef.current !== null) {
        clearTimeout(toastTimerRef.current);
        toastTimerRef.current = null;
      }
    };
  }, []);

  const fileInputRef = useRef<HTMLInputElement>(null);
  const zipInputRef = useRef<HTMLInputElement>(null);
  const [importingZip, setImportingZip] = useState<boolean>(false);
  const [pendingZipFile, setPendingZipFile] = useState<ZipFileItem | null>(null);
  const [showZipModal, setShowZipModal] = useState<boolean>(false);
  const [selectedHashes, setSelectedHashes] = useState<string[]>([]);
  const [importProgress, setImportProgress] = useState<ImportProgress | null>(null);

  // Auto-updater, network classification, and quit modal states
  const [availableUpdate, setAvailableUpdate] = useState<UpdateInfo | null>(null);
  const [downloadProgress, setDownloadProgress] = useState<UpdateDownloadProgress | null>(null);
  const [isUpdatePending, setIsUpdatePending] = useState<boolean>(false);
  const [isUpdatingNow, setIsUpdatingNow] = useState<boolean>(false);
  const [dismissedNetworkPrompt, setDismissedNetworkPrompt] = useState<boolean>(false);
  const [showQuitModal, setShowQuitModal] = useState<boolean>(false);
  const [securityModalTarget, setSecurityModalTarget] = useState<FileEntry | null>(null);
  const [soleSeedsOnQuit, setSoleSeedsOnQuit] = useState<any[]>([]);
  const [isRefreshing, setIsRefreshing] = useState<boolean>(false);
  const [isVerifyingQuit, setIsVerifyingQuit] = useState<boolean>(false);
  const [isNavDrawerOpen, setIsNavDrawerOpen] = useState<boolean>(false);
  const navToggleRef = useRef<HTMLButtonElement>(null);
  const navCloseButtonRef = useRef<HTMLButtonElement>(null);
  const navDrawerRef = useRef<HTMLElement>(null);
  const [reduceMotion, setReduceMotion] = useState<boolean>(() => {
    try {
      return localStorage.getItem('p2pstud_reduce_motion') === 'true';
    } catch {
      return false;
    }
  });

  useEffect(() => {
    if (reduceMotion) {
      document.documentElement.setAttribute('data-reduce-motion', 'true');
    } else {
      document.documentElement.removeAttribute('data-reduce-motion');
    }
    try {
      localStorage.setItem('p2pstud_reduce_motion', String(reduceMotion));
    } catch (err) {
      console.warn('Could not save reduce motion preference:', err);
    }
  }, [reduceMotion]);

  const closeNavDrawer = useCallback((restoreFocus = true) => {
    setIsNavDrawerOpen((wasOpen) => {
      if (wasOpen && restoreFocus) {
        setTimeout(() => {
          navToggleRef.current?.focus();
        }, 0);
      }
      return false;
    });
  }, []);

  useEffect(() => {
    if (!isNavDrawerOpen) return;

    const focusTarget =
      navCloseButtonRef.current ||
      navDrawerRef.current?.querySelector<HTMLElement>('button, [href], input, select, textarea, [tabindex]:not([tabindex="-1"])');
    focusTarget?.focus();

    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        closeNavDrawer(true);
      }
    };
    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [isNavDrawerOpen, closeNavDrawer]);

  useEffect(() => {
    if (typeof window.matchMedia !== 'function') return;
    const mql = window.matchMedia('(min-width: 768px)');
    const handleChange = (e: MediaQueryListEvent) => {
      if (e.matches) {
        setIsNavDrawerOpen(false);
      }
    };
    if (typeof mql.addEventListener === 'function') {
      mql.addEventListener('change', handleChange);
      return () => mql.removeEventListener('change', handleChange);
    }
    return undefined;
  }, []);

  const { stats, refetch: refetchStats } = useStorageStats();
  const { nodeId } = usePeerStatus(3000, { pollPeers: false });
  const { isOnline, relayConnected, relayUrl, disconnectReason } = useConnectionStatus();

  const filesRef = useRef<FileEntry[]>(files);
  filesRef.current = files;
  const filesByHash = useMemo(() => {
    const map = new Map<string, FileEntry>();
    for (const f of files) {
      map.set(f.hash, f);
    }
    return map;
  }, [files]);
  const filesByHashRef = useRef<Map<string, FileEntry>>(filesByHash);
  filesByHashRef.current = filesByHash;
  const customFoldersRef = useRef<string[]>(customFolders);
  customFoldersRef.current = customFolders;
  const selectedHashesRef = useRef<string[]>(selectedHashes);
  selectedHashesRef.current = selectedHashes;
  const networkProfileRef = useRef<NetworkProfileInfo | null>(networkProfile);
  networkProfileRef.current = networkProfile;

  // Save custom quick filters to localStorage
  useEffect(() => {
    try {
      localStorage.setItem('p2pstud_custom_quick_filters', JSON.stringify(customQuickFilters));
    } catch (err) {
      console.warn('Could not save custom quick filters:', err);
    }
  }, [customQuickFilters]);

  const allQuickFilters = useMemo(() => {
    return [...DEFAULT_QUICK_FILTERS, ...customQuickFilters];
  }, [customQuickFilters]);

  const activeFilter = useMemo(() => {
    return allQuickFilters.find((f) => f.id === activeFilterId) || null;
  }, [allQuickFilters, activeFilterId]);

  const handleAddCustomFilter = (e?: React.FormEvent) => {
    if (e) e.preventDefault();
    const name = newFilterName.trim();
    if (!name) return;
    const exts = newFilterExts
      .split(',')
      .map((s) => s.trim().toLowerCase())
      .filter(Boolean)
      .map((s) => (s.startsWith('.') ? s : `.${s}`));
    if (exts.length === 0) return;

    const newFilter: QuickFilter = {
      id: `custom-${Date.now()}`,
      name,
      extensions: exts,
      isCustom: true,
    };

    setCustomQuickFilters((prev) => [...prev, newFilter]);
    setActiveFilterId(newFilter.id);
    setNewFilterName('');
    setNewFilterExts('');
    setShowAddFilterModal(false);
    showToast(`Added quick filter "${name}"`, 3000);
  };

  const handleDeleteCustomFilter = (filterId: string, filterName: string, e: React.MouseEvent) => {
    e.stopPropagation();
    setCustomQuickFilters((prev) => prev.filter((f) => f.id !== filterId));
    if (activeFilterId === filterId) {
      setActiveFilterId(null);
    }
    showToast(`Removed filter "${filterName}"`, 3000);
  };

  // Listen for backend import progress events
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    listen<ImportProgress>('import-progress', (event) => {
      setImportProgress(event.payload);
      if (event.payload.status === 'completed') {
        loadWorkspaceFiles();
        loadWorkspaceFolders();
        refetchStats();
        setTimeout(() => {
          setImportProgress((curr) => (curr?.status === 'completed' ? null : curr));
        }, 3500);
      }
    })
      .then((unsub) => {
        unlisten = unsub;
      })
      .catch((err) => {
        console.warn('Could not register import-progress listener:', err);
      });

    return () => {
      if (unlisten) unlisten();
    };
  }, []);

  // Check onboarding & pending update status on startup
  useEffect(() => {
    invoke<string | null>('get_setting', { key: 'onboarding_complete' })
      .then((val) => {
        setOnboardingComplete(val === 'true');
      })
      .catch((err) => {
        console.warn('Could not read onboarding status:', err);
        setOnboardingComplete(true); // default to true on error so app stays usable
      });

    invoke<string | null>('get_setting', { key: 'update_pending' })
      .then((val) => {
        if (val === 'true') setIsUpdatePending(true);
      })
      .catch(() => {});

    // Automatically check for application updates on startup & periodically
    const checkForUpdates = async () => {
      if (typeof document !== 'undefined' && document.hidden) return;
      try {
        const update = await invoke<UpdateInfo>('check_app_update', { force: false });
        // The backend clears stale pending state, so mirror both fields directly.
        setIsUpdatePending(Boolean(update?.is_pending));
        if (update && update.update_available && !update.is_pending) {
          setAvailableUpdate(update);
        }
      } catch (err) {
        console.warn('Startup update check failed:', err);
      }
    };
    const updateTimer = setTimeout(checkForUpdates, 3500);
    const updateInterval = setInterval(checkForUpdates, 45 * 60 * 1000);

    return () => {
      clearTimeout(updateTimer);
      clearInterval(updateInterval);
    };
  }, []);

  const loadWorkspaces = useCallback(async (): Promise<NetworkDatabaseInfo[]> => {
    try {
      const list = await invoke<NetworkDatabaseInfo[]>('list_network_databases');
      const normalized = Array.isArray(list) ? list : [];
      setWorkspaces(normalized);
      return normalized;
    } catch (err) {
      console.warn('Failed to load network databases:', err);
      return [];
    }
  }, []);

  const activeWorkspace = useMemo(
    () => workspaces.find((w) => w.is_active) ?? null,
    [workspaces]
  );
  activeWorkspaceRef.current = activeWorkspace;
  const isPrivateWorkspace = Boolean(activeWorkspace && activeWorkspace.network_secret !== '');
  const activeWorkspaceName = getSafeWorkspaceLabel(activeWorkspace);
  const breadcrumbPaths = useMemo(
    () => [activeWorkspaceName, ...paths.slice(1)],
    [activeWorkspaceName, paths]
  );
  const hasActiveTransfer = useMemo(
    () =>
      uploadQueue.some((item) => isActiveUploadStage(item.status)) ||
      importingZip ||
      importProgress?.status === 'importing' ||
      showZipModal ||
      pendingZipFile !== null,
    [uploadQueue, importingZip, importProgress, showZipModal, pendingZipFile]
  );

  useEffect(() => {
    loadWorkspaces();
  }, [loadWorkspaces]);

  // Fetch network profile
  const refreshNetworkProfile = useCallback(async () => {
    try {
      const profile = await invoke<NetworkProfileInfo>('get_network_profile');
      if (!areShallowEqual(networkProfileRef.current, profile)) {
        networkProfileRef.current = profile;
        setNetworkProfile(profile);
      }
    } catch (err) {
      console.warn('Failed to load network profile:', err);
    }
  }, []);

  useEffect(() => {
    refreshNetworkProfile();
    const onFocus = () => refreshNetworkProfile();
    window.addEventListener('focus', onFocus);
    return () => {
      window.removeEventListener('focus', onFocus);
    };
  }, [refreshNetworkProfile]);

  // Low-frequency safety poll (60s), paused when hidden
  useInterval(refreshNetworkProfile, 60000);

  // Listen to background Tauri events (network profile change events, new SSIDs, scarcity replication)
  useEffect(() => {
    let active = true;
    const unlisteners: Array<() => void> = [];
    const trackUnlisten = (promise: Promise<() => void>) => {
      promise.then((un) => {
        if (!active) {
          un();
        } else {
          unlisteners.push(un);
        }
      });
    };

    trackUnlisten(
      listen<NetworkProfileInfo>('network-profile-changed', (e) => {
        setNetworkProfile(e.payload);
      })
    );

    trackUnlisten(
      listen<{ ssid: string }>('network-new-ssid', (e) => {
        refreshNetworkProfile();
        showToast(`Connected to new network: ${e.payload.ssid}`, 5000);
      })
    );

    trackUnlisten(
      listen<{ hash: string }>('scarcity-replicated', () => {
        showToast(`Defended rare file! Cached endangered sole-seed file.`, 5000);
        loadWorkspaceFiles();
        refetchStats();
      })
    );

    trackUnlisten(
      listen('network-database-switched', async () => {
        workspaceGenRef.current += 1;
        const gen = workspaceGenRef.current;
        setWorkspaceSwitchNonce((n) => n + 1);

        // Immediately clear stale workspace items, upload queue, modals, and open viewers so nothing flashes or leaks across workspaces
        filesRef.current = [];
        setFiles([]);
        setCatalogError(null);
        customFoldersRef.current = [];
        setCustomFolders([]);
        uploadQueueRef.current = [];
        setUploadQueue([]);
        pendingRetryDismissIdRef.current = null;
        setShowZipModal(false);
        setPendingZipFile(null);
        setSecurityModalTarget(null);
        setRenamingWorkspaceDb(null);
        setRenameWorkspaceDraft('');
        setSearchQuery('');
        setActiveFilterId(null);
        setShowAllFavorites(false);
        setSelectedHash(null);
        setSelectedHashes([]);
        pdfLoadRequestIdRef.current += 1;
        setPdfData(null);
        setPdfLoading(false);
        setMarkdownHash(null);
        setMarkdownName('');
        setCurrentView((prev) => (prev === 'pdf' || prev === 'markdown' ? 'explorer' : prev));

        const updatedWorkspaces = await loadWorkspaces();
        if (workspaceGenRef.current !== gen) return;

        const nextActive = updatedWorkspaces.find((w) => w.is_active) ?? null;
        activeWorkspaceRef.current = nextActive;
        const nextRootLabel = getSafeWorkspaceLabel(nextActive);
        setPaths([nextRootLabel]);

        loadWorkspaceFiles();
        loadWorkspaceFolders();
        refetchStats();
        refreshNetworkProfile();

        if (nextActive) {
          const modeLabel = nextActive.network_secret ? 'Private' : 'Public';
          showToast(`Switched workspace to ${nextRootLabel} (${modeLabel})`, 4000);
        } else {
          showToast('Switched active workspace', 4000);
        }
      })
    );

    trackUnlisten(
      listen('workspace-sync-updated', () => {
        loadWorkspaces();
      })
    );

    trackUnlisten(
      listen<UpdateInfo>('update-available', (e) => {
        setAvailableUpdate(e.payload);
      })
    );

    trackUnlisten(
      listen<UpdateDownloadProgress>('update-download-progress', (e) => {
        setDownloadProgress(e.payload);
      })
    );

    trackUnlisten(
      listen('update-downloaded', () => {
        setIsUpdatePending(true);
        setDownloadProgress(null);
      })
    );

    trackUnlisten(
      listen('app-quit-requested', async () => {
        try {
          const soleSeeds = await invoke<any[]>('get_sole_seed_files');
          const pending = await invoke<string | null>('get_setting', { key: 'update_pending' });
          const isPending = pending === 'true';

          if ((!soleSeeds || soleSeeds.length === 0) && !isPending) {
            // Not the only one seeding and no update pending: cleanly quit
            await invoke('confirm_app_exit', { installUpdate: false });
          } else {
            // Only one seeding or update pending: open warning popup
            setSoleSeedsOnQuit(soleSeeds || []);
            setIsUpdatePending(isPending);
            setShowQuitModal(true);
          }
        } catch (_) {
          setShowQuitModal(true);
        }
      })
    );

    return () => {
      active = false;
      for (const un of unlisteners) {
        un();
      }
    };
  }, []);

  const loadWorkspaceFiles = useCallback(async () => {
    const gen = workspaceGenRef.current;
    try {
      const records = await invoke<BlobRecord[]>('list_files');
      if (workspaceGenRef.current !== gen) return;
      if (records) {
        const mapped: FileEntry[] = records.map((r) => ({
          name: r.name || `Document-${r.hash.slice(0, 8)}.bin`,
          hash: r.hash,
          size_bytes: r.size_bytes,
          is_dir: false,
          sync_state: downloadingHashesRef.current.has(r.hash)
            ? 'downloading'
            : r.is_pinned
            ? 'pinned'
            : r.is_cached
            ? 'cached'
            : 'cloud_only',
          owner_node_id: r.owner_node_id ? (toCanonicalHexNodeId(r.owner_node_id) || r.owner_node_id) : undefined,
          last_accessed_at: r.last_accessed_at,
          delete_votes: r.delete_votes || [],
          keep_votes: r.keep_votes || [],
          deletion_scheduled_at: r.deletion_scheduled_at ?? undefined,
          seeds_count: r.seed_count ?? 1,
          is_quarantined: r.is_quarantined ?? false,
          quarantine_expires_at: r.quarantine_expires_at ?? null,
          quarantine_report_count: r.quarantine_report_count ?? 0,
          upvotes: r.upvotes ?? 0,
          downvotes: r.downvotes ?? 0,
          net_rating: r.net_rating ?? 0,
          user_rating: r.user_rating === 1 || r.user_rating === -1 ? r.user_rating : 0,
          is_starred: r.is_starred ?? false,
        }));
        setCatalogError(null);
        if (!areFileEntriesEqual(filesRef.current, mapped)) {
          filesRef.current = mapped;
          setFiles(mapped);
        }
        // Drop stale selections for rows that vanished from the catalog.
        if (selectedHashesRef.current.length > 0) {
          const existingHashes = new Set(mapped.map((r) => r.hash));
          if (selectedHashesRef.current.some((h) => !existingHashes.has(h))) {
            setSelectedHashes((prev) => {
              const next = prev.filter((h) => existingHashes.has(h));
              return next.length === prev.length ? prev : next;
            });
          }
        }
      }
    } catch (err) {
      if (workspaceGenRef.current !== gen) return;
      console.warn('Failed to fetch workspace files:', err);
      setCatalogError('Could not load workspace files. Check your connection or try refreshing again.');
    }
  }, []);

  const loadWorkspaceFolders = useCallback(async () => {
    const gen = workspaceGenRef.current;
    try {
      const folders = await invoke<string[]>('list_folders');
      if (workspaceGenRef.current !== gen) return;
      if (folders && Array.isArray(folders) && !areStringArraysEqual(customFoldersRef.current, folders)) {
        customFoldersRef.current = folders;
        setCustomFolders(folders);
      }
    } catch (err) {
      console.warn('Failed to fetch workspace folders:', err);
    }
  }, []);

  const refreshWorkspace = useCallback(async () => {
    await Promise.all([loadWorkspaceFiles(), loadWorkspaceFolders()]);
  }, [loadWorkspaceFiles, loadWorkspaceFolders]);

  useEffect(() => {
    if (currentView === 'explorer') {
      refreshWorkspace();
    }
  }, [currentView, refreshWorkspace]);

  useInterval(refreshWorkspace, currentView === 'explorer' ? 2000 : null);

  const currentPrefix = paths.length > 1 ? paths.slice(1).join('/') + '/' : '';

  const handleUploadSelectedFiles = useCallback(async (selected: SelectedFileInfo[]) => {
    if (!selected || selected.length === 0) return;

    const gen = workspaceGenRef.current;
    const workspaceDbFile = activeWorkspaceRef.current?.db_file;

    const zipFiles = selected.filter((f) => f.name.toLowerCase().endsWith('.zip'));
    const regularFiles = selected.filter((f) => !f.name.toLowerCase().endsWith('.zip'));

    if (zipFiles.length > 0) {
      if (zipFiles.length > 1) {
        showToast(
          `Only one ZIP archive can be processed at a time. Opening "${zipFiles[0].name}" (${zipFiles.length - 1} other archive(s) skipped).`,
          6000
        );
      }
      const zipFile = zipFiles[0];
      setPendingZipFile({
        name: zipFile.name,
        size_bytes: zipFile.size_bytes,
        path: zipFile.path,
      });
      setShowZipModal(true);
    }

    if (regularFiles.length === 0) return;

    const newItems: UploadItem[] = regularFiles.map((f) => ({
      id: `${f.name}-${Date.now()}-${Math.random()}`,
      name: currentPrefix ? `${currentPrefix}${f.name}` : f.name,
      size_bytes: f.size_bytes,
      status: 'preparing',
      workspaceDbFile,
    }));

    setUploadQueue((prev) => [...prev, ...newItems]);

    for (let i = 0; i < regularFiles.length; i++) {
      if (workspaceGenRef.current !== gen) return;
      const f = regularFiles[i];
      const item = newItems[i];
      const targetName = item.name;

      try {
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === item.id ? { ...q, status: 'uploading' } : q))
        );
        await invoke('upload_file_path', { filePath: f.path, targetName });
        if (workspaceGenRef.current !== gen) return;
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === item.id ? { ...q, status: 'completed', error: undefined } : q))
        );
      } catch (err) {
        console.error('Failed to upload file by path:', err);
        if (workspaceGenRef.current !== gen) return;
        setUploadQueue((prev) =>
          prev.map((q) =>
            q.id === item.id ? { ...q, status: 'error', error: String(err) } : q
          )
        );
      }
    }

    if (workspaceGenRef.current !== gen) return;
    await loadWorkspaceFiles();
    refetchStats();
  }, [currentPrefix, loadWorkspaceFiles, refetchStats, showToast]);

  const handleTriggerUpload = useCallback(async () => {
    try {
      const selected = await invoke<SelectedFileInfo[] | null>('pick_files_dialog');
      if (selected && selected.length > 0) {
        await handleUploadSelectedFiles(selected);
      }
    } catch (err) {
      console.warn('Native file picker dialog error, falling back to input:', err);
      fileInputRef.current?.click();
    }
  }, [handleUploadSelectedFiles]);

  const handleUploadFiles = useCallback(async (selectedFiles: FileList | File[]) => {
    if (!selectedFiles || selectedFiles.length === 0) return;

    const gen = workspaceGenRef.current;
    const workspaceDbFile = activeWorkspaceRef.current?.db_file;

    const fileList = Array.from(selectedFiles);
    const zipFiles = fileList.filter((f) => f.name.toLowerCase().endsWith('.zip'));
    const regularFiles = fileList.filter((f) => !f.name.toLowerCase().endsWith('.zip'));

    if (zipFiles.length > 0) {
      if (zipFiles.length > 1) {
        showToast(
          `Only one ZIP archive can be processed at a time. Opening "${zipFiles[0].name}" (${zipFiles.length - 1} other archive(s) skipped).`,
          6000
        );
      }
      const zipFile = zipFiles[0];
      // Lazily read bytes only when the user confirms Unpack / Upload as ZIP (memory-safe & AUDIT-09 compliant).
      setPendingZipFile({
        name: zipFile.name,
        size_bytes: zipFile.size,
        file: zipFile,
      });
      setShowZipModal(true);
    }

    if (regularFiles.length === 0) return;

    const newItems: UploadItem[] = regularFiles.map((f) => ({
      id: `${f.name}-${Date.now()}-${Math.random()}`,
      name: currentPrefix ? `${currentPrefix}${f.name}` : f.name,
      size_bytes: f.size,
      status: 'preparing',
      workspaceDbFile,
    }));

    setUploadQueue((prev) => [...prev, ...newItems]);

    for (let i = 0; i < regularFiles.length; i++) {
      if (workspaceGenRef.current !== gen) return;
      const file = regularFiles[i];
      const item = newItems[i];
      const targetName = item.name;

      try {
        // SECURITY (AUDIT-09): HTML5 drop / <input> files are never pre-approved by native
        // pick_files_dialog, so always stream bytes via upload_file_bytes.
        const buffer = await file.arrayBuffer();
        if (workspaceGenRef.current !== gen) return;
        const bytes = Array.from(new Uint8Array(buffer));
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === item.id ? { ...q, status: 'uploading' } : q))
        );
        await invoke('upload_file_bytes', { name: targetName, data: bytes });
        if (workspaceGenRef.current !== gen) return;

        setUploadQueue((prev) =>
          prev.map((q) =>
            q.id === item.id
              ? { ...q, status: 'completed', error: undefined, retryFile: undefined, retryBytes: undefined }
              : q
          )
        );
      } catch (err) {
        console.error('Failed to upload file:', err);
        if (workspaceGenRef.current !== gen) return;
        setUploadQueue((prev) =>
          prev.map((q) => {
            if (q.id !== item.id) return q;
            const retainFile = canRetainRetryPayload(prev, file.size, item.id) ? file : undefined;
            return {
              ...q,
              status: 'error',
              error: String(err),
              retryFile: retainFile,
              retryBytes: undefined,
            };
          })
        );
      }
    }

    if (fileInputRef.current && zipFiles.length === 0) {
      fileInputRef.current.value = '';
    }

    if (workspaceGenRef.current !== gen) return;
    await loadWorkspaceFiles();
    refetchStats();
  }, [currentPrefix, loadWorkspaceFiles, refetchStats, showToast]);

  const handleFileInputChange = async (e: React.ChangeEvent<HTMLInputElement>) => {
    if (e.target.files && e.target.files.length > 0) {
      const dismissId = pendingRetryDismissIdRef.current;
      pendingRetryDismissIdRef.current = null;
      if (dismissId) {
        setUploadQueue((prev) => prev.filter((q) => q.id !== dismissId));
      }
      await handleUploadFiles(e.target.files);
    }
  };

  const handleTriggerZipImport = async () => {
    try {
      const selected = await invoke<SelectedFileInfo | null>('pick_zip_dialog');
      if (selected) {
        setPendingZipFile({
          name: selected.name,
          size_bytes: selected.size_bytes,
          path: selected.path,
        });
        setShowZipModal(true);
      }
    } catch (err) {
      console.warn('Native ZIP dialog error, falling back to input:', err);
      zipInputRef.current?.click();
    }
  };

  const handleZipInputChange = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    if (!file) return;
    // Lazily read bytes only when user confirms Unpack / Upload as ZIP (memory-safe & AUDIT-09 compliant).
    setPendingZipFile({
      name: file.name,
      size_bytes: file.size,
      file,
    });
    setShowZipModal(true);
  };

  const handleExecuteZipUnpack = async () => {
    if (!pendingZipFile || zipActionInFlightRef.current) return;
    zipActionInFlightRef.current = true;
    const gen = workspaceGenRef.current;
    const target = pendingZipFile;
    setShowZipModal(false);
    setImportingZip(true);
    setImportProgress({
      archive_name: target.name,
      current_entry: 0,
      total_entries: 0,
      bytes_processed: 0,
      total_bytes: target.size_bytes || 0,
      current_file: 'Reading archive entries...',
      bytes_per_sec: 0,
      status: 'importing',
    });

    try {
      const targetFolder = currentPrefix.replace(/\/$/, '') || null;
      let summary: ZipImportSummary;

      // Only use paths explicitly approved via pick_zip_dialog / pick_files_dialog (AUDIT-09).
      if (target.path) {
        // High-performance streaming disk import for multi-GB ZIPs (BufReader, zero webview RAM)
        summary = await invoke<ZipImportSummary>('import_zip_file', {
          filePath: target.path,
          targetFolder,
        });
      } else if (target.file) {
        const buffer = await target.file.arrayBuffer();
        const bytes = Array.from(new Uint8Array(buffer));
        summary = await invoke<ZipImportSummary>('import_zip_bytes', {
          data: bytes,
          targetFolder,
        });
      } else if (target.data) {
        const bytes = Array.from(target.data);
        summary = await invoke<ZipImportSummary>('import_zip_bytes', {
          data: bytes,
          targetFolder,
        });
      } else {
        throw new Error('No valid ZIP file target provided');
      }

      if (workspaceGenRef.current !== gen) return;
      const mb = (summary.total_bytes / (1024 * 1024)).toFixed(2);
      let msg = `Successfully imported ${summary.files_imported} file(s) (${mb} MB) from ${target.name}.`;
      if (summary.errors && summary.errors.length > 0) {
        msg += `\n\n${summary.errors.length} file(s) skipped:\n` + summary.errors.slice(0, 3).join('\n');
      }
      showToast(msg, 7000);
      setImportProgress({
        archive_name: target.name,
        current_entry: summary.files_imported,
        total_entries: summary.files_imported,
        bytes_processed: summary.total_bytes,
        total_bytes: summary.total_bytes,
        current_file: 'Completed',
        bytes_per_sec: 0,
        status: 'completed',
      });
      await loadWorkspaceFiles();
      await loadWorkspaceFolders();
      refetchStats();
      setTimeout(() => {
        setImportProgress((curr) => (curr?.status === 'completed' ? null : curr));
      }, 3500);
    } catch (err) {
      setImportProgress({
        archive_name: target.name,
        current_entry: 0,
        total_entries: 0,
        bytes_processed: 0,
        total_bytes: 0,
        current_file: '',
        bytes_per_sec: 0,
        status: 'error',
        error: String(err),
      });
      setTimeout(() => {
        setImportProgress((curr) => (curr?.status === 'error' ? null : curr));
      }, 5000);
      alert(`ZIP import failed: ${err}`);
    } finally {
      zipActionInFlightRef.current = false;
      setImportingZip(false);
      setPendingZipFile(null);
      if (zipInputRef.current) {
        zipInputRef.current.value = '';
      }
      if (fileInputRef.current) {
        fileInputRef.current.value = '';
      }
    }
  };

  const handleExecuteUploadAsZip = async () => {
    if (!pendingZipFile || zipActionInFlightRef.current) return;
    zipActionInFlightRef.current = true;
    const gen = workspaceGenRef.current;
    const workspaceDbFile = activeWorkspaceRef.current?.db_file;
    const target = pendingZipFile;
    setShowZipModal(false);
    const targetName = currentPrefix ? `${currentPrefix}${target.name}` : target.name;
    const queueId = `${target.name}-${Date.now()}-${Math.random()}`;

    setUploadQueue((prev) => [
      ...prev,
      {
        id: queueId,
        name: targetName,
        size_bytes: target.size_bytes || 0,
        status: 'preparing',
        workspaceDbFile,
      },
    ]);

    try {
      // Only use paths explicitly approved via pick_zip_dialog / pick_files_dialog (AUDIT-09).
      if (target.path) {
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === queueId ? { ...q, status: 'uploading' } : q))
        );
        await invoke('upload_file_path', { filePath: target.path, targetName });
      } else if (target.file) {
        const buffer = await target.file.arrayBuffer();
        if (workspaceGenRef.current !== gen) return;
        const bytes = Array.from(new Uint8Array(buffer));
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === queueId ? { ...q, status: 'uploading' } : q))
        );
        await invoke('upload_file_bytes', { name: targetName, data: bytes });
      } else if (target.data) {
        const bytes = Array.from(target.data);
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === queueId ? { ...q, status: 'uploading' } : q))
        );
        await invoke('upload_file_bytes', { name: targetName, data: bytes });
      } else {
        throw new Error('No upload source is available for this archive.');
      }

      if (workspaceGenRef.current !== gen) return;
      setUploadQueue((prev) =>
        prev.map((q) =>
          q.id === queueId
            ? { ...q, status: 'completed', error: undefined, retryFile: undefined, retryBytes: undefined }
            : q
        )
      );
      showToast(`Uploaded archive "${target.name}" as single file.`, 5000);
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Failed to upload archive as single file:', err);
      if (workspaceGenRef.current === gen) {
        setUploadQueue((prev) =>
          prev.map((q) => {
            if (q.id !== queueId) return q;
            let retryFile: File | undefined;
            let retryBytes: Uint8Array | undefined;
            if (!target.path) {
              if (target.file) {
                retryFile = canRetainRetryPayload(prev, target.file.size, queueId)
                  ? target.file
                  : undefined;
              } else if (target.data) {
                retryBytes = canRetainRetryPayload(prev, target.data.byteLength, queueId)
                  ? target.data
                  : undefined;
              }
            }
            return {
              ...q,
              status: 'error',
              error: String(err),
              retryFile,
              retryBytes,
            };
          })
        );
      }
    } finally {
      zipActionInFlightRef.current = false;
      setPendingZipFile(null);
      if (zipInputRef.current) {
        zipInputRef.current.value = '';
      }
      if (fileInputRef.current) {
        fileInputRef.current.value = '';
      }
    }
  };

  const handleExportFolderZip = useCallback(async (folderNameOrPath: string) => {
    try {
      const virtualPath = currentPrefix ? `${currentPrefix}${folderNameOrPath}` : folderNameOrPath;
      const preflight = await invoke<ExportPreflightInfo>('export_folder_zip_preflight', {
        virtualPath,
      });

      if (preflight.locally_available === 0 && preflight.needs_download === 0) {
        alert(`Folder "${folderNameOrPath}" contains no files to export.`);
        return;
      }

      if (preflight.needs_download > 0) {
        const total = preflight.locally_available + preflight.needs_download;
        const proceed = window.confirm(
          `Export folder "${folderNameOrPath}" (${total} files total):\n\n` +
          `• ${preflight.locally_available} file(s) are cached locally.\n` +
          `• ${preflight.needs_download} file(s) must be downloaded from swarm peers.\n\n` +
          `Do you want to proceed with downloading and exporting?`
        );
        if (!proceed) return;
      }

      const defaultName = `${folderNameOrPath.replace(/[\/\\]/g, '_')}_export.zip`;
      const savePath = await invoke<string | null>('pick_folder_export_save_dialog', {
        defaultName,
      });

      if (!savePath) return;

      const unlistenExportProgress = await listen<{ done: number; total: number }>(
        'export-progress',
        (event) => {
          showToast(
            `Exporting "${folderNameOrPath}" to ZIP archive... (${event.payload.done}/${event.payload.total})`,
            0
          );
        }
      );
      try {
        showToast(`Exporting "${folderNameOrPath}" to ZIP archive...`, 0);
        await invoke('export_folder_zip', {
          virtualPath,
          destPath: savePath,
        });
        showToast(`Successfully exported folder to:\n${savePath}`, 7000);
      } finally {
        unlistenExportProgress();
      }
    } catch (err) {
      console.error('Failed to export folder ZIP:', err);
      alert(`Folder export failed: ${err}`);
    }
  }, [currentPrefix, showToast]);

  const handleClassifyNetwork = async (ssid: string, profile: 'campus' | 'trusted') => {
    try {
      await invoke('add_ssid_rule', { ssid, profile });
      await refreshNetworkProfile();
      showToast(`Network "${ssid}" classified as ${profile === 'campus' ? 'Campus Stealth' : 'Trusted'}.`, 5000);
    } catch (err) {
      alert(`Failed to save network rule: ${err}`);
    }
  };

  const handleApplyUpdateOnRestart = async () => {
    try {
      showToast('Downloading update package...', 0);
      await invoke('download_app_update');
      setIsUpdatePending(true);
      setAvailableUpdate(null);
      setDownloadProgress(null);
      showToast('Update downloaded! It will install when you restart or update.', 6000);
    } catch (err) {
      setDownloadProgress(null);
      showToast(`Failed to stage update: ${err}`, 6000);
    }
  };

  const handleUpdateAndRestartNow = async () => {
    try {
      setIsUpdatingNow(true);
      showToast('Downloading update package...', 0);
      await invoke('download_app_update');
      showToast('Download verified! Applying update...', 0);
      setIsUpdatePending(true);
      setDownloadProgress(null);
      await invoke('confirm_app_exit', { installUpdate: true });
    } catch (err) {
      setDownloadProgress(null);
      showToast(`Failed to apply update: ${err}`, 6000);
    } finally {
      setIsUpdatingNow(false);
    }
  };

  const handleDismissUpdateToast = async () => {
    setAvailableUpdate(null);
    try {
      await invoke('dismiss_app_update');
    } catch (_) {}
  };

  const handleRequestQuit = async () => {
    try {
      setIsVerifyingQuit(true);
      const soleSeeds = await invoke<any[]>('get_sole_seed_files');
      const pending = await invoke<string | null>('get_setting', { key: 'update_pending' });
      const isPending = pending === 'true';
      setIsVerifyingQuit(false);

      if ((!soleSeeds || soleSeeds.length === 0) && !isPending) {
        // Not sole seeder: cleanly exit immediately
        await invoke('confirm_app_exit', { installUpdate: false });
      } else {
        // Only one seeding: display warning confirmation popup
        setSoleSeedsOnQuit(soleSeeds || []);
        setIsUpdatePending(isPending);
        setShowQuitModal(true);
      }
    } catch (_) {
      setIsVerifyingQuit(false);
      await invoke('confirm_app_exit', { installUpdate: false });
    }
  };

  const handleMinimizeToTray = async () => {
    setShowQuitModal(false);
    try {
      await invoke('hide_main_window');
    } catch (_) {}
  };

  const handleConfirmExit = async (installUpdate: boolean) => {
    setShowQuitModal(false);
    try {
      await invoke('confirm_app_exit', { installUpdate });
    } catch (_) {}
  };

  const handleCancelZipModal = () => {
    setShowZipModal(false);
    setPendingZipFile(null);
    if (zipInputRef.current) {
      zipInputRef.current.value = '';
    }
    if (fileInputRef.current) {
      fileInputRef.current.value = '';
    }
  };

  const handleCreateFolder = useCallback(async () => {
    const folderName = prompt('Enter folder name:');
    if (!folderName || !folderName.trim()) return;
    const cleanName = folderName.trim().replace(/[\/\\]/g, '-');
    const fullFolderPath = currentPrefix ? `${currentPrefix}${cleanName}` : cleanName;

    try {
      await invoke('create_folder', { folderPath: fullFolderPath });
      setCustomFolders((prev) => (prev.includes(fullFolderPath) ? prev : [...prev, fullFolderPath]));
      await loadWorkspaceFiles();
    } catch (err) {
      console.error('Failed to create folder:', err);
      alert(`Failed to create folder: ${err}`);
    }
  }, [currentPrefix, loadWorkspaceFiles]);

  const handleDeleteFolder = useCallback(async (folderName: string) => {
    const targetFolder = currentPrefix ? `${currentPrefix}${folderName}` : folderName;
    const targetPrefix = `${targetFolder}/`;
    const containedFiles = filesRef.current.filter(
      (f) => f.name === targetFolder || f.name.startsWith(targetPrefix)
    );

    // Deleting a folder must never remove other students' uploads.
    const foreignFiles = containedFiles.filter(
      (f) => f.owner_node_id && !isSameNodeId(f.owner_node_id, nodeId)
    );
    if (foreignFiles.length > 0) {
      showToast(
        `Cannot delete "${folderName}": it contains ${foreignFiles.length} file(s) uploaded by other peers. Only their owner can remove them.`,
        8000
      );
      return;
    }

    if (containedFiles.length > 0) {
      if (!confirm(`Folder "${folderName}" contains ${containedFiles.length} file(s).\n\nAre you sure you want to permanently delete this folder and all ${containedFiles.length} file(s) inside it?`)) {
        return;
      }
    } else {
      if (!confirm(`Are you sure you want to delete folder "${folderName}"?`)) return;
    }

    try {
      await invoke('delete_folder', { folderPath: targetFolder, recursive: true });
      setCustomFolders((prev) => prev.filter((f) => f !== targetFolder && !f.startsWith(targetPrefix)));
      setFiles((prev) => prev.filter((f) => f.name !== targetFolder && !f.name.startsWith(targetPrefix)));
      setPaths((prev) =>
        prev.length > 1 && prev[prev.length - 1] === folderName ? prev.slice(0, -1) : prev
      );
      await loadWorkspaceFiles();
      await loadWorkspaceFolders();
      refetchStats();
    } catch (err) {
      showToast(`Failed to delete folder: ${err}`, 8000);
    }
  }, [currentPrefix, nodeId, loadWorkspaceFiles, loadWorkspaceFolders, refetchStats, showToast]);

  const handleNavigateFolder = useCallback((folderName: string) => {
    setPaths((prev) => [...prev, folderName]);
    setSelectedHash(null);
    setSelectedHashes([]);
  }, []);

  const handleNavigateBreadcrumbs = (index: number) => {
    if (index === -1) {
      setPaths([activeWorkspaceName]);
    } else {
      setPaths(breadcrumbPaths.slice(0, index + 1));
    }
    setSelectedHash(null);
    setSelectedHashes([]);
    setCurrentView('explorer');
  };

  const handleSwitchWorkspace = useCallback(
    async (workspace: NetworkDatabaseInfo) => {
      if (switchingWorkspaceRef.current !== null || togglingSyncDb !== null) return;

      const hasActiveUpload =
        uploadQueueRef.current.some((item) => isActiveUploadStage(item.status)) ||
        importingZip ||
        importProgress?.status === 'importing' ||
        showZipModal ||
        pendingZipFile !== null;

      if (hasActiveUpload) {
        showToast(
          'Cannot switch workspaces while an upload or import is in progress. Please wait for it to finish.',
          5000
        );
        return;
      }

      const dbKey = workspace.db_file || '__default__';
      switchingWorkspaceRef.current = dbKey;
      setSwitchingWorkspaceDb(dbKey);
      try {
        await invoke('switch_network_database', { secret: workspace.network_secret });
        setCurrentView('explorer');
        closeNavDrawer(true);
        await loadWorkspaces();
      } catch (err) {
        showToast(`Failed to switch workspace: ${err}`, 6000);
      } finally {
        switchingWorkspaceRef.current = null;
        setSwitchingWorkspaceDb(null);
      }
    },
    [
      togglingSyncDb,
      importingZip,
      importProgress,
      showZipModal,
      pendingZipFile,
      closeNavDrawer,
      loadWorkspaces,
      showToast,
    ]
  );

  const handleToggleWorkspaceSync = useCallback(
    async (workspace: NetworkDatabaseInfo) => {
      if (workspace.is_active || togglingSyncDb !== null || switchingWorkspaceRef.current !== null) return;
      const nextEnabled = !(workspace.sync_enabled ?? workspace.is_active);
      const dbKey = workspace.db_file || '__default__';
      const safeLabel = getSafeWorkspaceLabel(workspace);
      setTogglingSyncDb(dbKey);
      try {
        const updated = await invoke<NetworkDatabaseInfo[]>('set_workspace_sync_enabled', {
          secret: workspace.network_secret,
          enabled: nextEnabled,
        });
        if (Array.isArray(updated)) {
          setWorkspaces(updated);
        } else {
          await loadWorkspaces();
        }
        showToast(
          nextEnabled
            ? `Background sync enabled for ${safeLabel}`
            : `Background sync paused for ${safeLabel}`,
          4000
        );
      } catch (err) {
        showToast(`Failed to update workspace sync: ${err}`, 6000);
      } finally {
        setTogglingSyncDb(null);
      }
    },
    [togglingSyncDb, loadWorkspaces, showToast]
  );

  const handleStartRenameWorkspace = useCallback((workspace: NetworkDatabaseInfo) => {
    if (!workspace.network_secret) return;
    const dbKey = workspace.db_file || '__default__';
    setRenamingWorkspaceDb(dbKey);
    setRenameWorkspaceDraft(workspace.custom_name ?? '');
  }, []);

  const handleCancelRenameWorkspace = useCallback(() => {
    setRenamingWorkspaceDb(null);
    setRenameWorkspaceDraft('');
  }, []);

  const handleSaveRenameWorkspace = useCallback(
    async (workspace: NetworkDatabaseInfo) => {
      if (!workspace.network_secret || savingWorkspaceRename) return;
      setSavingWorkspaceRename(true);
      try {
        const updated = await invoke<NetworkDatabaseInfo[]>('set_workspace_name', {
          secret: workspace.network_secret,
          name: renameWorkspaceDraft,
        });
        if (Array.isArray(updated)) {
          setWorkspaces(updated);
        } else {
          await loadWorkspaces();
        }
        const trimmed = renameWorkspaceDraft.trim();
        setRenamingWorkspaceDb(null);
        setRenameWorkspaceDraft('');
        showToast(
          trimmed ? `Renamed workspace to "${trimmed}"` : 'Reset workspace name to default',
          4000
        );
      } catch (err) {
        showToast(`Failed to rename workspace: ${err}`, 6000);
      } finally {
        setSavingWorkspaceRename(false);
      }
    },
    [savingWorkspaceRename, renameWorkspaceDraft, loadWorkspaces, showToast]
  );

  const handleNavigateUp = useCallback(() => {
    setPaths((prev) => (prev.length > 1 ? prev.slice(0, -1) : prev));
    setSelectedHash(null);
    setSelectedHashes([]);
  }, []);

  const handleDismissUpload = (id: string) => {
    if (pendingRetryDismissIdRef.current === id) {
      pendingRetryDismissIdRef.current = null;
    }
    setUploadQueue((prev) => prev.filter((item) => item.id !== id));
  };

  const handleRetryUpload = useCallback(async (id: string) => {
    if (retryingIdsRef.current.has(id)) return;
    const item = uploadQueueRef.current.find((q) => q.id === id);
    if (!item || item.status !== 'error') return;

    const currentDbFile = activeWorkspaceRef.current?.db_file;
    if (item.workspaceDbFile && item.workspaceDbFile !== currentDbFile) {
      showToast(
        'Cannot retry upload from a different workspace. Switch back to the original workspace or re-upload the file here.',
        6000
      );
      return;
    }

    retryingIdsRef.current.add(id);
    const gen = workspaceGenRef.current;

    try {
      if (item.retryFile || item.retryBytes) {
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === id ? { ...q, status: 'preparing', error: undefined } : q))
        );

        try {
          let bytes: number[];
          if (item.retryFile) {
            const buffer = await item.retryFile.arrayBuffer();
            if (workspaceGenRef.current !== gen) return;
            bytes = Array.from(new Uint8Array(buffer));
          } else {
            bytes = Array.from(item.retryBytes!);
          }

          setUploadQueue((prev) =>
            prev.map((q) => (q.id === id ? { ...q, status: 'uploading' } : q))
          );
          await invoke('upload_file_bytes', { name: item.name, data: bytes });
          if (workspaceGenRef.current !== gen) return;

          setUploadQueue((prev) =>
            prev.map((q) =>
              q.id === id
                ? { ...q, status: 'completed', error: undefined, retryFile: undefined, retryBytes: undefined }
                : q
            )
          );
          await loadWorkspaceFiles();
          refetchStats();
        } catch (err) {
          console.error('Retry upload failed:', err);
          if (workspaceGenRef.current !== gen) return;
          setUploadQueue((prev) =>
            prev.map((q) => {
              if (q.id !== id) return q;
              const payloadSize = q.retryFile
                ? q.retryFile.size
                : q.retryBytes
                ? q.retryBytes.byteLength
                : 0;
              const keepPayload = payloadSize > 0 && canRetainRetryPayload(prev, payloadSize, id);
              return {
                ...q,
                status: 'error',
                error: String(err),
                retryFile: keepPayload ? q.retryFile : undefined,
                retryBytes: keepPayload && !q.retryFile ? q.retryBytes : undefined,
              };
            })
          );
        }
        return;
      }

      // Native path uploads consume their one-time AUDIT-09 approval token on the first attempt;
      // re-open the native picker so the student can re-select the file without weakening path security.
      try {
        const selected = await invoke<SelectedFileInfo[] | null>('pick_files_dialog');
        if (workspaceGenRef.current !== gen) return;
        if (selected && selected.length > 0) {
          setUploadQueue((prev) => prev.filter((q) => q.id !== id));
          await handleUploadSelectedFiles(selected);
        }
      } catch (err) {
        console.warn('Native file picker dialog error during retry, falling back to input:', err);
        if (workspaceGenRef.current !== gen) return;
        pendingRetryDismissIdRef.current = id;
        fileInputRef.current?.click();
      }
    } finally {
      retryingIdsRef.current.delete(id);
    }
  }, [handleUploadSelectedFiles, loadWorkspaceFiles, refetchStats, showToast]);

  const handleClearUploadQueue = () => {
    pendingRetryDismissIdRef.current = null;
    setUploadQueue([]);
  };

  const handleToggleSelectHash = useCallback((hash: string) => {
    setSelectedHashes((prev) => {
      const next = new Set(prev);
      if (next.has(hash)) {
        next.delete(hash);
      } else {
        next.add(hash);
      }
      return Array.from(next);
    });
  }, []);

  const handleSetSelectedHashes = useCallback((hashes: string[]) => {
    setSelectedHashes(hashes);
  }, []);

  const handleClearSelection = useCallback(() => {
    setSelectedHashes((prev) => (prev.length === 0 ? prev : []));
  }, []);

  const handleDownload = useCallback(async (hash: string) => {
    if (downloadingHashesRef.current.has(hash)) return;
    const file = filesByHashRef.current.get(hash);
    if (!file) return;

    downloadingHashesRef.current.add(hash);
    setFiles((prev) => {
      const next = prev.map((f) =>
        f.hash === hash ? { ...f, sync_state: 'downloading' as const, download_progress: undefined } : f
      );
      filesRef.current = next;
      return next;
    });

    try {
      const savedPath = await invoke<string>('download_file_to_downloads', {
        hash,
        fileName: file.name,
      });
      showToast(`Saved "${file.name}" to ${savedPath}`, 7000);
      refetchStats();
    } catch (err) {
      console.error('Download error:', err);
      showToast(`Download failed for "${file.name}": ${err}`, 6000);
    } finally {
      downloadingHashesRef.current.delete(hash);
      await loadWorkspaceFiles();
    }
  }, [refetchStats, loadWorkspaceFiles, showToast]);

  const handleBatchDelete = useCallback(async (hashes: string[]) => {
    if (!hashes || hashes.length === 0) return;
    const byHash = filesByHashRef.current;
    const seen = new Set<string>();
    const selectedList: FileEntry[] = [];
    for (const h of hashes) {
      if (seen.has(h)) continue;
      seen.add(h);
      const file = byHash.get(h);
      if (file) selectedList.push(file);
    }
    const owned = selectedList.filter((f) => isSameNodeId(f.owner_node_id, nodeId));
    const community = selectedList.filter((f) => !isSameNodeId(f.owner_node_id, nodeId));

    let confirmMsg = '';
    if (owned.length > 0 && community.length > 0) {
      confirmMsg = `You selected ${hashes.length} file(s):\n- ${owned.length} owned file(s) will be PERMANENTLY DELETED.\n- ${community.length} community file(s) will receive your DELETE VOTE.\n\nProceed?`;
    } else if (owned.length > 0) {
      confirmMsg = `Are you sure you want to delete ${owned.length} file(s) owned by you?\n\nThis will remove them from the workspace.`;
    } else {
      confirmMsg = `Vote to mark ${community.length} file(s) for deletion?\n\nThis records your vote for community consensus.`;
    }

    if (!confirm(confirmMsg)) return;

    try {
      const deleted = await invoke<string[]>('batch_delete_files', { hashes });
      showToast(`Processed deletion/votes for ${deleted.length} file(s).`, 5000);
      setSelectedHashes([]);
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      alert(`Batch delete error: ${err}`);
    }
  }, [nodeId, loadWorkspaceFiles, refetchStats, showToast]);

  const handleBatchMove = useCallback(async (hashes: string[]) => {
    if (!hashes || hashes.length === 0) return;
    const knownFolders = new Set<string>();
    for (const f of filesRef.current) {
      if (f.name.includes('/')) {
        const parts = f.name.split('/');
        parts.pop();
        let acc = '';
        for (const p of parts) {
          acc = acc ? `${acc}/${p}` : p;
          knownFolders.add(acc);
        }
      }
    }
    for (const cf of customFoldersRef.current) {
      knownFolders.add(cf);
    }

    const folderList = Array.from(knownFolders).sort();
    const folderHelp = folderList.length > 0 
      ? `\n\nAvailable folders:\n- (leave empty for Root)\n` + folderList.map((f) => `- ${f}`).join('\n')
      : '\n\nEnter destination folder name (or leave empty for Root)';

    const destination = prompt(
      `Move ${hashes.length} selected file(s) to folder:${folderHelp}`,
      currentPrefix.replace(/\/$/, '')
    );

    if (destination === null) return;

    try {
      const moved = await invoke<string[]>('batch_move_files', {
        hashes,
        targetFolder: destination.trim(),
      });
      showToast(`Moved ${moved.length} file(s) to "${destination.trim() || 'Root'}".`, 5000);
      setSelectedHashes([]);
      await loadWorkspaceFiles();
      await loadWorkspaceFolders();
    } catch (err) {
      alert(`Batch move error: ${err}`);
    }
  }, [currentPrefix, loadWorkspaceFiles, loadWorkspaceFolders, showToast]);

  const handleBatchDownload = useCallback(async (hashes: string[]) => {
    if (!hashes || hashes.length === 0) return;

    // SECURITY (AUDIT-50): Enforce quarantine skipping and dangerous-extension confirmation
    // on batch downloads just like single-file actions.
    const byHash = filesByHashRef.current;
    const selectedFiles: FileEntry[] = [];
    for (const h of hashes) {
      const file = byHash.get(h);
      if (file) selectedFiles.push(file);
    }

    const quarantined = selectedFiles.filter((f) => Boolean(f.is_quarantined));
    const safeCandidates = selectedFiles.filter((f) => !f.is_quarantined);
    if (safeCandidates.length === 0) {
      if (quarantined.length > 0) {
        showToast(
          `Skipped ${quarantined.length} quarantined file(s) during batch download for safety.`,
          5000
        );
      }
      return;
    }

    const dangerous = safeCandidates.filter((f) => isDangerousFile(f.name || ''));
    if (dangerous.length > 0) {
      const sample = dangerous
        .slice(0, 3)
        .map((f) => f.name || f.hash.slice(0, 8))
        .join(', ');
      const ok = window.confirm(
        `Security Warning: ${dangerous.length} selected file(s) have executable, script, or macro-capable extensions (${sample}).\n\n` +
          `Only download files from classmates you trust. Continue downloading all ${safeCandidates.length} file(s)?`
      );
      if (!ok) return;
    }

    const skipSuffix =
      quarantined.length > 0 ? ` (skipped ${quarantined.length} quarantined)` : '';
    showToast(`Starting download of ${safeCandidates.length} file(s)${skipSuffix}...`, 0);
    for (const file of safeCandidates) {
      await handleDownload(file.hash);
    }
  }, [handleDownload, showToast]);

  const handleDelete = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    const fileName = file?.name || hash.slice(0, 8);
    if (!confirm(`Are you sure you want to delete your file "${fileName}"?\n\nThis will remove it from the workspace.`)) {
      return;
    }

    try {
      await invoke('delete_file', { hash });
      setFiles((prev) => prev.filter((f) => f.hash !== hash));
      refetchStats();
    } catch (err) {
      console.error('Delete error:', err);
      alert(`Delete failed: ${err}`);
    }
  }, [refetchStats]);

  const handleVoteDelete = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    const fileName = file?.name || hash.slice(0, 8);
    if (
      !confirm(
        `Vote to mark "${fileName}" for deletion?\n\nThis records your vote. Deletion requires at least 3 delete votes and an 86% community consensus ratio. Once reached, a 24-hour grace period allows peers to defend/keep the file before permanent removal.`
      )
    ) {
      return;
    }

    try {
      await invoke<number>('vote_delete_file', { hash });
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Vote delete error:', err);
      alert(`Vote failed: ${err}`);
    }
  }, [loadWorkspaceFiles, refetchStats]);

  const handleUnvoteDelete = useCallback(async (hash: string) => {
    try {
      await invoke<number>('unvote_delete_file', { hash });
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Unvote error:', err);
      alert(`Unvote failed: ${err}`);
    }
  }, [loadWorkspaceFiles, refetchStats]);

  const handleVoteKeep = useCallback(async (hash: string) => {
    try {
      await invoke<number>('vote_keep_file', { hash });
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Vote keep error:', err);
      alert(`Vote to keep failed: ${err}`);
    }
  }, [loadWorkspaceFiles, refetchStats]);

  const handleUnvoteKeep = useCallback(async (hash: string) => {
    try {
      await invoke<number>('unvote_keep_file', { hash });
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Unvote keep error:', err);
      alert(`Unvote keep failed: ${err}`);
    }
  }, [loadWorkspaceFiles, refetchStats]);

  const handleEvictLocal = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    if (file && (file.seeds_count ?? 1) <= 1) {
      alert(
        `Cannot remove "${file.name}" from local disk: You are currently the ONLY active seed in the swarm!\n\nIf you delete your copy, this file will be permanently lost for all students. Wait until at least one other peer caches it, or vote to delete the file if it is no longer needed.`
      );
      return;
    }

    try {
      await invoke('evict_local_file', { hash });
      setFiles((prev) =>
        prev.map((f) => (f.hash === hash ? { ...f, sync_state: 'cloud_only' } : f))
      );
      refetchStats();
    } catch (err) {
      alert(`Failed to free local space: ${err}`);
    }
  }, [refetchStats]);

  const handleMoveFile = useCallback(async (hash: string, targetFolderPath: string) => {
    const file = filesByHashRef.current.get(hash);
    if (!file) return;

    const basename = file.name.split('/').pop() || file.name;
    const cleanFolder = targetFolderPath.trim().replace(/^\/+|\/+$/g, '');
    const newPath = cleanFolder ? `${cleanFolder}/${basename}` : basename;

    if (newPath === file.name) return;

    try {
      await invoke('move_file', { hash, newPath });
      await loadWorkspaceFiles();
    } catch (err) {
      console.error('Move file error:', err);
      alert(`Failed to move file: ${err}`);
    }
  }, [loadWorkspaceFiles]);

  const handlePromptMove = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    if (!file) return;

    const knownFolders = new Set<string>();
    for (const f of filesRef.current) {
      if (f.name.includes('/')) {
        const parts = f.name.split('/');
        parts.pop();
        let acc = '';
        for (const p of parts) {
          acc = acc ? `${acc}/${p}` : p;
          knownFolders.add(acc);
        }
      }
    }
    for (const cf of customFoldersRef.current) {
      knownFolders.add(cf);
    }

    const folderList = Array.from(knownFolders).sort();
    const folderHelp = folderList.length > 0 
      ? `\n\nAvailable folders:\n- (leave empty for Root)\n` + folderList.map((f) => `- ${f}`).join('\n')
      : '\n\nEnter folder name (or leave empty for Root)';

    const destination = prompt(
      `Move "${file.name}" to folder:${folderHelp}`,
      currentPrefix.replace(/\/$/, '')
    );

    if (destination === null) return;
    await handleMoveFile(hash, destination.trim());
  }, [currentPrefix, handleMoveFile]);

  const handleMoveToFolder = useCallback(async (sourceHash: string, targetFolderName: string) => {
    const targetPath = currentPrefix ? `${currentPrefix}${targetFolderName}` : targetFolderName;
    await handleMoveFile(sourceHash, targetPath);
  }, [currentPrefix, handleMoveFile]);

  useEffect(() => {
    if (currentView !== 'pdf') {
      pdfLoadRequestIdRef.current += 1;
      setPdfData(null);
      setPdfLoading(false);
    }
    if (currentView !== 'markdown') {
      setMarkdownHash(null);
      setMarkdownName('');
    }
  }, [currentView]);

  const handleRetryPdfViewer = useCallback(() => {
    LazyPdfViewer = lazy(loadPdfViewer);
    setViewerRetryKey((prev) => prev + 1);
  }, []);

  const handleRetryMarkdownEditor = useCallback(() => {
    LazyMarkdownEditor = lazy(loadMarkdownEditor);
    setViewerRetryKey((prev) => prev + 1);
  }, []);

  const handleSelectFile = useCallback(async (file: FileEntry) => {
    setSelectedHash(file.hash);
    const lowerName = file.name.toLowerCase();
    if (lowerName.endsWith('.pdf')) {
      const requestId = ++pdfLoadRequestIdRef.current;
      setCurrentView('pdf');
      setPdfData(null);
      setPdfLoading(true);
      try {
        const bytes = await readFileBytes(file.hash);
        if (pdfLoadRequestIdRef.current !== requestId) return;
        if (bytes.length > 0) {
          setPdfData(bytes);
        } else {
          showToast(`"${file.name}" is empty or could not be read.`, 5000);
        }
      } catch (err) {
        if (pdfLoadRequestIdRef.current !== requestId) return;
        console.error(err);
        showToast(`Could not open "${file.name}". It may not be cached and no peers are online.`, 5000);
      } finally {
        if (pdfLoadRequestIdRef.current === requestId) {
          setPdfLoading(false);
        }
      }
    } else if (lowerName.endsWith('.md') || lowerName.endsWith('.txt')) {
      setMarkdownHash(file.hash);
      setMarkdownName(file.name);
      setCurrentView('markdown');
    } else {
      showToast(`Preview is not available for "${file.name}". Use Download to save it.`, 5000);
    }
  }, [showToast]);

  const handlePreview = useCallback((hash: string) => {
    const f = filesByHashRef.current.get(hash);
    if (f) handleSelectFile(f);
  }, [handleSelectFile]);

  const handlePin = useCallback(async (hash: string) => {
    const previousEntry = filesByHashRef.current.get(hash);
    if (previousEntry) {
      setFiles((prev) => {
        const next = prev.map((f) => (f.hash === hash ? { ...f, sync_state: 'pinned' as const } : f));
        filesRef.current = next;
        return next;
      });
    }
    try {
      await invoke('pin_file', { hash });
      refetchStats();
      showToast(`Pinned "${previousEntry?.name ?? 'file'}" for offline access.`, 3000, 'success');
    } catch (err) {
      console.error('Failed to pin file:', err);
      if (previousEntry) {
        setFiles((prev) => {
          const next = prev.map((f) => (f.hash === hash ? previousEntry : f));
          filesRef.current = next;
          return next;
        });
      }
      showToast(`Could not pin "${previousEntry?.name ?? 'file'}" for offline access. Please try again.`, 6000, 'error');
    }
  }, [refetchStats, showToast]);

  const handleUnpin = useCallback(async (hash: string) => {
    const previousEntry = filesByHashRef.current.get(hash);
    if (previousEntry) {
      setFiles((prev) => {
        const next = prev.map((f) => (f.hash === hash ? { ...f, sync_state: 'cached' as const } : f));
        filesRef.current = next;
        return next;
      });
    }
    try {
      await invoke('unpin_file', { hash });
      refetchStats();
      showToast(`Unpinned "${previousEntry?.name ?? 'file'}" from offline storage.`, 3000, 'info');
    } catch (err) {
      console.error('Failed to unpin file:', err);
      if (previousEntry) {
        setFiles((prev) => {
          const next = prev.map((f) => (f.hash === hash ? previousEntry : f));
          filesRef.current = next;
          return next;
        });
      }
      showToast(`Could not unpin "${previousEntry?.name ?? 'file'}". Please try again.`, 6000, 'error');
    }
  }, [refetchStats, showToast]);

  const handleSaveAs = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    if (!file) return;
    try {
      const destPath = await invoke<string | null>('pick_file_save_dialog', {
        defaultName: file.name,
      });
      if (!destPath) return;
      await invoke('export_file', { hash, destPath });
      showToast(`Saved a copy to ${destPath}`, 7000);
    } catch (err) {
      showToast(`Could not save "${file.name}": ${err}`, 6000);
    }
  }, [showToast]);

  const handleOpenExternal = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    if (!file) return;
    try {
      showToast(`Opening "${file.name}" in your system viewer...`, 4000);
      await invoke<string>('open_file_with_default_app', { hash, fileName: file.name });
    } catch (err) {
      showToast(`Could not open "${file.name}": ${err}`, 6000);
    }
  }, [showToast]);

  const handleRate = useCallback(async (hash: string, rating: 1 | -1 | 0) => {
    const previousEntry = filesByHashRef.current.get(hash);
    if (previousEntry) {
      const prevUserRating = previousEntry.user_rating ?? 0;
      let nextUpvotes = previousEntry.upvotes ?? 0;
      let nextDownvotes = previousEntry.downvotes ?? 0;
      if (prevUserRating === 1) nextUpvotes = Math.max(0, nextUpvotes - 1);
      else if (prevUserRating === -1) nextDownvotes = Math.max(0, nextDownvotes - 1);
      if (rating === 1) nextUpvotes += 1;
      else if (rating === -1) nextDownvotes += 1;
      const nextNetRating = (previousEntry.net_rating ?? 0) + (rating - prevUserRating);

      setFiles((prev) => {
        const next = prev.map((f) =>
          f.hash === hash
            ? {
                ...f,
                user_rating: rating,
                upvotes: nextUpvotes,
                downvotes: nextDownvotes,
                net_rating: nextNetRating,
              }
            : f
        );
        filesRef.current = next;
        return next;
      });
    }
    try {
      await invoke('rate_file', { hash, rating });
      await loadWorkspaceFiles();
    } catch (err) {
      console.warn('Failed to rate file:', err);
      if (previousEntry) {
        setFiles((prev) => {
          const next = prev.map((f) => (f.hash === hash ? previousEntry : f));
          filesRef.current = next;
          return next;
        });
      }
      showToast(`Could not update rating for "${previousEntry?.name ?? 'file'}". Please try again.`, 6000, 'error');
    }
  }, [loadWorkspaceFiles, showToast]);

  const handleToggleStar = useCallback(async (hash: string) => {
    const previousEntry = filesByHashRef.current.get(hash);
    if (previousEntry) {
      setFiles((prev) => {
        const next = prev.map((f) =>
          f.hash === hash ? { ...f, is_starred: !f.is_starred } : f
        );
        filesRef.current = next;
        return next;
      });
    }
    try {
      await invoke('toggle_star', { hash });
      await loadWorkspaceFiles();
    } catch (err) {
      console.warn('Failed to toggle star:', err);
      if (previousEntry) {
        setFiles((prev) => {
          const next = prev.map((f) => (f.hash === hash ? previousEntry : f));
          filesRef.current = next;
          return next;
        });
      }
      showToast(`Could not update favorite status for "${previousEntry?.name ?? 'file'}". Please try again.`, 6000, 'error');
    }
  }, [loadWorkspaceFiles, showToast]);

  const handleReportDangerous = useCallback(async (hash: string, reason: string) => {
    try {
      await invoke('report_dangerous', { hash, reason });
      alert(`Security report submitted for file. Thank you for protecting the swarm!`);
      await loadWorkspaceFiles();
    } catch (err) {
      alert(`Failed to submit report: ${err}`);
    }
  }, [loadWorkspaceFiles]);

  const handleBlockFile = useCallback(async (hash: string) => {
    try {
      await invoke('block_file', { hash, reason: 'user_blocked' });
      alert('File has been blocked locally and purged from your computer.');
      await loadWorkspaceFiles();
      await refetchStats();
    } catch (err) {
      alert(`Failed to block file: ${err}`);
    }
  }, [loadWorkspaceFiles, refetchStats]);

  const handleInspectSecurity = useCallback((file: FileEntry) => {
    setSecurityModalTarget(file);
  }, []);

  const handleToggleAllFavorites = useCallback(() => {
    const next = !showAllFavorites;
    setShowAllFavorites(next);
    setSelectedHashes([]);
    if (next) setPaths([activeWorkspaceName]);
  }, [showAllFavorites, activeWorkspaceName]);

  const handleFileUploaded = useCallback(() => {
    loadWorkspaceFiles();
    refetchStats();
  }, [loadWorkspaceFiles, refetchStats]);

  const currentDisplayFiles = useMemo(() => {
    const matchesFilter = (fileName: string) => {
      if (!activeFilter) return true;
      const lower = fileName.toLowerCase();
      return activeFilter.extensions.some((ext) => {
        const cleanExt = ext.trim().toLowerCase();
        if (cleanExt.startsWith('.')) {
          return lower.endsWith(cleanExt);
        }
        return lower.includes(cleanExt);
      });
    };

    if (showAllFavorites) {
      // Flattened favorites view: every starred file, regardless of current folder.
      let result = files.filter((f) => f.is_starred);
      if (activeFilter) {
        result = result.filter((f) => matchesFilter(f.name));
      }
      if (searchQuery.trim()) {
        const q = searchQuery.toLowerCase();
        result = result.filter(
          (f) => f.name.toLowerCase().includes(q) || f.hash.toLowerCase().includes(q)
        );
      }
      return result.sort((a, b) => a.name.localeCompare(b.name));
    }

    if (activeFilter || searchQuery.trim()) {
      const q = searchQuery.trim().toLowerCase();
      return files
        .filter((f) => {
          const passFilter = matchesFilter(f.name);
          const passSearch = !q || f.name.toLowerCase().includes(q) || f.hash.toLowerCase().includes(q);
          return passFilter && passSearch;
        })
        .sort((a, b) => a.name.localeCompare(b.name));
    }

    const dirMap = new Map<string, { size_bytes: number; count: number }>();
    const fileEntries: FileEntry[] = [];

    for (const folder of customFolders) {
      if (folder.startsWith(currentPrefix)) {
        const rel = folder.slice(currentPrefix.length);
        const parts = rel.split('/').filter(Boolean);
        if (parts.length > 0) {
          const directDir = parts[0];
          if (!dirMap.has(directDir)) {
            dirMap.set(directDir, { size_bytes: 0, count: 0 });
          }
        }
      }
    }

    for (const file of files) {
      const fileName = file.name;
      if (currentPrefix === '') {
        if (fileName.includes('/')) {
          const dirName = fileName.split('/')[0];
          const cur = dirMap.get(dirName) || { size_bytes: 0, count: 0 };
          dirMap.set(dirName, {
            size_bytes: cur.size_bytes + file.size_bytes,
            count: cur.count + 1,
          });
        } else {
          fileEntries.push(file);
        }
      } else {
        if (fileName.startsWith(currentPrefix)) {
          const rel = fileName.slice(currentPrefix.length);
          if (rel.includes('/')) {
            const dirName = rel.split('/')[0];
            const cur = dirMap.get(dirName) || { size_bytes: 0, count: 0 };
            dirMap.set(dirName, {
              size_bytes: cur.size_bytes + file.size_bytes,
              count: cur.count + 1,
            });
          } else {
            fileEntries.push({
              ...file,
              name: rel,
            });
          }
        }
      }
    }

    const folderEntries: FileEntry[] = Array.from(dirMap.entries()).map(([dirName, info]) => ({
      name: dirName,
      hash: `folder-${currentPrefix}${dirName}`,
      size_bytes: info.size_bytes,
      is_dir: true,
      sync_state: 'cached',
      item_count: info.count,
    }));

    folderEntries.sort((a, b) => a.name.localeCompare(b.name));
    fileEntries.sort((a, b) => a.name.localeCompare(b.name));

    return [...folderEntries, ...fileEntries];
  }, [files, customFolders, currentPrefix, searchQuery, showAllFavorites, activeFilter]);

  // If first launch and onboarding is not complete, show full wizard
  if (onboardingComplete === false) {
    return <OnboardingWizard onComplete={() => setOnboardingComplete(true)} />;
  }

  return (
    <div className="flex flex-col min-h-screen w-full md:h-screen md:overflow-hidden bg-gray-50 text-gray-900">
      <a
        href="#main-content"
        onClick={(e) => {
          e.preventDefault();
          const mainEl = document.getElementById('main-content');
          mainEl?.focus();
        }}
        className="sr-only focus:not-sr-only focus:fixed focus:top-2 focus:left-2 focus:z-50 focus:px-4 focus:py-2 focus:bg-blue-700 focus:text-white focus:rounded-lg focus:shadow-lg focus:text-sm focus:font-semibold focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white focus-visible:ring-offset-2 focus-visible:ring-offset-blue-700"
      >
        Skip to main content
      </a>

      <input
        type="file"
        ref={fileInputRef}
        onChange={handleFileInputChange}
        className="hidden"
      />
      <input
        type="file"
        ref={zipInputRef}
        accept=".zip"
        onChange={handleZipInputChange}
        className="hidden"
      />

      {/* Top Application Header */}
      <header className="min-h-14 py-2 bg-white border-b border-gray-200 px-3 sm:px-4 flex flex-wrap items-center justify-between gap-x-3 gap-y-2 z-10">
        <div className="flex items-center gap-2 sm:gap-3 min-w-0">
          <button
            ref={navToggleRef}
            type="button"
            aria-label={isNavDrawerOpen ? 'Close workspace navigation' : 'Open workspace navigation'}
            aria-expanded={isNavDrawerOpen}
            aria-controls="workspace-navigation-drawer"
            onClick={() => setIsNavDrawerOpen((prev) => !prev)}
            className="md:hidden target-min p-1.5 hover:bg-gray-100 rounded-lg text-gray-600 hover:text-gray-900 transition-colors cursor-pointer select-none focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
          >
            <Menu className="w-5 h-5" aria-hidden="true" />
          </button>
          <div className="p-2 bg-blue-600 rounded-lg text-white shadow-xs shrink-0">
            <FolderGit2 className="w-5 h-5" aria-hidden="true" />
          </div>
          <div className="min-w-0">
            <h1 className="text-sm font-bold tracking-tight text-gray-900 truncate">
              P2P Shared Cloud
            </h1>
            <button
              onClick={() => {
                if (nodeId) {
                  navigator.clipboard.writeText(nodeId);
                  showToast(`Copied Node ID to clipboard: ${nodeId.slice(0, 16)}...`, 4000);
                }
              }}
              className="text-[10px] font-mono text-fg-muted hover:text-blue-600 truncate max-w-[160px] sm:max-w-[200px] text-left cursor-pointer transition-colors block"
              title={nodeId ? `Click to copy full Node ID: ${nodeId}` : 'Connecting to Iroh Swarm...'}
            >
              {nodeId ? `Node: ${nodeId.slice(0, 16)}...` : 'Connecting to Iroh Swarm...'}
            </button>
          </div>
        </div>

        {/* Search Bar */}
        <FormField
          label="Search workspace files and hashes"
          visuallyHiddenLabel
          className="order-3 w-full md:order-none md:flex-1 md:max-w-md md:mx-4 lg:mx-8"
        >
          {(controlProps) => (
            <div className="relative">
              <Search className="w-4 h-4 absolute left-3 top-2.5 text-fg-icon" aria-hidden="true" />
              <input
                {...controlProps}
                type="text"
                placeholder="Search workspace files & hashes..."
                value={searchQuery}
                onChange={(e) => setSearchQuery(e.target.value)}
                className="w-full pl-9 pr-4 py-1.5 bg-gray-100 hover:bg-gray-100/80 focus:bg-white border border-transparent focus:border-blue-500 rounded-lg text-xs transition-all"
              />
            </div>
          )}
        </FormField>

        {/* Global Action Buttons */}
        <div className="flex flex-wrap items-center gap-1.5 sm:gap-2">
          <button
            onClick={handleTriggerZipImport}
            disabled={importingZip}
            className="px-2.5 sm:px-3 py-1.5 bg-white border border-gray-300 hover:bg-gray-50 text-gray-700 rounded-lg text-xs font-semibold flex items-center gap-1.5 shadow-2xs transition-colors disabled:opacity-50 cursor-pointer select-none"
            title="Import and unpack a ZIP archive of course files directly into the active folder"
          >
            <FileArchive className="w-3.5 h-3.5 text-amber-600 shrink-0" />
            <span>{importingZip ? 'Importing ZIP...' : 'Import ZIP'}</span>
          </button>
          <button
            onClick={handleTriggerUpload}
            className="px-2.5 sm:px-3 py-1.5 bg-blue-600 hover:bg-blue-700 text-white rounded-lg text-xs font-semibold flex items-center gap-1.5 shadow-xs transition-colors cursor-pointer select-none"
          >
            <Upload className="w-3.5 h-3.5 shrink-0" />
            <span>Upload File</span>
          </button>
          <IconButton
            label="Refresh Swarm Catalog & Verify Online Seeds"
            title
            onClick={async () => {
              if (isRefreshing) return;
              setIsRefreshing(true);
              try {
                await invoke('refresh_swarm_catalog');
              } catch (err) {
                console.warn('Failed to refresh swarm catalog:', err);
              }
              await loadWorkspaces();
              await loadWorkspaceFiles();
              await refetchStats();
              await refreshNetworkProfile();
              setIsRefreshing(false);
            }}
            className="p-1.5 hover:bg-gray-100 rounded-lg text-gray-500 hover:text-gray-700 transition-colors cursor-pointer select-none"
          >
            <RefreshCw className={`w-4 h-4 ${isRefreshing ? 'animate-spin motion-reduce:animate-none text-blue-600' : ''}`} />
          </IconButton>
          <IconButton
            label={currentView === 'settings' ? 'Return to Files Explorer' : 'Application Settings'}
            title
            aria-pressed={currentView === 'settings'}
            onClick={() => setCurrentView((prev) => (prev === 'settings' ? 'explorer' : 'settings'))}
            className={`p-1.5 rounded-lg transition-colors cursor-pointer select-none ${
              currentView === 'settings'
                ? 'bg-blue-100 text-blue-700 font-semibold'
                : 'hover:bg-gray-100 text-gray-500 hover:text-gray-700'
            }`}
          >
            <Settings className="w-4 h-4" />
          </IconButton>
          <IconButton
            label="Quit or Minimize P2P Workspace"
            title
            onClick={handleRequestQuit}
            disabled={isVerifyingQuit}
            className={`p-1.5 hover:bg-rose-50 text-gray-500 hover:text-rose-600 rounded-lg transition-colors cursor-pointer select-none ${
              isVerifyingQuit ? 'opacity-50 cursor-wait' : ''
            }`}
          >
            <Power className={`w-4 h-4 ${isVerifyingQuit ? 'animate-pulse motion-reduce:animate-none text-amber-500' : ''}`} />
          </IconButton>
        </div>
      </header>

      {/* Toast Notification */}
      <StatusBanner
        urgency={toast?.variant === 'error' ? 'assertive' : 'polite'}
        visible={Boolean(toast)}
        keepMounted
        className={`text-white text-xs px-4 py-2 font-medium flex flex-wrap items-center justify-between gap-2 shadow-md z-30 transition-all ${
          toast?.variant === 'error'
            ? 'bg-rose-600'
            : toast?.variant === 'success'
            ? 'bg-emerald-600'
            : 'bg-blue-600'
        }`}
      >
        <span>{toast?.message}</span>
        <IconButton
          label="Dismiss notification"
          title="Dismiss"
          onClick={dismissToast}
          className={`ml-auto select-none ${
            toast?.variant === 'error'
              ? 'text-rose-100 hover:text-white'
              : toast?.variant === 'success'
              ? 'text-emerald-100 hover:text-white'
              : 'text-blue-200 hover:text-white'
          }`}
        >
          ✕
        </IconButton>
      </StatusBanner>

      {/* Main Body */}
      <div className="flex-1 flex flex-col md:flex-row md:overflow-hidden relative">
        {/* Narrow-viewport drawer backdrop */}
        {isNavDrawerOpen && (
          <div
            aria-hidden="true"
            onClick={() => closeNavDrawer(true)}
            className="md:hidden fixed inset-0 bg-black/40 z-30"
          />
        )}

        {/* Left Sidebar / Responsive Navigation Drawer */}
        <aside
          id="workspace-navigation-drawer"
          ref={navDrawerRef}
          tabIndex={-1}
          className={`${
            isNavDrawerOpen
              ? 'fixed inset-y-0 left-0 z-40 flex w-64 max-w-[85vw] shadow-xl'
              : 'hidden'
          } md:static md:z-auto md:flex md:w-60 md:max-w-none md:shadow-none bg-gray-50 border-r border-gray-200 flex-col justify-between py-4 shrink-0 overflow-y-auto`}
        >
          <div className="space-y-6">
            <div className="md:hidden flex items-center justify-between px-3 pb-2 border-b border-gray-200">
              <span className="text-xs font-bold text-gray-900">Workspace Navigation</span>
              <button
                ref={navCloseButtonRef}
                type="button"
                aria-label="Close workspace navigation"
                onClick={() => closeNavDrawer(true)}
                className="target-min p-1 rounded-lg text-gray-600 hover:bg-gray-200 hover:text-gray-900 transition-colors cursor-pointer select-none focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                <X className="w-4 h-4" aria-hidden="true" />
              </button>
            </div>

            <nav aria-label="Workspace navigation" className="space-y-6">
              <div>
                <div className="flex items-center justify-between px-3">
                  <div className="flex items-center gap-1.5 min-w-0">
                    <span className="text-[11px] font-semibold tracking-wider text-fg-muted uppercase">
                      Workspaces
                    </span>
                    {workspaces.filter((w) => w.is_active || w.sync_enabled).length > 1 && (
                      <span
                        className="px-1.5 py-0.5 text-[10px] font-semibold rounded-full bg-emerald-100 text-emerald-700 shrink-0"
                        title="Multiple workspaces are syncing simultaneously in the background"
                      >
                        {workspaces.filter((w) => w.is_active || w.sync_enabled).length} syncing
                      </span>
                    )}
                  </div>
                  <button
                    type="button"
                    aria-label="Join or create workspace"
                    onClick={() => {
                      openSettingsSection('workspaces');
                      closeNavDrawer(true);
                    }}
                    className="flex items-center gap-1 text-[11px] text-blue-600 hover:text-blue-700 font-semibold cursor-pointer select-none px-1 py-0.5 rounded hover:bg-blue-50 transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                    title="Join or create a workspace"
                  >
                    <Plus className="w-3 h-3" aria-hidden="true" />
                    <span>Join</span>
                  </button>
                </div>
                <div className="mt-1.5 space-y-1 px-2">
                  {(workspaces.length > 0
                    ? workspaces
                    : [
                        {
                          network_secret: '',
                          display_name: activeWorkspaceName,
                          db_file: 'p2pstud.db',
                          file_count: files.length,
                          seedable_file_count: 0,
                          is_active: true,
                          sync_enabled: true,
                        },
                      ]
                  ).map((ws) => {
                    const isPrivate = ws.network_secret !== '';
                    const dbKey = ws.db_file || '__default__';
                    const safeLabel = getSafeWorkspaceLabel(ws);
                    const isPending = switchingWorkspaceDb === dbKey;
                    const isSwitchBusy = switchingWorkspaceDb !== null || togglingSyncDb !== null;
                    const isCurrentWorkspace = ws.is_active;
                    const isSyncing = Boolean(ws.is_active || ws.sync_enabled);
                    const isTogglingSync = togglingSyncDb === dbKey;
                    const isRenamingThis = isPrivate && renamingWorkspaceDb === dbKey;
                    if (isRenamingThis) {
                      return (
                        <form
                          key={dbKey}
                          onSubmit={(e) => {
                            e.preventDefault();
                            handleSaveRenameWorkspace(ws);
                          }}
                          className="flex items-center gap-1 rounded-lg border border-indigo-300 bg-white px-2 py-1.5"
                        >
                          <input
                            type="text"
                            aria-label="Workspace name"
                            maxLength={64}
                            autoFocus
                            disabled={savingWorkspaceRename}
                            value={renameWorkspaceDraft}
                            onChange={(e) => setRenameWorkspaceDraft(e.target.value)}
                            onKeyDown={(e) => {
                              if (e.key === 'Escape') {
                                e.preventDefault();
                                handleCancelRenameWorkspace();
                              }
                            }}
                            placeholder="Workspace name"
                            className="flex-1 min-w-0 text-xs bg-transparent text-slate-900 placeholder-slate-400"
                          />
                          <button
                            type="submit"
                            aria-label="Save workspace name"
                            disabled={savingWorkspaceRename}
                            className="p-1 rounded text-indigo-600 hover:bg-indigo-50 cursor-pointer disabled:opacity-50"
                            title="Save workspace name"
                          >
                            <Check className="w-3.5 h-3.5" aria-hidden="true" />
                          </button>
                          <button
                            type="button"
                            aria-label="Cancel rename"
                            disabled={savingWorkspaceRename}
                            onClick={handleCancelRenameWorkspace}
                            className="p-1 rounded text-slate-400 hover:text-slate-600 hover:bg-slate-100 cursor-pointer disabled:opacity-50"
                            title="Cancel"
                          >
                            <X className="w-3.5 h-3.5" aria-hidden="true" />
                          </button>
                        </form>
                      );
                    }
                    return (
                      <div
                        key={dbKey}
                        className={`flex items-center gap-1 rounded-lg border transition-colors ${
                          isCurrentWorkspace
                            ? 'bg-indigo-50/90 border-indigo-200/80'
                            : isSyncing
                              ? 'border-emerald-200/70 bg-emerald-50/30 hover:bg-emerald-50/60'
                              : 'border-transparent hover:bg-gray-100'
                        } ${isSwitchBusy && !isPending ? 'opacity-60' : ''}`}
                      >
                        <button
                          type="button"
                          disabled={isSwitchBusy}
                          aria-current={
                            isCurrentWorkspace && currentView === 'explorer' ? 'page' : undefined
                          }
                          onClick={() => {
                            if (isCurrentWorkspace) {
                              setCurrentView('explorer');
                              handleNavigateBreadcrumbs(0);
                              closeNavDrawer(true);
                            } else {
                              handleSwitchWorkspace(ws);
                            }
                          }}
                          className="flex-1 min-w-0 text-left px-2.5 py-2 rounded-lg cursor-pointer select-none focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-1 disabled:cursor-wait"
                          title={
                            isCurrentWorkspace
                              ? `Active workspace: ${safeLabel} (${isPrivate ? 'Private' : 'Public'})`
                              : `Switch to ${safeLabel} (${isPrivate ? 'Private' : 'Public'})`
                          }
                        >
                          <div className="flex items-center justify-between gap-1.5">
                            <div className="flex items-center gap-2 min-w-0">
                              {isPending ? (
                                <Loader2
                                  className="w-3.5 h-3.5 text-indigo-600 animate-spin motion-reduce:animate-none shrink-0"
                                  aria-hidden="true"
                                />
                              ) : isPrivate ? (
                                <Lock
                                  className={`w-3.5 h-3.5 shrink-0 ${
                                    isCurrentWorkspace ? 'text-indigo-600' : 'text-slate-500'
                                  }`}
                                  aria-hidden="true"
                                />
                              ) : (
                                <Globe
                                  className={`w-3.5 h-3.5 shrink-0 ${
                                    isCurrentWorkspace ? 'text-indigo-600' : 'text-slate-500'
                                  }`}
                                  aria-hidden="true"
                                />
                              )}
                              <span
                                className={`text-xs truncate ${
                                  isCurrentWorkspace
                                    ? 'font-semibold text-indigo-700'
                                    : 'font-medium text-slate-700'
                                }`}
                              >
                                {safeLabel}
                              </span>
                            </div>
                            <span
                              className={`px-1.5 py-0.5 text-[10px] font-medium rounded-full shrink-0 ${
                                isPrivate
                                  ? isCurrentWorkspace
                                    ? 'bg-indigo-100 text-indigo-700'
                                    : 'bg-slate-200/80 text-slate-600'
                                  : 'bg-amber-100/80 text-amber-800'
                              }`}
                            >
                              {isPrivate ? 'Private' : 'Public'}
                            </span>
                          </div>
                          <div
                            className={`pl-5 mt-0.5 text-[11px] flex items-center gap-1.5 ${
                              isCurrentWorkspace ? 'text-slate-500' : 'text-slate-400'
                            }`}
                          >
                            <span>
                              {isPending
                                ? 'Switching...'
                                : `${ws.file_count} ${ws.file_count === 1 ? 'file' : 'files'}`}
                            </span>
                            {!isCurrentWorkspace && isSyncing && !isPending && (
                              <span className="text-[10px] font-medium text-emerald-700">
                                • Syncing
                              </span>
                            )}
                          </div>
                        </button>
                        {isPrivate && (
                          <button
                            type="button"
                            aria-label="Rename workspace"
                            disabled={isSwitchBusy || savingWorkspaceRename}
                            onClick={() => handleStartRenameWorkspace(ws)}
                            className={`p-1.5 rounded-md transition-colors cursor-pointer shrink-0 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:opacity-50 text-slate-400 hover:text-indigo-600 hover:bg-indigo-100/60 ${
                              isCurrentWorkspace ? 'mr-1.5' : ''
                            }`}
                            title={`Rename ${safeLabel}`}
                          >
                            <Pencil className="w-3 h-3" aria-hidden="true" />
                          </button>
                        )}
                        {!isCurrentWorkspace && (
                          <button
                            type="button"
                            role="switch"
                            aria-checked={isSyncing}
                            aria-label={`${isSyncing ? 'Pause' : 'Enable'} background sync for ${safeLabel}`}
                            disabled={isSwitchBusy}
                            onClick={() => handleToggleWorkspaceSync(ws)}
                            className={`mr-1.5 p-1.5 rounded-md transition-colors cursor-pointer shrink-0 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:opacity-50 ${
                              isSyncing
                                ? 'text-emerald-600 bg-emerald-100/80 hover:bg-emerald-200/70'
                                : 'text-slate-400 hover:text-slate-600 hover:bg-slate-200/60'
                            }`}
                            title={
                              isSyncing
                                ? `Background sync active for ${safeLabel} (click to pause)`
                                : `Enable background sync for ${safeLabel}`
                            }
                          >
                            <RefreshCw
                              className={`w-3.5 h-3.5 ${
                                isTogglingSync ? 'animate-spin motion-reduce:animate-none' : ''
                              }`}
                              aria-hidden="true"
                            />
                          </button>
                        )}
                      </div>
                    );
                  })}
                </div>
              </div>
              <div>
                <div className="flex items-center justify-between px-3">
                  <span className="text-[11px] font-semibold tracking-wider text-fg-muted uppercase">
                    Quick Filters
                  </span>
                  <button
                    onClick={() => {
                      closeNavDrawer(false);
                      setShowAddFilterModal(true);
                    }}
                    className="flex items-center gap-1 text-[11px] text-blue-600 hover:text-blue-700 font-semibold cursor-pointer select-none px-1 py-0.5 rounded hover:bg-blue-50 transition-colors"
                    title="Add custom file filter"
                  >
                    <Plus className="w-3 h-3" />
                    <span>Add</span>
                  </button>
                </div>
                <div className="mt-1.5 space-y-0.5">
                  {allQuickFilters.map((filter) => {
                    const isActive = activeFilterId === filter.id && currentView === 'explorer';
                    return (
                      <div
                        key={filter.id}
                        className="group flex items-center justify-between rounded-lg transition-colors"
                      >
                        <button
                          type="button"
                          aria-pressed={isActive}
                          onClick={() => {
                            setCurrentView('explorer');
                            setActiveFilterId((prev) => (prev === filter.id ? null : filter.id));
                            closeNavDrawer(true);
                          }}
                          className={`flex-1 flex items-center gap-2 px-3 py-1.5 text-xs rounded-lg transition-colors text-left truncate cursor-pointer select-none focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-1 ${
                            isActive
                              ? 'bg-blue-50 text-blue-700 font-semibold ring-1 ring-blue-200'
                              : 'text-gray-600 hover:bg-gray-100'
                          }`}
                          title={
                            isActive
                              ? `Active: ${filter.name} (${filter.extensions.join(', ')}). Click to clear.`
                              : `Filter by ${filter.extensions.join(', ')}`
                          }
                        >
                          <Filter className={`w-3.5 h-3.5 shrink-0 ${isActive ? 'text-blue-600' : 'text-fg-icon'}`} />
                          <span className="truncate">{filter.name}</span>
                          {isActive && (
                            <span className="ml-auto text-[10px] bg-blue-100 text-blue-700 px-1.5 py-0.2 rounded font-mono">
                              active
                            </span>
                          )}
                        </button>
                        {filter.isCustom && (
                          <IconButton
                            label={`Delete custom filter ${filter.name}`}
                            title={`Delete custom filter "${filter.name}"`}
                            onClick={(e) => handleDeleteCustomFilter(filter.id, filter.name, e)}
                            className="opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 focus-visible:opacity-100 text-fg-icon hover:text-rose-600 focus-visible:text-rose-600 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-rose-500 focus-visible:ring-offset-1 rounded transition-opacity cursor-pointer select-none mr-1"
                          >
                            <Trash2 className="w-3 h-3" />
                          </IconButton>
                        )}
                      </div>
                    );
                  })}
                </div>
              </div>

              <div>
                <span className="px-3 text-[11px] font-semibold tracking-wider text-fg-muted uppercase">
                  Configuration
                </span>
                <div className="mt-1.5 space-y-0.5">
                  <button
                    type="button"
                    aria-current={currentView === 'settings' ? 'page' : undefined}
                    onClick={() => {
                      openSettingsSection('storage-cache');
                      closeNavDrawer(true);
                    }}
                    className={`w-full flex items-center gap-2.5 px-3 py-2 text-xs rounded-lg transition-colors cursor-pointer select-none ${
                      currentView === 'settings'
                        ? 'bg-blue-50 text-blue-700 font-semibold ring-1 ring-blue-200'
                        : 'text-gray-600 hover:bg-gray-100'
                    }`}
                    title="Configure cache, bandwidth, network, workspaces, and backups"
                  >
                    <Settings className={`w-4 h-4 shrink-0 ${currentView === 'settings' ? 'text-blue-600' : 'text-fg-icon'}`} />
                    <span className="truncate">Settings</span>
                  </button>
                </div>
              </div>
            </nav>
          </div>

          {/* Accessibility / Motion Preference Toggle */}
          <div className="px-3 pt-4 mt-4 border-t border-gray-200">
            <button
              type="button"
              role="switch"
              aria-checked={reduceMotion}
              onClick={() => setReduceMotion((prev) => !prev)}
              className="w-full flex items-center justify-between gap-2 px-2 py-1.5 rounded-lg text-xs text-gray-700 hover:bg-gray-100 transition-colors cursor-pointer select-none focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              title="Stop all continuous animations and transitions across the workspace"
            >
              <span className="font-medium truncate">Reduce motion</span>
              <span
                aria-hidden="true"
                className={`relative inline-flex h-4 w-7 shrink-0 items-center rounded-full transition-colors ${
                  reduceMotion ? 'bg-blue-600' : 'bg-gray-300'
                }`}
              >
                <span
                  className={`inline-block h-3 w-3 transform rounded-full bg-white shadow transition-transform ${
                    reduceMotion ? 'translate-x-3.5' : 'translate-x-0.5'
                  }`}
                />
              </span>
            </button>
          </div>
        </aside>

        {/* Center / Content Area */}
        <main
          id="main-content"
          tabIndex={-1}
          className="flex-1 flex flex-col bg-white min-w-0 md:overflow-hidden"
        >
          {/* Top Banners */}
          <SoleSeedBanner
            onShowSoleSeeds={async () => {
              try {
                const soleSeeds = await invoke<SoleSeedFile[]>('get_sole_seed_files');
                if (soleSeeds && soleSeeds.length > 0) {
                  setPaths([activeWorkspaceName]);
                  const hashes = soleSeeds.map((s) => s.hash);
                  setSelectedHashes(hashes);
                  showToast(`Highlighted ${soleSeeds.length} rare/sole-seeded file(s) across your workspace.`, 5000);
                }
              } catch (err) {
                console.warn('Failed to display sole seeds:', err);
              }
            }}
          />
          <OfflineBanner
            isOnline={isOnline}
            relayConnected={relayConnected}
            disconnectReason={disconnectReason}
            relayUrl={relayUrl}
            onOpenSettings={() => openSettingsSection('network-peers')}
          />
          <ImportingBanner progress={importProgress} onDismiss={() => setImportProgress(null)} />

          {/* Unrecognized Network Prompt (R17.4) */}
          <StatusBanner
            urgency="polite"
            visible={Boolean(networkProfile?.ssid && !networkProfile?.is_known_network && !dismissedNetworkPrompt)}
            keepMounted
            className="bg-gradient-to-r from-blue-900 via-indigo-900 to-blue-950 text-white px-4 py-2.5 flex flex-wrap items-center justify-between gap-2 text-xs border-b border-indigo-700/60 shadow-md animate-in fade-in"
          >
            {networkProfile?.ssid && (
              <>
                <div className="flex items-center gap-2.5 min-w-0">
                  <Wifi className="w-4 h-4 text-cyan-400 shrink-0" />
                  <span className="truncate">
                    New Wi-Fi detected: <strong className="text-white font-mono">{networkProfile.ssid}</strong>. How should P2PStud classify this network?
                  </span>
                </div>
                <div className="flex flex-wrap items-center gap-2 shrink-0">
                  <button
                    onClick={() => handleClassifyNetwork(networkProfile.ssid!, 'campus')}
                    className="px-2.5 py-1 bg-amber-500 hover:bg-amber-400 text-slate-950 font-semibold rounded text-xs transition cursor-pointer shadow-2xs"
                    title="Limit background sync speeds to 512 KB/s and enable lecture stealth"
                  >
                    Campus Stealth
                  </button>
                  <button
                    onClick={() => handleClassifyNetwork(networkProfile.ssid!, 'trusted')}
                    className="px-2.5 py-1 bg-emerald-600 hover:bg-emerald-500 text-white font-semibold rounded text-xs transition cursor-pointer shadow-2xs"
                    title="Enable unrestricted high-speed sync for home or lab Wi-Fi"
                  >
                    Trusted Network
                  </button>
                  <IconButton
                    label="Dismiss prompt for this session"
                    title
                    onClick={() => setDismissedNetworkPrompt(true)}
                    className="text-gray-400 hover:text-white text-xs rounded cursor-pointer"
                  >
                    ✕
                  </IconButton>
                </div>
              </>
            )}
          </StatusBanner>

          {currentView === 'explorer' && (
            <>
              <Breadcrumbs
                paths={breadcrumbPaths}
                onNavigate={handleNavigateBreadcrumbs}
                workspaceMode={isPrivateWorkspace ? 'private' : 'public'}
              />
              {catalogError && (
                <StatusBanner
                  urgency="assertive"
                  className="bg-rose-50 border-b border-rose-200 text-rose-950 px-4 py-2.5 flex flex-wrap items-center justify-between gap-2 text-xs"
                >
                  <div className="flex items-center gap-2 font-medium min-w-0">
                    <AlertTriangle className="w-4 h-4 text-rose-600 shrink-0" aria-hidden="true" />
                    <span>{catalogError}</span>
                  </div>
                  <button
                    type="button"
                    onClick={() => void loadWorkspaceFiles()}
                    className="px-3 py-1 rounded bg-rose-100 hover:bg-rose-200 text-rose-900 border border-rose-300 text-xs font-semibold transition cursor-pointer shrink-0"
                  >
                    Retry
                  </button>
                </StatusBanner>
              )}
              {activeFilter && (
                <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2 bg-blue-50/80 border-b border-blue-200/80 text-xs">
                  <div className="flex flex-wrap items-center gap-2 min-w-0">
                    <Filter className="w-3.5 h-3.5 text-blue-600 shrink-0" />
                    <span className="text-gray-700">
                      Active filter: <strong className="text-blue-900">{activeFilter.name}</strong> ({activeFilter.extensions.join(', ')})
                    </span>
                    <span className="text-gray-500 text-[11px]">· {currentDisplayFiles.length} file(s) matched</span>
                  </div>
                  <button
                    onClick={() => setActiveFilterId(null)}
                    className="text-xs text-blue-700 hover:text-blue-950 font-semibold cursor-pointer hover:underline"
                  >
                    ✕ Clear Filter
                  </button>
                </div>
              )}
              <FileTree
                files={currentDisplayFiles}
                selectedHash={selectedHash}
                selectedHashes={selectedHashes}
                onToggleSelectHash={handleToggleSelectHash}
                onSetSelectedHashes={handleSetSelectedHashes}
                onClearSelection={handleClearSelection}
                onBatchDelete={handleBatchDelete}
                onBatchDownload={handleBatchDownload}
                onBatchMove={handleBatchMove}
                currentUserId={nodeId}
                uploadQueue={uploadQueue}
                isRoot={paths.length <= 1}
                currentFolderName={paths.length > 1 ? paths[paths.length - 1] : undefined}
                workspaceName={activeWorkspace ? getSafeWorkspaceLabel(activeWorkspace) : undefined}
                workspaceKey={activeWorkspace?.db_file}
                workspaceResetNonce={workspaceSwitchNonce}
                isPrivateWorkspace={isPrivateWorkspace}
                onSelectFile={handleSelectFile}
                onNavigateFolder={handleNavigateFolder}
                onNavigateUp={handleNavigateUp}
                onCreateFolder={handleCreateFolder}
                onDeleteFolder={handleDeleteFolder}
                onUploadFiles={handleUploadFiles}
                onExportFolderZip={handleExportFolderZip}
                onPin={handlePin}
                onUnpin={handleUnpin}
                onDownload={handleDownload}
                onSaveAs={handleSaveAs}
                onOpenExternal={handleOpenExternal}
                onPreview={handlePreview}
                onDelete={handleDelete}
                onVoteDelete={handleVoteDelete}
                onUnvoteDelete={handleUnvoteDelete}
                onVoteKeep={handleVoteKeep}
                onUnvoteKeep={handleUnvoteKeep}
                onEvictLocal={handleEvictLocal}
                onMove={handlePromptMove}
                onMoveToFolder={handleMoveToFolder}
                onRate={handleRate}
                onToggleStar={handleToggleStar}
                onReportDangerous={handleReportDangerous}
                onBlockFile={handleBlockFile}
                onInspectSecurity={handleInspectSecurity}
                onNotify={handleNotify}
                showAllFavorites={showAllFavorites}
                onToggleAllFavorites={handleToggleAllFavorites}
                onFileUploaded={handleFileUploaded}
                onTriggerUpload={handleTriggerUpload}
              />
            </>
          )}

          {currentView === 'pdf' && (
            <ViewerErrorBoundary
              viewerName="PDF viewer"
              resetKey={`pdf-${selectedHash ?? ''}-${viewerRetryKey}`}
              onRetry={handleRetryPdfViewer}
              onClose={() => setCurrentView('explorer')}
            >
              <Suspense fallback={<ViewerLoadingFallback label="Loading PDF viewer..." />}>
                <LazyPdfViewer
                  data={pdfData}
                  isLoading={pdfLoading}
                  onClose={() => setCurrentView('explorer')}
                />
              </Suspense>
            </ViewerErrorBoundary>
          )}

          {currentView === 'markdown' && (
            <ViewerErrorBoundary
              viewerName="Markdown editor"
              resetKey={`markdown-${markdownHash ?? ''}-${viewerRetryKey}`}
              onRetry={handleRetryMarkdownEditor}
              onClose={() => setCurrentView('explorer')}
            >
              <Suspense fallback={<ViewerLoadingFallback label="Loading Markdown editor..." />}>
                <LazyMarkdownEditor
                  hash={markdownHash ?? undefined}
                  fileName={markdownName || undefined}
                  initialContent={markdownHash ? '' : '# Notes & Markdown Preview\n\nEdit notes here or preview documents.'}
                  onSave={async (newContent) => {
                    if (!markdownHash) return;
                    const newHash = await invoke<string>('save_note', {
                      hash: markdownHash,
                      name: markdownName,
                      content: newContent,
                    });
                    if (newHash !== markdownHash) {
                      setMarkdownHash(newHash);
                      setSelectedHash(newHash);
                      await loadWorkspaceFiles();
                      refetchStats();
                    }
                  }}
                  onClose={() => setCurrentView('explorer')}
                />
              </Suspense>
            </ViewerErrorBoundary>
          )}

          {currentView === 'settings' && (
            <SettingsWorkbench
              stats={stats}
              onStatsUpdated={refetchStats}
              onBackToFiles={() => setCurrentView('explorer')}
              onRerunOnboarding={() => setShowOnboardingModal(true)}
              targetSection={settingsSection}
              targetSectionNonce={settingsSectionNonce}
              hasActiveTransfer={hasActiveTransfer}
            />
          )}
        </main>
      </div>

      {/* Floating Upload Queue Notification Drawer */}
      <UploadQueueDrawer
        queue={uploadQueue}
        onDismiss={handleDismissUpload}
        onRetry={handleRetryUpload}
        onClearAll={handleClearUploadQueue}
      />

      {/* Persistent Bottom Status & Telemetry Bar */}
      <TelemetryBar 
        stats={stats} 
        networkProfile={networkProfile}
        importProgress={importProgress}
        activeWorkspace={activeWorkspace}
        onOpenSettings={() => openSettingsSection('storage-cache')}
        onOpenNetworkSettings={() => openSettingsSection('network-peers')}
        onOpenBandwidthSettings={() => openSettingsSection('bandwidth-battery')}
        onOpenWorkspacesSettings={() => openSettingsSection('workspaces')}
      />

      {/* ZIP Archive Import Security & Extraction Warning Modal */}
      <ZipImportModal
        isOpen={showZipModal}
        file={pendingZipFile}
        targetFolder={
          currentPrefix
            ? `${activeWorkspaceName} (${isPrivateWorkspace ? 'Private' : 'Public'}) / ${currentPrefix}`
            : `${activeWorkspaceName} (${isPrivateWorkspace ? 'Private' : 'Public'})`
        }
        onUnpack={handleExecuteZipUnpack}
        onUploadAsZip={handleExecuteUploadAsZip}
        onCancel={handleCancelZipModal}
      />

      {/* Community Threat Quarantine & Security Details Modal */}
      <SecurityDetailsModal
        isOpen={Boolean(securityModalTarget)}
        file={securityModalTarget}
        onClose={() => setSecurityModalTarget(null)}
        onBlockFile={handleBlockFile}
        onReportDangerous={handleReportDangerous}
      />

      {/* Non-intrusive Update Available Toast (R23.3) */}
      <StatusBanner
        urgency="polite"
        atomic={false}
        visible={Boolean(availableUpdate)}
        keepMounted
        className="fixed bottom-12 right-6 bg-slate-900 text-white p-4 rounded-xl shadow-2xl border border-slate-700 z-50 max-w-sm animate-in fade-in slide-in-from-bottom-4"
      >
        {availableUpdate && (
          <div className="flex items-start gap-3">
            <Sparkles className="w-5 h-5 text-blue-400 shrink-0 mt-0.5" />
            <div className="flex-1 min-w-0">
              <div className="font-semibold text-xs text-white">Update Available: v{availableUpdate.version}</div>
              <p className="text-[11px] text-slate-300 mt-1 line-clamp-2">{availableUpdate.notes}</p>
              {downloadProgress && (
                <div className="mt-2.5 p-2 bg-slate-800/80 rounded-lg space-y-1">
                  <div className="flex justify-between text-[10px] text-blue-300 font-mono">
                    <span>Downloading: {(downloadProgress.downloaded_bytes / (1024 * 1024)).toFixed(1)} / {(downloadProgress.total_bytes / (1024 * 1024)).toFixed(1)} MB</span>
                    <span>{downloadProgress.percentage.toFixed(0)}%</span>
                  </div>
                  <ProgressBar
                    value={downloadProgress.percentage}
                    label={`Update download progress for v${availableUpdate.version}`}
                    className="w-full bg-slate-700 rounded-full h-1.5 overflow-hidden"
                    indicatorClassName="bg-blue-400 h-1.5 rounded-full transition-all duration-150"
                  />
                </div>
              )}
              <div className="flex flex-wrap items-center gap-2 mt-3">
                <button
                  onClick={handleUpdateAndRestartNow}
                  disabled={isUpdatingNow}
                  className="px-3 py-1 bg-blue-600 hover:bg-blue-500 text-white rounded text-xs font-semibold cursor-pointer shadow-xs disabled:opacity-50 flex items-center gap-1.5"
                >
                  {isUpdatingNow && <RefreshCw className="w-3.5 h-3.5 animate-spin" />}
                  <span>{isUpdatingNow ? 'Downloading & Restarting...' : 'Update & Restart Now'}</span>
                </button>
                <button
                  onClick={handleApplyUpdateOnRestart}
                  disabled={isUpdatingNow}
                  className="px-2.5 py-1 bg-slate-800 hover:bg-slate-700 text-slate-200 border border-slate-600 rounded text-xs font-medium cursor-pointer disabled:opacity-50"
                >
                  On Next Restart
                </button>
                <button
                  onClick={handleDismissUpdateToast}
                  disabled={isUpdatingNow}
                  className="px-2 py-1 text-slate-400 hover:text-white text-xs cursor-pointer disabled:opacity-50"
                >
                  Later
                </button>
              </div>
            </div>
            <IconButton
              label="Dismiss update notification"
              title="Dismiss"
              onClick={handleDismissUpdateToast}
              className="text-slate-400 hover:text-white rounded cursor-pointer"
            >
              <X className="w-4 h-4" />
            </IconButton>
          </div>
        )}
      </StatusBanner>

      {/* Quit Intercept / Safe Shutdown Confirmation Modal (R16.2/3, R23.3) */}
      <ModalDialog
        isOpen={showQuitModal}
        onClose={() => setShowQuitModal(false)}
        titleId="quit-modal-title"
        descriptionId="quit-modal-description"
        role="alertdialog"
        className="max-w-md"
        backdropClassName="backdrop:bg-black/60 backdrop:backdrop-blur-sm"
      >
        <div className="bg-white rounded-xl shadow-2xl w-full border border-gray-200 p-6 space-y-4">
          <div className="flex items-start gap-3">
            <div className="w-10 h-10 rounded-full bg-amber-50 text-amber-600 flex items-center justify-center border border-amber-200 shrink-0">
              <AlertTriangle className="w-5 h-5" aria-hidden="true" />
            </div>
            <div>
              <h3 id="quit-modal-title" className="text-sm font-bold text-gray-900">
                {isUpdatePending
                  ? 'Update Ready to Install'
                  : soleSeedsOnQuit.length > 0
                  ? 'Sole Seed Shutdown Warning'
                  : 'Exit P2P Workspace'}
              </h3>
              <p id="quit-modal-description" className="text-xs text-gray-600 mt-1 leading-relaxed">
                {isUpdatePending
                  ? 'A downloaded update is ready to install. Do you want to apply it now and restart, or close without installing?'
                  : soleSeedsOnQuit.length > 0
                  ? `Warning: You are currently the ONLY active online seed for ${soleSeedsOnQuit.length} course file(s). If you close the app now, these files will be unavailable to your peers until you return.`
                  : 'Are you sure you want to exit P2PStud? Background seeding will stop.'}
              </p>
            </div>
          </div>

          <div className="flex items-center justify-end gap-2 pt-2 border-t border-gray-100">
            <button
              type="button"
              onClick={() => setShowQuitModal(false)}
              className="px-3 py-1.5 text-xs text-gray-600 hover:bg-gray-100 rounded-lg font-medium cursor-pointer"
            >
              Cancel
            </button>
            <button
              type="button"
              onClick={handleMinimizeToTray}
              className="px-3 py-1.5 text-xs bg-gray-100 hover:bg-gray-200 text-gray-700 rounded-lg font-medium cursor-pointer"
              title="Keep seeding in background while hiding the window"
            >
              Minimize to Tray
            </button>
            {isUpdatePending ? (
              <>
                <button
                  type="button"
                  onClick={() => handleConfirmExit(false)}
                  className="px-3 py-1.5 text-xs bg-gray-100 hover:bg-gray-200 text-gray-700 rounded-lg font-medium cursor-pointer"
                >
                  Quit Without Installing
                </button>
                <button
                  type="button"
                  onClick={() => handleConfirmExit(true)}
                  className="px-4 py-1.5 text-xs bg-blue-600 hover:bg-blue-700 text-white rounded-lg font-semibold shadow-xs cursor-pointer"
                >
                  Install & Restart
                </button>
              </>
            ) : (
              <button
                type="button"
                onClick={() => handleConfirmExit(false)}
                className={`px-4 py-1.5 text-xs text-white rounded-lg font-semibold shadow-xs cursor-pointer ${
                  soleSeedsOnQuit.length > 0 ? 'bg-red-600 hover:bg-red-700' : 'bg-gray-900 hover:bg-gray-800'
                }`}
              >
                {soleSeedsOnQuit.length > 0 ? 'Quit Anyway' : 'Quit'}
              </button>
            )}
          </div>
        </div>
      </ModalDialog>

      {/* Add Custom Quick Filter Modal */}
      <ModalDialog
        isOpen={showAddFilterModal}
        onClose={() => setShowAddFilterModal(false)}
        titleId="add-filter-modal-title"
        initialFocusRef={filterNameInputRef}
        className="max-w-sm"
        backdropClassName="backdrop:bg-black/40"
      >
        <div className="bg-white rounded-xl shadow-xl w-full p-5 space-y-4 animate-in fade-in zoom-in-95">
          <div className="flex items-center justify-between">
            <h3 id="add-filter-modal-title" className="text-sm font-bold text-gray-900 flex items-center gap-2">
              <Filter className="w-4 h-4 text-blue-600" aria-hidden="true" />
              Add Custom Quick Filter
            </h3>
            <IconButton
              label="Close custom filter dialog"
              title="Close"
              onClick={() => setShowAddFilterModal(false)}
              className="text-fg-icon hover:text-gray-600 p-1 cursor-pointer"
            >
              ✕
            </IconButton>
          </div>
          <form onSubmit={handleAddCustomFilter} className="space-y-3">
            <FormField
              id="custom-filter-label"
              label="Filter Label"
              labelClassName="block text-[11px] font-semibold text-gray-700 mb-1"
            >
              {(controlProps) => (
                <input
                  {...controlProps}
                  ref={filterNameInputRef}
                  type="text"
                  placeholder="e.g. Python Scripts, Datasets"
                  value={newFilterName}
                  onChange={(e) => setNewFilterName(e.target.value)}
                  className="w-full px-3 py-1.5 border border-gray-300 rounded-lg text-xs focus:border-blue-500"
                />
              )}
            </FormField>
            <FormField
              id="custom-filter-extensions"
              label="File Extensions or Keywords (comma-separated)"
              labelClassName="block text-[11px] font-semibold text-gray-700 mb-1"
              description="Files matching any of these extensions will be displayed when this filter is clicked."
              descriptionClassName="text-[10px] text-fg-muted mt-1"
            >
              {(controlProps) => (
                <input
                  {...controlProps}
                  type="text"
                  placeholder="e.g. .py, .ipynb or .csv, .parquet"
                  value={newFilterExts}
                  onChange={(e) => setNewFilterExts(e.target.value)}
                  className="w-full px-3 py-1.5 border border-gray-300 rounded-lg text-xs focus:border-blue-500"
                />
              )}
            </FormField>
            <div className="flex items-center justify-end gap-2 pt-2 border-t border-gray-100">
              <button
                type="button"
                onClick={() => setShowAddFilterModal(false)}
                className="px-3 py-1.5 text-xs text-gray-600 hover:bg-gray-100 rounded-lg font-medium cursor-pointer"
              >
                Cancel
              </button>
              <button
                type="submit"
                disabled={!newFilterName.trim() || !newFilterExts.trim()}
                className="px-3.5 py-1.5 text-xs font-semibold bg-blue-600 text-white rounded-lg hover:bg-blue-700 disabled:opacity-50 cursor-pointer shadow-xs"
              >
                Create Filter
              </button>
            </div>
          </form>
        </div>
      </ModalDialog>

      {/* Settings-triggered Onboarding Wizard Modal (dismissible, Settings stays mounted underneath) */}
      {showOnboardingModal && (
        <OnboardingWizard
          isOpen={showOnboardingModal}
          onComplete={() => {
            setShowOnboardingModal(false);
            setOnboardingComplete(true);
          }}
          onCancel={() => setShowOnboardingModal(false)}
        />
      )}
    </div>
  );
}
