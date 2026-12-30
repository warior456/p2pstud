import React, { useState, useEffect, useRef, useMemo, useCallback, lazy, Suspense } from 'react';
import * as Dialog from '@radix-ui/react-dialog';
import { 
  FolderGit2, 
  Settings, 
  RefreshCw,
  Wifi,
  TriangleExclamationPoint,
  Shield,
  X,
  Power,
  Plus,
  Trash,
  Funnel,
  LoaderCircle,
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
  SelectedFileInfo,
  NativeFileDropPayload,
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
import { useSoleSeedFiles } from './hooks/useSoleSeedFiles';
import {
  useSharedNetworkProfile,
  useSharedWorkspaces,
} from './hooks/useSharedWorkspaceState';
import { areFileEntriesEqual, areStringArraysEqual } from './utils/equality';
import { toggleSelectionHash } from './utils/selection';
import {
  switchWorkspaceDatabase,
  setWorkspaceSyncEnabled,
  renameWorkspaceDatabase,
} from './utils/workspaceController';
import { Breadcrumbs } from './components/Explorer/Breadcrumbs';
import { ExplorerCommandToolbar, SearchScope } from './components/Explorer/ExplorerCommandToolbar';
import { FileTree } from './components/Explorer/FileTree';
import { isDangerousFile } from './components/Explorer/FileRow';
import { ViewerErrorBoundary } from './components/Viewers/ViewerErrorBoundary';
import { OfficeDocumentPreview } from './components/Viewers/OfficeDocumentPreview';
import { SettingsWorkbench } from './components/Settings/SettingsWorkbench';
import type { SettingsSectionId } from './components/Settings/settingsRegistry';
import { TelemetryBar } from './components/Footer/TelemetryBar';
import { readFileBytes } from './utils/readFileBytes';
import { uploadFileBytes, importZipBytes } from './utils/uploadBinaryIpc';
import { OfflineBanner } from './components/OfflineBanner';
import { SoleSeedBanner } from './components/SoleSeedBanner';
import { BannerRail, BannerRailItem } from './components/BannerRail';
import { OverlayStack } from './components/OverlayStack';
import { FormField, IconButton, StatusBanner } from './components/ui';
import { ImportingBanner } from './components/ImportingBanner';
import { OnboardingWizard } from './components/Onboarding/OnboardingWizard';
import { ZipImportModal, ZipFileItem } from './components/Explorer/ZipImportModal';
import { SecurityDetailsModal } from './components/Modals/SecurityDetailsModal';
import { ModalDialog } from './components/Modals/ModalDialog';
import { DialogProvider, useDialog } from './components/Modals/DialogProvider';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { isSameNodeId, toCanonicalHexNodeId } from './utils/nodeId';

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

const IMAGE_PREVIEW_EXTENSIONS = ['.png', '.jpg', '.jpeg', '.gif', '.webp', '.bmp'];
const CODE_PREVIEW_EXTENSIONS = [
  '.json', '.csv', '.ts', '.tsx', '.js', '.jsx', '.py', '.rs', '.c', '.cpp',
  '.h', '.hpp', '.java', '.go', '.toml', '.yaml', '.yml', '.xml', '.sql', '.css',
  '.sh', '.log', '.ini',
];
const OFFICE_DOCUMENT_EXTENSIONS = ['.docx', '.pptx', '.xlsx', '.odt', '.ods', '.odp', '.rtf'];

const loadPdfViewer = () =>
  import('./components/Viewers/PdfViewer').then((module) => ({
    default: module.PdfViewer,
  }));

const loadMarkdownEditor = () =>
  import('./components/Viewers/MarkdownEditor').then((module) => ({
    default: module.MarkdownEditor,
  }));

const loadImageViewer = () =>
  import('./components/Viewers/ImageViewer').then((module) => ({
    default: module.ImageViewer,
  }));

const loadCodePreviewViewer = () =>
  import('./components/Viewers/CodePreviewViewer').then((module) => ({
    default: module.CodePreviewViewer,
  }));

let LazyPdfViewer = lazy(loadPdfViewer);
let LazyMarkdownEditor = lazy(loadMarkdownEditor);
let LazyImageViewer = lazy(loadImageViewer);
let LazyCodePreviewViewer = lazy(loadCodePreviewViewer);

function ViewerLoadingFallback({ label }: { label: string }) {
  return (
    <div
      role="status"
      aria-live="polite"
      className="flex-1 flex flex-col items-center justify-center gap-2 bg-gray-50 text-gray-500 p-6"
    >
      <LoaderCircle className="w-8 h-8 animate-spin text-blue-500" />
      <p className="text-sm font-medium">{label}</p>
    </div>
  );
}

export default function App() {
  return (
    <DialogProvider>
      <AppContent />
    </DialogProvider>
  );
}

function AppContent() {
  const { confirm, prompt, notify: enqueueToast } = useDialog();
  const [onboardingComplete, setOnboardingComplete] = useState<boolean | null>(null);
  const [showOnboardingModal, setShowOnboardingModal] = useState<boolean>(false);
  const {
    workspaces,
    refreshWorkspaces: loadWorkspaces,
    setWorkspaces,
  } = useSharedWorkspaces();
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
  const pendingRetryPrefixRef = useRef<string | undefined>(undefined);
  const zipActionInFlightRef = useRef<boolean>(false);
  const [paths, setPaths] = useState<string[]>(['Default Network (Open Swarm)']);
  const [files, setFiles] = useState<FileEntry[]>([]);
  const [isLoadingFiles, setIsLoadingFiles] = useState<boolean>(true);
  const isLoadingFilesRef = useRef<boolean>(true);
  isLoadingFilesRef.current = isLoadingFiles;
  const [customFolders, setCustomFolders] = useState<string[]>([]);
  const [uploadQueue, setUploadQueue] = useState<UploadItem[]>([]);
  const uploadQueueRef = useRef<UploadItem[]>([]);
  uploadQueueRef.current = uploadQueue;
  const [activeUploadCount, setActiveUploadCount] = useState<number>(0);
  const activeUploadCountRef = useRef<number>(0);
  const [selectedHash, setSelectedHash] = useState<string | null>(null);
  const [currentView, setCurrentView] = useState<
    'explorer' | 'pdf' | 'markdown' | 'image' | 'code' | 'office' | 'settings'
  >('explorer');
  const [settingsSection, setSettingsSection] = useState<SettingsSectionId>('storage-cache');
  const [settingsCardId, setSettingsCardId] = useState<string | null>(null);
  const [settingsSectionNonce, setSettingsSectionNonce] = useState<number>(0);
  const openSettingsSection = useCallback((section: SettingsSectionId, cardId?: string | null) => {
    setCurrentView('settings');
    setSettingsSection(section);
    setSettingsCardId(cardId ?? null);
    setSettingsSectionNonce((n) => n + 1);
  }, []);
  const [searchQuery, setSearchQuery] = useState('');
  const [searchScope, setSearchScope] = useState<SearchScope>('folder');
  const searchInputRef = useRef<HTMLInputElement>(null);
  const [showAllFavorites, setShowAllFavorites] = useState(false);
  const [soleSeedFilterHashes, setSoleSeedFilterHashes] = useState<Set<string> | null>(null);
  const [showPendingDeletionOnly, setShowPendingDeletionOnly] = useState<boolean>(false);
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
  const [pdfFile, setPdfFile] = useState<FileEntry | null>(null);
  const [pdfLoadError, setPdfLoadError] = useState<string | null>(null);
  const [markdownHash, setMarkdownHash] = useState<string | null>(null);
  const markdownHashRef = useRef<string | null>(null);
  markdownHashRef.current = markdownHash;
  const [markdownName, setMarkdownName] = useState<string>('');
  const markdownNameRef = useRef<string>('');
  markdownNameRef.current = markdownName;
  const [previewFile, setPreviewFile] = useState<FileEntry | null>(null);
  const [viewerRetryKey, setViewerRetryKey] = useState(0);
  const pdfLoadRequestIdRef = useRef(0);
  const {
    networkProfile,
    refreshNetworkProfile,
  } = useSharedNetworkProfile();
  const {
    soleSeedFiles,
    isDismissed: isSoleSeedDismissed,
    dismiss: dismissSoleSeed,
  } = useSoleSeedFiles();
  const [catalogError, setCatalogErrorState] = useState<string | null>(null);
  const catalogErrorRef = useRef<string | null>(null);
  const setCatalogError = useCallback((next: string | null) => {
    if (catalogErrorRef.current !== next) {
      catalogErrorRef.current = next;
      setCatalogErrorState(next);
    }
  }, []);

  const handleNotify = useCallback(
    (message: string, variant: 'info' | 'success' | 'error' = 'info') => {
      enqueueToast(message, { variant });
    },
    [enqueueToast]
  );

  const fileMutationSeqRef = useRef<Map<string, number>>(new Map());

  const fileInputRef = useRef<HTMLInputElement>(null);
  const zipInputRef = useRef<HTMLInputElement>(null);
  const [importingZip, setImportingZip] = useState<boolean>(false);
  const [pendingZipFile, setPendingZipFile] = useState<ZipFileItem | null>(null);
  const [showZipModal, setShowZipModal] = useState<boolean>(false);
  const [selectedHashes, setSelectedHashes] = useState<string[]>([]);
  const [importProgress, setImportProgress] = useState<ImportProgress | null>(null);
  const [isNativeDragging, setIsNativeDragging] = useState<boolean>(false);
  const lastNativeDropAtRef = useRef<number>(0);
  const canAcceptNativeDropRef = useRef<boolean>(false);
  const handleUploadSelectedFilesRef = useRef<(selected: SelectedFileInfo[]) => Promise<void>>(
    async () => {}
  );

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
    setRenamingWorkspaceDb(null);
    setRenameWorkspaceDraft('');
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
    setSearchScope('all');
    setNewFilterName('');
    setNewFilterExts('');
    setShowAddFilterModal(false);
    enqueueToast(`Added quick filter "${name}"`, { variant: 'success' });
  };

  const handleDeleteCustomFilter = (filterId: string, filterName: string, e: React.MouseEvent) => {
    e.stopPropagation();
    setCustomQuickFilters((prev) => prev.filter((f) => f.id !== filterId));
    if (activeFilterId === filterId) {
      setActiveFilterId(null);
    }
    enqueueToast(`Removed filter "${filterName}"`, { variant: 'info' });
  };

  // Listen for backend import progress events
  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | undefined;
    listen<ImportProgress>('import-progress', (event) => {
      if (!active) return;
      setImportProgress(event.payload);
      if (event.payload.status === 'completed') {
        loadWorkspaceFiles();
        loadWorkspaceFolders();
        refetchStats();
        setTimeout(() => {
          if (active) {
            setImportProgress((curr) => (curr?.status === 'completed' ? null : curr));
          }
        }, 3500);
      }
    })
      .then((unsub) => {
        if (!active) {
          unsub();
        } else {
          unlisten = unsub;
        }
      })
      .catch((err) => {
        console.warn('Could not register import-progress listener:', err);
      });

    return () => {
      active = false;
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
      activeUploadCount > 0 ||
      uploadQueue.some((item) => isActiveUploadStage(item.status)) ||
      importingZip ||
      importProgress?.status === 'importing' ||
      showZipModal ||
      pendingZipFile !== null,
    [activeUploadCount, uploadQueue, importingZip, importProgress, showZipModal, pendingZipFile]
  );

  useEffect(() => {
    void loadWorkspaces(false);
  }, [loadWorkspaces]);

  useEffect(() => {
    void refreshNetworkProfile(false);
    const onFocus = () => {
      void refreshNetworkProfile(true);
    };
    window.addEventListener('focus', onFocus);
    return () => {
      window.removeEventListener('focus', onFocus);
    };
  }, [refreshNetworkProfile]);

  // Low-frequency safety poll (60s), paused when hidden
  useInterval(() => {
    void refreshNetworkProfile(true);
  }, 60000);

  const runQuitCheck = useCallback(
    async (options: { trackVerifying: boolean; onError: 'open-modal' | 'exit' }) => {
      try {
        if (options.trackVerifying) {
          setIsVerifyingQuit(true);
        }
        const soleSeeds = await invoke<any[]>('get_sole_seed_files');
        const pending = await invoke<string | null>('get_setting', { key: 'update_pending' });
        const isPending = pending === 'true';
        if (options.trackVerifying) {
          setIsVerifyingQuit(false);
        }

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
        if (options.trackVerifying) {
          setIsVerifyingQuit(false);
        }
        if (options.onError === 'open-modal') {
          setShowQuitModal(true);
        } else {
          await invoke('confirm_app_exit', { installUpdate: false });
        }
      }
    },
    []
  );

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
      listen<{ ssid: string }>('network-new-ssid', (e) => {
        void refreshNetworkProfile(true);
        enqueueToast(`Connected to new network: ${e.payload.ssid}`, { variant: 'info' });
      })
    );

    trackUnlisten(
      listen<{ hash: string }>('scarcity-replicated', () => {
        enqueueToast(`Defended rare file! Cached endangered sole-seed file.`, { variant: 'success' });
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
        isLoadingFilesRef.current = true;
        setIsLoadingFiles(true);
        customFoldersRef.current = [];
        setCustomFolders([]);
        uploadQueueRef.current = [];
        setUploadQueue([]);
        pendingRetryDismissIdRef.current = null;
        pendingRetryPrefixRef.current = undefined;
        setShowZipModal(false);
        setPendingZipFile(null);
        setSecurityModalTarget(null);
        setRenamingWorkspaceDb(null);
        setRenameWorkspaceDraft('');
        setSearchQuery('');
        setSearchScope('folder');
        setActiveFilterId(null);
        setShowAllFavorites(false);
        setSoleSeedFilterHashes(null);
        setShowPendingDeletionOnly(false);
        setSelectedHash(null);
        setSelectedHashes([]);
        pdfLoadRequestIdRef.current += 1;
        setPdfFile(null);
        setPdfData(null);
        setPdfLoadError(null);
        setPdfLoading(false);
        setMarkdownHash(null);
        setMarkdownName('');
        setPreviewFile(null);
        setCurrentView((prev) =>
          prev === 'pdf' ||
          prev === 'markdown' ||
          prev === 'image' ||
          prev === 'code' ||
          prev === 'office'
            ? 'explorer'
            : prev
        );

        const updatedWorkspaces = await loadWorkspaces(true);
        if (workspaceGenRef.current !== gen) return;

        const nextActive = updatedWorkspaces.find((w) => w.is_active) ?? null;
        activeWorkspaceRef.current = nextActive;
        const nextRootLabel = getSafeWorkspaceLabel(nextActive);
        setPaths([nextRootLabel]);

        loadWorkspaceFiles();
        loadWorkspaceFolders();
        refetchStats();
        void refreshNetworkProfile(true);

        if (nextActive) {
          const modeLabel = nextActive.network_secret ? 'Private' : 'Public';
          enqueueToast(`Switched workspace to ${nextRootLabel} (${modeLabel})`, { variant: 'info' });
        } else {
          enqueueToast('Switched active workspace', { variant: 'info' });
        }
      })
    );

    trackUnlisten(
      listen('workspace-sync-updated', () => {
        void loadWorkspaces(true);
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
      listen('native-drag-enter', () => {
        if (
          canAcceptNativeDropRef.current &&
          !document.querySelector('dialog[open], [aria-modal="true"]')
        ) {
          setIsNativeDragging(true);
        }
      })
    );

    trackUnlisten(
      listen('native-drag-leave', () => {
        setIsNativeDragging(false);
      })
    );

    trackUnlisten(
      listen<NativeFileDropPayload>('native-file-drop', (e) => {
        setIsNativeDragging(false);
        lastNativeDropAtRef.current = Date.now();
        if (
          !canAcceptNativeDropRef.current ||
          document.querySelector('dialog[open], [aria-modal="true"]')
        ) {
          return;
        }
        const payload = e.payload;
        if (!payload) return;
        if (payload.rejected && payload.rejected.length > 0) {
          const summary =
            payload.rejected.length === 1
              ? `Cannot upload dropped item: ${payload.rejected[0]}.`
              : `Skipped ${payload.rejected.length} unsupported dropped items: ${payload.rejected.slice(0, 2).join('; ')}.`;
          enqueueToast(summary, { variant: 'error' });
        }
        if (payload.files && payload.files.length > 0) {
          void handleUploadSelectedFilesRef.current(payload.files);
        }
      })
    );

    trackUnlisten(
      listen('app-quit-requested', () =>
        runQuitCheck({ trackVerifying: false, onError: 'open-modal' })
      )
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
    } finally {
      if (workspaceGenRef.current === gen && isLoadingFilesRef.current) {
        isLoadingFilesRef.current = false;
        setIsLoadingFiles(false);
      }
    }
  }, [setCatalogError]);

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

  const runUploadPipeline = useCallback(
    async <T,>(
      entries: T[],
      adapter: {
        getName: (entry: T) => string;
        getSize: (entry: T) => number;
        buildZipPayload: (zipEntry: T) => ZipFileItem;
        uploadEntry: (
          entry: T,
          targetName: string,
          markUploading: () => void,
          isStale: () => boolean
        ) => Promise<boolean>;
        errorLogPrefix: string;
        clearRetryFieldsOnComplete?: boolean;
        getRetryPatchOnError?: (queue: UploadItem[], entry: T, itemId: string) => Partial<UploadItem>;
        resetFileInputIfNoZips?: boolean;
        overridePrefix?: string;
      }
    ) => {
      if (entries.length === 0) return;

      const gen = workspaceGenRef.current;
      const workspaceDbFile = activeWorkspaceRef.current?.db_file;
      const effectivePrefix =
        adapter.overridePrefix !== undefined ? adapter.overridePrefix : currentPrefix;
      const isStale = () => workspaceGenRef.current !== gen;

      const zipFiles = entries.filter((f) => adapter.getName(f).toLowerCase().endsWith('.zip'));
      const regularFiles = entries.filter((f) => !adapter.getName(f).toLowerCase().endsWith('.zip'));

      if (zipFiles.length > 0) {
        if (zipFiles.length > 1) {
          enqueueToast(
            `Only one ZIP archive can be processed at a time. Opening "${adapter.getName(zipFiles[0])}" (${zipFiles.length - 1} other archive(s) skipped).`,
            { variant: 'warning' }
          );
        }
        setPendingZipFile(adapter.buildZipPayload(zipFiles[0]));
        setShowZipModal(true);
      }

      if (regularFiles.length === 0) return;

      activeUploadCountRef.current += 1;
      setActiveUploadCount(activeUploadCountRef.current);

      try {
        const newItems: UploadItem[] = regularFiles.map((f) => {
          const entryName = adapter.getName(f);
          return {
            id: `${entryName}-${Date.now()}-${Math.random()}`,
            name: effectivePrefix ? `${effectivePrefix}${entryName}` : entryName,
            size_bytes: adapter.getSize(f),
            status: 'preparing',
            workspaceDbFile,
            targetFolderPrefix: effectivePrefix,
          };
        });

        setUploadQueue((prev) => [...prev, ...newItems]);

        for (let i = 0; i < regularFiles.length; i++) {
          if (isStale()) return;
          const entry = regularFiles[i];
          const item = newItems[i];
          const targetName = item.name;
          const markUploading = () => {
            setUploadQueue((prev) =>
              prev.map((q) => (q.id === item.id ? { ...q, status: 'uploading' } : q))
            );
          };

          try {
            const completed = await adapter.uploadEntry(entry, targetName, markUploading, isStale);
            if (!completed || isStale()) return;
            setUploadQueue((prev) =>
              prev.map((q) =>
                q.id === item.id
                  ? adapter.clearRetryFieldsOnComplete
                    ? {
                        ...q,
                        status: 'completed',
                        error: undefined,
                        retryFile: undefined,
                        retryBytes: undefined,
                      }
                    : { ...q, status: 'completed', error: undefined }
                  : q
              )
            );
          } catch (err) {
            console.error(adapter.errorLogPrefix, err);
            if (isStale()) return;
            setUploadQueue((prev) =>
              prev.map((q) => {
                if (q.id !== item.id) return q;
                const retryPatch = adapter.getRetryPatchOnError?.(prev, entry, item.id);
                return {
                  ...q,
                  status: 'error',
                  error: String(err),
                  ...retryPatch,
                };
              })
            );
          }
        }

        if (adapter.resetFileInputIfNoZips && fileInputRef.current && zipFiles.length === 0) {
          fileInputRef.current.value = '';
        }

        if (isStale()) return;
        await loadWorkspaceFiles();
        refetchStats();
      } finally {
        activeUploadCountRef.current = Math.max(0, activeUploadCountRef.current - 1);
        setActiveUploadCount(activeUploadCountRef.current);
      }
    },
    [currentPrefix, loadWorkspaceFiles, refetchStats, enqueueToast]
  );

  const handleUploadSelectedFiles = useCallback(
    async (selected: SelectedFileInfo[], overridePrefix?: string) => {
      if (!selected || selected.length === 0) return;
      await runUploadPipeline(selected, {
        getName: (f) => f.name,
        getSize: (f) => f.size_bytes,
        buildZipPayload: (zipFile) => ({
          name: zipFile.name,
          size_bytes: zipFile.size_bytes,
          path: zipFile.path,
        }),
        uploadEntry: async (f, targetName, markUploading) => {
          markUploading();
          await invoke('upload_file_path', { filePath: f.path, targetName });
          return true;
        },
        errorLogPrefix: 'Failed to upload file by path:',
        overridePrefix,
      });
    },
    [runUploadPipeline]
  );

  const canAcceptNativeDrop =
    onboardingComplete === true &&
    !showOnboardingModal &&
    currentView === 'explorer' &&
    switchingWorkspaceDb === null &&
    !importingZip &&
    !showZipModal &&
    !showQuitModal &&
    !showAddFilterModal &&
    !securityModalTarget &&
    !isNavDrawerOpen;

  useEffect(() => {
    handleUploadSelectedFilesRef.current = handleUploadSelectedFiles;
  }, [handleUploadSelectedFiles]);

  useEffect(() => {
    canAcceptNativeDropRef.current = canAcceptNativeDrop;
    if (!canAcceptNativeDrop) {
      setIsNativeDragging(false);
    }
    void invoke('set_native_drop_enabled', { enabled: canAcceptNativeDrop }).catch(() => {});
  }, [canAcceptNativeDrop]);

  useEffect(() => {
    return () => {
      void invoke('set_native_drop_enabled', { enabled: false }).catch(() => {});
    };
  }, []);

  const handleTriggerUpload = useCallback(async () => {
    try {
      const selected = await invoke<SelectedFileInfo[] | null>('pick_files_dialog');
      if (selected && selected.length > 0) {
        await handleUploadSelectedFiles(selected);
      }
    } catch (err) {
      console.warn('Native file picker dialog error, falling back to input:', err);
      pendingRetryDismissIdRef.current = null;
      pendingRetryPrefixRef.current = undefined;
      fileInputRef.current?.click();
    }
  }, [handleUploadSelectedFiles]);

  const handleUploadFiles = useCallback(
    async (selectedFiles: FileList | File[], overridePrefix?: string) => {
      if (!selectedFiles || selectedFiles.length === 0) return;
      const fileList: File[] = [];
      for (let i = 0; i < selectedFiles.length; i++) {
        const f = selectedFiles[i];
        if (f) fileList.push(f);
      }
      await runUploadPipeline(fileList, {
        getName: (f) => f.name,
        getSize: (f) => f.size,
        // Lazily read bytes only when the user confirms Unpack / Upload as ZIP (memory-safe & AUDIT-09 compliant).
        buildZipPayload: (zipFile) => ({
          name: zipFile.name,
          size_bytes: zipFile.size,
          file: zipFile,
        }),
        uploadEntry: async (file, targetName, markUploading, isStale) => {
          // SECURITY (AUDIT-09): HTML5 drop / <input> files are never pre-approved by native
          // pick_files_dialog or window drag-drop, so stream raw binary bytes via upload_file_bytes.
          const buffer = await file.arrayBuffer();
          if (isStale()) return false;
          markUploading();
          await uploadFileBytes(targetName, buffer);
          return true;
        },
        errorLogPrefix: 'Failed to upload file:',
        clearRetryFieldsOnComplete: true,
        getRetryPatchOnError: (queue, file, itemId) => ({
          retryFile: canRetainRetryPayload(queue, file.size, itemId) ? file : undefined,
          retryBytes: undefined,
        }),
        resetFileInputIfNoZips: true,
        overridePrefix,
      });
    },
    [runUploadPipeline]
  );

  // Wave 3.10: Clear pending retry dismissal/prefix if the native <input type="file"> dialog is cancelled.
  useEffect(() => {
    const input = fileInputRef.current;
    if (!input) return;
    const handleCancel = () => {
      pendingRetryDismissIdRef.current = null;
      pendingRetryPrefixRef.current = undefined;
    };
    input.addEventListener('cancel', handleCancel);
    return () => {
      input.removeEventListener('cancel', handleCancel);
    };
  }, []);

  const handleExplorerHtmlDrop = useCallback(
    (droppedFiles: FileList | File[]) => {
      // Suppress duplicate HTML5 drop if Tauri's native drag-and-drop already handled this drop.
      if (Date.now() - lastNativeDropAtRef.current < 500) {
        return;
      }
      void handleUploadFiles(droppedFiles);
    },
    [handleUploadFiles]
  );

  const handleFileInputChange = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const dismissId = pendingRetryDismissIdRef.current;
    const retryPrefix = pendingRetryPrefixRef.current;
    pendingRetryDismissIdRef.current = null;
    pendingRetryPrefixRef.current = undefined;
    if (e.target.files && e.target.files.length > 0) {
      if (dismissId) {
        setUploadQueue((prev) => prev.filter((q) => q.id !== dismissId));
      }
      await handleUploadFiles(e.target.files, retryPrefix);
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
        summary = await importZipBytes(buffer, targetFolder);
      } else if (target.data) {
        summary = await importZipBytes(target.data, targetFolder);
      } else {
        throw new Error('No valid ZIP file target provided');
      }

      if (workspaceGenRef.current !== gen) return;
      const mb = (summary.total_bytes / (1024 * 1024)).toFixed(2);
      let msg = `Successfully imported ${summary.files_imported} file(s) (${mb} MB) from ${target.name}.`;
      if (summary.errors && summary.errors.length > 0) {
        msg += `\n\n${summary.errors.length} file(s) skipped:\n` + summary.errors.slice(0, 3).join('\n');
      }
      enqueueToast(msg, { variant: summary.errors.length > 0 ? 'warning' : 'success' });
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
      enqueueToast(`ZIP import failed: ${err}`, { variant: 'error' });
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
    activeUploadCountRef.current += 1;
    setActiveUploadCount(activeUploadCountRef.current);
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
        targetFolderPrefix: currentPrefix,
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
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === queueId ? { ...q, status: 'uploading' } : q))
        );
        await uploadFileBytes(targetName, buffer);
      } else if (target.data) {
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === queueId ? { ...q, status: 'uploading' } : q))
        );
        await uploadFileBytes(targetName, target.data);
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
      enqueueToast(`Uploaded archive "${target.name}" as single file.`, { variant: 'success' });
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
      activeUploadCountRef.current = Math.max(0, activeUploadCountRef.current - 1);
      setActiveUploadCount(activeUploadCountRef.current);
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

  const currentFolderVirtualPath = paths.length > 1 ? paths.slice(1).join('/') : '';

  const handleExportFolderZip = useCallback(async (folderNameOrPath: string, isFullVirtualPath = false) => {
    try {
      const virtualPath = isFullVirtualPath
        ? folderNameOrPath
        : currentPrefix
          ? `${currentPrefix}${folderNameOrPath}`
          : folderNameOrPath;
      const preflight = await invoke<ExportPreflightInfo>('export_folder_zip_preflight', {
        virtualPath,
      });

      if (preflight.locally_available === 0 && preflight.needs_download === 0) {
        enqueueToast(`Folder "${folderNameOrPath}" contains no files to export.`, {
          variant: 'info',
        });
        return;
      }

      if (preflight.needs_download > 0) {
        const total = preflight.locally_available + preflight.needs_download;
        const proceed = await confirm({
          title: 'Download & Export Folder as ZIP',
          message:
            `Export folder "${folderNameOrPath}" (${total} files total):\n\n` +
            `• ${preflight.locally_available} file(s) are cached locally.\n` +
            `• ${preflight.needs_download} file(s) must be downloaded from swarm peers.\n\n` +
            `Do you want to proceed with downloading and exporting?`,
          confirmLabel: 'Download & Export',
          cancelLabel: 'Cancel',
          variant: 'default',
        });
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
          enqueueToast(
            `Exporting "${folderNameOrPath}" to ZIP archive... (${event.payload.done}/${event.payload.total})`,
            { id: 'export-zip', variant: 'info', durationMs: null }
          );
        }
      );
      try {
        enqueueToast(`Exporting "${folderNameOrPath}" to ZIP archive...`, {
          id: 'export-zip',
          variant: 'info',
          durationMs: null,
        });
        await invoke('export_folder_zip', {
          virtualPath,
          destPath: savePath,
        });
        enqueueToast(`Successfully exported folder to:\n${savePath}`, {
          id: 'export-zip',
          variant: 'success',
        });
      } finally {
        unlistenExportProgress();
      }
    } catch (err) {
      console.error('Failed to export folder ZIP:', err);
      enqueueToast(`Folder export failed: ${err}`, {
        id: 'export-zip',
        variant: 'error',
      });
    }
  }, [currentPrefix, confirm, enqueueToast]);

  const handleExportCurrentFolderZip = useCallback(() => {
    if (!currentFolderVirtualPath) return;
    void handleExportFolderZip(currentFolderVirtualPath, true);
  }, [currentFolderVirtualPath, handleExportFolderZip]);

  const handleClassifyNetwork = useCallback(
    async (ssid: string, profile: 'campus' | 'trusted') => {
      try {
        await invoke('add_ssid_rule', { ssid, profile });
        await refreshNetworkProfile(true);
        enqueueToast(
          `Network "${ssid}" classified as ${profile === 'campus' ? 'Campus Stealth' : 'Trusted'}.`,
          { variant: 'success' }
        );
      } catch (err) {
        enqueueToast(`Failed to save network rule: ${err}`, { variant: 'error' });
      }
    },
    [refreshNetworkProfile, enqueueToast]
  );

  const handleApplyUpdateOnRestart = async () => {
    try {
      enqueueToast('Downloading update package...', {
        id: 'app-update',
        variant: 'info',
        durationMs: null,
      });
      await invoke('download_app_update');
      setIsUpdatePending(true);
      setAvailableUpdate(null);
      setDownloadProgress(null);
      enqueueToast('Update downloaded! It will install when you restart or update.', {
        id: 'app-update',
        variant: 'success',
      });
    } catch (err) {
      setDownloadProgress(null);
      enqueueToast(`Failed to stage update: ${err}`, {
        id: 'app-update',
        variant: 'error',
      });
    }
  };

  const handleUpdateAndRestartNow = async () => {
    try {
      setIsUpdatingNow(true);
      enqueueToast('Downloading update package...', {
        id: 'app-update',
        variant: 'info',
        durationMs: null,
      });
      await invoke('download_app_update');
      setIsUpdatePending(true);
      setDownloadProgress(null);

      // Wave 3.6: Always verify sole-seed files before restarting to apply an update.
      let soleSeeds: SoleSeedFile[] = [];
      try {
        const fetched = await invoke<SoleSeedFile[]>('get_sole_seed_files');
        if (Array.isArray(fetched)) {
          soleSeeds = fetched;
        }
      } catch (soleErr) {
        enqueueToast(
          `Update downloaded, but could not verify sole-seed files before restart: ${soleErr}`,
          { id: 'app-update', variant: 'error' }
        );
        setAvailableUpdate(null);
        return;
      }

      if (soleSeeds.length > 0) {
        setSoleSeedsOnQuit(soleSeeds);
        setAvailableUpdate(null);
        setShowQuitModal(true);
        enqueueToast(
          `Update ready — confirm restart below (${soleSeeds.length} sole-seeded file(s) active).`,
          { id: 'app-update', variant: 'warning' }
        );
        return;
      }

      enqueueToast('Download verified! Applying update...', {
        id: 'app-update',
        variant: 'info',
        durationMs: null,
      });
      await invoke('confirm_app_exit', { installUpdate: true });
    } catch (err) {
      setDownloadProgress(null);
      enqueueToast(`Failed to apply update: ${err}`, {
        id: 'app-update',
        variant: 'error',
      });
    } finally {
      setIsUpdatingNow(false);
    }
  };

  const handleDismissUpdateToast = async () => {
    setAvailableUpdate(null);
    try {
      await invoke('dismiss_app_update');
    } catch (err) {
      enqueueToast(`Failed to dismiss update notification: ${err}`, { variant: 'error' });
    }
  };

  const handleRequestQuit = () =>
    runQuitCheck({ trackVerifying: true, onError: 'exit' });

  const handleMinimizeToTray = async () => {
    setShowQuitModal(false);
    try {
      await invoke('hide_main_window');
    } catch (err) {
      enqueueToast(`Could not minimize to tray: ${err}`, { variant: 'error' });
    }
  };

  const handleConfirmExit = async (installUpdate: boolean) => {
    setShowQuitModal(false);
    try {
      await invoke('confirm_app_exit', { installUpdate });
    } catch (err) {
      enqueueToast(
        installUpdate ? `Failed to install update and restart: ${err}` : `Failed to exit application: ${err}`,
        { variant: 'error' }
      );
    }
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
    const folderName = await prompt({
      title: 'Create New Folder',
      message: currentPrefix
        ? `Enter a folder name inside "${currentPrefix.replace(/\/$/, '')}":`
        : 'Enter a name for the new folder:',
      label: 'Folder name',
      placeholder: 'e.g. Week 04, Labs, Past Exams',
      confirmLabel: 'Create Folder',
      required: true,
    });
    if (!folderName || !folderName.trim()) return;
    const cleanName = folderName.trim().replace(/[\/\\]/g, '-');
    const fullFolderPath = currentPrefix ? `${currentPrefix}${cleanName}` : cleanName;

    try {
      await invoke('create_folder', { folderPath: fullFolderPath });
      setCustomFolders((prev) => (prev.includes(fullFolderPath) ? prev : [...prev, fullFolderPath]));
      await loadWorkspaceFiles();
      enqueueToast(`Created folder "${cleanName}".`, { variant: 'success' });
    } catch (err) {
      console.error('Failed to create folder:', err);
      enqueueToast(`Failed to create folder: ${err}`, { variant: 'error' });
    }
  }, [currentPrefix, prompt, loadWorkspaceFiles, enqueueToast]);

  const handleDeleteFolder = useCallback(async (folderNameOrPath: string, isFullVirtualPath = false) => {
    const targetFolder = isFullVirtualPath
      ? folderNameOrPath
      : currentPrefix
        ? `${currentPrefix}${folderNameOrPath}`
        : folderNameOrPath;
    const targetPrefix = `${targetFolder}/`;
    const containedFiles = filesRef.current.filter(
      (f) => f.name === targetFolder || f.name.startsWith(targetPrefix)
    );

    // Deleting a folder must never remove other students' uploads.
    const foreignFiles = containedFiles.filter(
      (f) => f.owner_node_id && !isSameNodeId(f.owner_node_id, nodeId)
    );
    if (foreignFiles.length > 0) {
      enqueueToast(
        `Cannot delete "${folderNameOrPath}": it contains ${foreignFiles.length} file(s) uploaded by other peers. Only their owner can remove them.`,
        { variant: 'warning' }
      );
      return;
    }

    const accepted = await confirm({
      title: 'Delete Folder',
      message:
        containedFiles.length > 0
          ? `Folder "${folderNameOrPath}" contains ${containedFiles.length} file(s).\n\nAre you sure you want to permanently delete this folder and all ${containedFiles.length} file(s) inside it?`
          : `Are you sure you want to delete folder "${folderNameOrPath}"?`,
      confirmLabel: 'Delete Folder',
      cancelLabel: 'Cancel',
      variant: 'danger',
    });
    if (!accepted) return;

    try {
      await invoke('delete_folder', { folderPath: targetFolder, recursive: true });
      setCustomFolders((prev) => prev.filter((f) => f !== targetFolder && !f.startsWith(targetPrefix)));
      setFiles((prev) => prev.filter((f) => f.name !== targetFolder && !f.name.startsWith(targetPrefix)));
      setPaths((prev) =>
        prev.length > 1 && prev.slice(1).join('/') === targetFolder ? prev.slice(0, -1) : prev
      );
      await loadWorkspaceFiles();
      await loadWorkspaceFolders();
      refetchStats();
    } catch (err) {
      enqueueToast(`Failed to delete folder: ${err}`, { variant: 'error' });
    }
  }, [currentPrefix, nodeId, confirm, loadWorkspaceFiles, loadWorkspaceFolders, refetchStats, enqueueToast]);

  const handleDeleteCurrentFolder = useCallback(() => {
    if (!currentFolderVirtualPath) return;
    void handleDeleteFolder(currentFolderVirtualPath, true);
  }, [currentFolderVirtualPath, handleDeleteFolder]);

  const handleNavigateFolder = useCallback((folderName: string) => {
    setPaths((prev) => [...prev, folderName]);
    setSearchScope('folder');
    setSelectedHash(null);
    setSelectedHashes([]);
  }, []);

  const handleNavigateBreadcrumbs = (index: number) => {
    if (index === -1) {
      setPaths([activeWorkspaceName]);
    } else {
      setPaths(breadcrumbPaths.slice(0, index + 1));
    }
    setSoleSeedFilterHashes(null);
    setShowPendingDeletionOnly(false);
    setSearchScope('folder');
    setSelectedHash(null);
    setSelectedHashes([]);
    setCurrentView('explorer');
  };

  const handleSwitchWorkspace = useCallback(
    async (workspace: NetworkDatabaseInfo) => {
      if (switchingWorkspaceRef.current !== null || togglingSyncDb !== null) return;

      const hasActiveUpload =
        activeUploadCountRef.current > 0 ||
        uploadQueueRef.current.some((item) => isActiveUploadStage(item.status)) ||
        importingZip ||
        importProgress?.status === 'importing' ||
        showZipModal ||
        pendingZipFile !== null;

      if (hasActiveUpload) {
        enqueueToast(
          'Cannot switch workspaces while an upload or import is in progress. Please wait for it to finish.',
          { variant: 'warning' }
        );
        return;
      }

      const dbKey = workspace.db_file || '__default__';
      switchingWorkspaceRef.current = dbKey;
      setSwitchingWorkspaceDb(dbKey);
      try {
        const res = await switchWorkspaceDatabase({
          secret: workspace.network_secret,
          hasActiveTransfer: hasActiveUpload,
        });
        if (!res.ok) {
          enqueueToast(`Failed to switch workspace: ${res.error}`, { variant: 'error' });
          return;
        }
        setCurrentView('explorer');
        closeNavDrawer(true);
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
      enqueueToast,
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
        const res = await setWorkspaceSyncEnabled({
          secret: workspace.network_secret,
          enabled: nextEnabled,
        });
        if (!res.ok) {
          enqueueToast(`Failed to update workspace sync: ${res.error}`, { variant: 'error' });
          return;
        }
        if (Array.isArray(res.databases)) {
          setWorkspaces(res.databases);
        }
        enqueueToast(
          nextEnabled
            ? `Background sync enabled for ${safeLabel}`
            : `Background sync paused for ${safeLabel}`,
          { variant: 'info' }
        );
      } finally {
        setTogglingSyncDb(null);
      }
    },
    [togglingSyncDb, setWorkspaces, enqueueToast]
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
        const res = await renameWorkspaceDatabase({
          secret: workspace.network_secret,
          name: renameWorkspaceDraft,
        });
        if (!res.ok) {
          enqueueToast(`Failed to rename workspace: ${res.error}`, { variant: 'error' });
          return;
        }
        if (Array.isArray(res.databases)) {
          setWorkspaces(res.databases);
        }
        const trimmed = renameWorkspaceDraft.trim();
        setRenamingWorkspaceDb(null);
        setRenameWorkspaceDraft('');
        enqueueToast(
          trimmed ? `Renamed workspace to "${trimmed}"` : 'Reset workspace name to default',
          { variant: 'success' }
        );
      } finally {
        setSavingWorkspaceRename(false);
      }
    },
    [savingWorkspaceRename, renameWorkspaceDraft, setWorkspaces, enqueueToast]
  );

  const handleNavigateUp = useCallback(() => {
    setPaths((prev) => (prev.length > 1 ? prev.slice(0, -1) : prev));
    setSearchScope('folder');
    setSelectedHash(null);
    setSelectedHashes([]);
  }, []);

  const handleDismissUpload = (id: string) => {
    if (pendingRetryDismissIdRef.current === id) {
      pendingRetryDismissIdRef.current = null;
      pendingRetryPrefixRef.current = undefined;
    }
    setUploadQueue((prev) => prev.filter((item) => item.id !== id));
  };

  const handleRetryUpload = useCallback(async (id: string) => {
    if (retryingIdsRef.current.has(id)) return;
    const item = uploadQueueRef.current.find((q) => q.id === id);
    if (!item || item.status !== 'error') return;

    const currentDbFile = activeWorkspaceRef.current?.db_file;
    if (item.workspaceDbFile && item.workspaceDbFile !== currentDbFile) {
      enqueueToast(
        'Cannot retry upload from a different workspace. Switch back to the original workspace or re-upload the file here.',
        { variant: 'warning' }
      );
      return;
    }

    retryingIdsRef.current.add(id);
    activeUploadCountRef.current += 1;
    setActiveUploadCount(activeUploadCountRef.current);
    const gen = workspaceGenRef.current;

    try {
      if (item.retryFile || item.retryBytes) {
        setUploadQueue((prev) =>
          prev.map((q) => (q.id === id ? { ...q, status: 'preparing', error: undefined } : q))
        );

        try {
          let payload: ArrayBuffer | Uint8Array;
          if (item.retryFile) {
            const buffer = await item.retryFile.arrayBuffer();
            if (workspaceGenRef.current !== gen) return;
            payload = buffer;
          } else {
            payload = item.retryBytes!;
          }

          setUploadQueue((prev) =>
            prev.map((q) => (q.id === id ? { ...q, status: 'uploading' } : q))
          );
          await uploadFileBytes(item.name, payload);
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
      // Wave 3.10: Preserve the original target folder prefix across retries even if the user navigated away.
      const originalPrefix =
        item.targetFolderPrefix !== undefined
          ? item.targetFolderPrefix
          : item.name.includes('/')
            ? item.name.slice(0, item.name.lastIndexOf('/') + 1)
            : '';
      try {
        const selected = await invoke<SelectedFileInfo[] | null>('pick_files_dialog');
        if (workspaceGenRef.current !== gen) return;
        if (selected && selected.length > 0) {
          setUploadQueue((prev) => prev.filter((q) => q.id !== id));
          await handleUploadSelectedFiles(selected, originalPrefix);
        }
      } catch (err) {
        console.warn('Native file picker dialog error during retry, falling back to input:', err);
        if (workspaceGenRef.current !== gen) return;
        pendingRetryDismissIdRef.current = id;
        pendingRetryPrefixRef.current = originalPrefix;
        fileInputRef.current?.click();
      }
    } finally {
      activeUploadCountRef.current = Math.max(0, activeUploadCountRef.current - 1);
      setActiveUploadCount(activeUploadCountRef.current);
      retryingIdsRef.current.delete(id);
    }
  }, [handleUploadSelectedFiles, loadWorkspaceFiles, refetchStats, enqueueToast]);

  const handleClearUploadQueue = () => {
    pendingRetryDismissIdRef.current = null;
    pendingRetryPrefixRef.current = undefined;
    setUploadQueue([]);
  };

  const handleToggleSelectHash = useCallback((hash: string) => {
    setSelectedHashes((prev) => toggleSelectionHash(prev, hash));
  }, []);

  const handleSetSelectedHashes = useCallback((hashes: string[]) => {
    setSelectedHashes(hashes);
  }, []);

  const handleClearSelection = useCallback(() => {
    setSelectedHashes((prev) => (prev.length === 0 ? prev : []));
  }, []);

  const downloadFileInternal = useCallback(async (hash: string, skipRefresh: boolean) => {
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
      enqueueToast(`Saved "${file.name}" to ${savedPath}`, { variant: 'success' });
      if (!skipRefresh) {
        refetchStats();
      }
    } catch (err) {
      console.error('Download error:', err);
      enqueueToast(`Download failed for "${file.name}": ${err}`, { variant: 'error' });
    } finally {
      downloadingHashesRef.current.delete(hash);
      if (!skipRefresh) {
        await loadWorkspaceFiles();
      }
    }
  }, [refetchStats, loadWorkspaceFiles, enqueueToast]);

  const handleDownload = useCallback(async (hash: string) => {
    await downloadFileInternal(hash, false);
  }, [downloadFileInternal]);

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

    const accepted = await confirm({
      title: owned.length > 0 ? 'Confirm Batch Delete' : 'Confirm Batch Delete Vote',
      message: confirmMsg,
      confirmLabel: owned.length > 0 ? 'Delete / Vote' : 'Cast Delete Votes',
      cancelLabel: 'Cancel',
      variant: 'danger',
    });
    if (!accepted) return;

    try {
      const deleted = await invoke<string[]>('batch_delete_files', { hashes });
      enqueueToast(`Processed deletion/votes for ${deleted.length} file(s).`, {
        id: 'batch-delete',
        variant: 'success',
      });
      setSelectedHashes([]);
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      enqueueToast(`Batch delete error: ${err}`, { variant: 'error' });
    }
  }, [nodeId, confirm, loadWorkspaceFiles, refetchStats, enqueueToast]);

  const promptMoveDestination = useCallback(
    async (promptTitle: string, emptyFolderFallback: string): Promise<string | null> => {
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
      const folderHelp =
        folderList.length > 0
          ? `Available folders:\n- (leave empty for Root)\n` +
            folderList.map((f) => `- ${f}`).join('\n')
          : emptyFolderFallback.trim();

      return prompt({
        title: promptTitle,
        message: folderHelp,
        label: 'Destination folder path',
        placeholder: 'Leave empty for Root, or e.g. Lectures/Week1',
        defaultValue: currentPrefix.replace(/\/$/, ''),
        confirmLabel: 'Move',
      });
    },
    [currentPrefix, prompt]
  );

  const handleBatchMove = useCallback(async (hashes: string[]) => {
    if (!hashes || hashes.length === 0) return;
    const destination = await promptMoveDestination(
      `Move ${hashes.length} selected file(s) to folder:`,
      'Enter destination folder name (or leave empty for Root)'
    );

    if (destination === null) return;

    try {
      const moved = await invoke<string[]>('batch_move_files', {
        hashes,
        targetFolder: destination.trim(),
      });
      enqueueToast(`Moved ${moved.length} file(s) to "${destination.trim() || 'Root'}".`, { variant: 'success' });
      setSelectedHashes([]);
      await loadWorkspaceFiles();
      await loadWorkspaceFolders();
    } catch (err) {
      enqueueToast(`Batch move error: ${err}`, { variant: 'error' });
    }
  }, [promptMoveDestination, loadWorkspaceFiles, loadWorkspaceFolders, enqueueToast]);

  const handleBatchDownload = useCallback(async (hashes: string[]) => {
    if (!hashes || hashes.length === 0) return;

    // SECURITY (AUDIT-50): Enforce quarantine skipping and dangerous-extension confirmation
    // on batch downloads just like single-file actions.
    const byHash = filesByHashRef.current;
    const seen = new Set<string>();
    const selectedFiles: FileEntry[] = [];
    for (const h of hashes) {
      if (seen.has(h)) continue;
      seen.add(h);
      const file = byHash.get(h);
      if (file) selectedFiles.push(file);
    }

    const quarantined = selectedFiles.filter((f) => Boolean(f.is_quarantined));
    const safeCandidates = selectedFiles.filter((f) => !f.is_quarantined);
    if (safeCandidates.length === 0) {
      if (quarantined.length > 0) {
        enqueueToast(
          `Skipped ${quarantined.length} quarantined file(s) during batch download for safety.`,
          { variant: 'warning' }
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
      const ok = await confirm({
        title: 'Security Warning: Executable or Macro Files',
        message:
          `Security Warning: ${dangerous.length} selected file(s) have executable, script, or macro-capable extensions (${sample}).\n\n` +
          `Only download files from classmates you trust. Continue downloading all ${safeCandidates.length} file(s)?`,
        confirmLabel: 'Download Anyway',
        cancelLabel: 'Cancel',
        variant: 'warning',
      });
      if (!ok) return;
    }

    const skipSuffix =
      quarantined.length > 0 ? ` (skipped ${quarantined.length} quarantined)` : '';
    enqueueToast(`Starting download of ${safeCandidates.length} file(s)${skipSuffix}...`, {
      id: 'batch-download',
      variant: 'info',
    });

    const BATCH_DOWNLOAD_CONCURRENCY = 3;
    let nextIndex = 0;
    const workerCount = Math.min(BATCH_DOWNLOAD_CONCURRENCY, safeCandidates.length);
    try {
      await Promise.all(
        Array.from({ length: workerCount }, async () => {
          while (nextIndex < safeCandidates.length) {
            const current = safeCandidates[nextIndex++];
            await downloadFileInternal(current.hash, true);
          }
        })
      );
    } finally {
      await loadWorkspaceFiles();
      refetchStats();
    }
  }, [downloadFileInternal, confirm, loadWorkspaceFiles, refetchStats, enqueueToast]);

  const handleDelete = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    const fileName = file?.name || hash.slice(0, 8);
    const accepted = await confirm({
      title: 'Delete File',
      message: `Are you sure you want to delete your file "${fileName}"?\n\nThis will remove it from the workspace.`,
      confirmLabel: 'Delete File',
      cancelLabel: 'Cancel',
      variant: 'danger',
    });
    if (!accepted) {
      return;
    }

    try {
      await invoke('delete_file', { hash });
      setFiles((prev) => prev.filter((f) => f.hash !== hash));
      refetchStats();
    } catch (err) {
      console.error('Delete error:', err);
      enqueueToast(`Delete failed: ${err}`, { variant: 'error' });
    }
  }, [confirm, refetchStats, enqueueToast]);

  const handleVoteDelete = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    const fileName = file?.name || hash.slice(0, 8);
    const accepted = await confirm({
      title: 'Vote to Delete File',
      message: `Vote to mark "${fileName}" for deletion?\n\nThis records your vote. Deletion requires at least 3 delete votes and an 86% community consensus ratio. Once reached, a 24-hour grace period allows peers to defend/keep the file before permanent removal.`,
      confirmLabel: 'Vote to Delete',
      cancelLabel: 'Cancel',
      variant: 'warning',
    });
    if (!accepted) {
      return;
    }

    try {
      await invoke<number>('vote_delete_file', { hash });
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Vote delete error:', err);
      enqueueToast(`Vote failed: ${err}`, { variant: 'error' });
    }
  }, [confirm, loadWorkspaceFiles, refetchStats, enqueueToast]);

  const handleUnvoteDelete = useCallback(async (hash: string) => {
    try {
      await invoke<number>('unvote_delete_file', { hash });
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Unvote error:', err);
      enqueueToast(`Unvote failed: ${err}`, { variant: 'error' });
    }
  }, [loadWorkspaceFiles, refetchStats, enqueueToast]);

  const handleVoteKeep = useCallback(async (hash: string) => {
    try {
      await invoke<number>('vote_keep_file', { hash });
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Vote keep error:', err);
      enqueueToast(`Vote to keep failed: ${err}`, { variant: 'error' });
    }
  }, [loadWorkspaceFiles, refetchStats, enqueueToast]);

  const handleUnvoteKeep = useCallback(async (hash: string) => {
    try {
      await invoke<number>('unvote_keep_file', { hash });
      await loadWorkspaceFiles();
      refetchStats();
    } catch (err) {
      console.error('Unvote keep error:', err);
      enqueueToast(`Unvote keep failed: ${err}`, { variant: 'error' });
    }
  }, [loadWorkspaceFiles, refetchStats, enqueueToast]);

  const handleEvictLocal = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    if (file && (file.seeds_count ?? 1) <= 1) {
      enqueueToast(
        `Cannot remove "${file.name}" from local disk: You are currently the ONLY active seed in the swarm! Wait until another peer caches it, or vote to delete the file.`,
        { variant: 'warning' }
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
      enqueueToast(`Failed to free local space: ${err}`, { variant: 'error' });
    }
  }, [refetchStats, enqueueToast]);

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
      enqueueToast(`Failed to move file: ${err}`, { variant: 'error' });
    }
  }, [loadWorkspaceFiles, enqueueToast]);

  const handlePromptMove = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    if (!file) return;

    const destination = await promptMoveDestination(
      `Move "${file.name}" to folder:`,
      'Enter folder name (or leave empty for Root)'
    );

    if (destination === null) return;
    await handleMoveFile(hash, destination.trim());
  }, [promptMoveDestination, handleMoveFile]);

  const handleMoveToFolder = useCallback(async (sourceHash: string, targetFolderName: string) => {
    const targetPath = currentPrefix ? `${currentPrefix}${targetFolderName}` : targetFolderName;
    await handleMoveFile(sourceHash, targetPath);
  }, [currentPrefix, handleMoveFile]);

  useEffect(() => {
    if (currentView !== 'pdf') {
      pdfLoadRequestIdRef.current += 1;
      setPdfData(null);
      setPdfLoading(false);
      setPdfLoadError(null);
      setPdfFile(null);
    }
    if (currentView !== 'markdown') {
      setMarkdownHash(null);
      setMarkdownName('');
    }
    if (currentView !== 'image' && currentView !== 'code' && currentView !== 'office') {
      setPreviewFile(null);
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

  const handleRetryImageViewer = useCallback(() => {
    LazyImageViewer = lazy(loadImageViewer);
    setViewerRetryKey((prev) => prev + 1);
  }, []);

  const handleRetryCodeViewer = useCallback(() => {
    LazyCodePreviewViewer = lazy(loadCodePreviewViewer);
    setViewerRetryKey((prev) => prev + 1);
  }, []);

  const handleSelectFile = useCallback(
    async (file: FileEntry, options?: { skipSafetyConfirm?: boolean }) => {
      const canonicalFile = filesByHashRef.current.get(file.hash) ?? file;

      if (!canonicalFile.is_dir && !options?.skipSafetyConfirm) {
        if (canonicalFile.is_quarantined) {
          const proceed = await confirm({
            title: 'Quarantined File Security Alert',
            message: `SECURITY ALERT: "${canonicalFile.name}" is currently QUARANTINED by community safety consensus.\n\nAre you sure you want to proceed?`,
            confirmLabel: 'Proceed Anyway',
            cancelLabel: 'Cancel',
            variant: 'danger',
          });
          if (!proceed) return;
        }

        if (isDangerousFile(canonicalFile.name)) {
          const proceed = await confirm({
            title: 'Executable or Script Security Warning',
            message: `SECURITY WARNING: "${canonicalFile.name}" is an executable or script (Preview). Running untrusted software downloaded over P2P may harm your computer.\n\nDo you want to proceed?`,
            confirmLabel: 'Proceed Anyway',
            cancelLabel: 'Cancel',
            variant: 'warning',
          });
          if (!proceed) return;
        }
      }

      setSelectedHash(canonicalFile.hash);
      const lowerName = canonicalFile.name.toLowerCase();
      if (lowerName.endsWith('.pdf')) {
        const requestId = ++pdfLoadRequestIdRef.current;
        setPdfFile(canonicalFile);
        setPdfLoadError(null);
        setCurrentView('pdf');
        setPdfData(null);
        setPdfLoading(true);
        try {
          const bytes = await readFileBytes(canonicalFile.hash);
          if (pdfLoadRequestIdRef.current !== requestId) return;
          if (bytes.length > 0) {
            setPdfData(bytes);
          } else {
            const message = `"${canonicalFile.name}" is empty or could not be read.`;
            setPdfLoadError(message);
            enqueueToast(message, { variant: 'warning' });
          }
        } catch (err) {
          if (pdfLoadRequestIdRef.current !== requestId) return;
          console.error(err);
          const message = `Could not open "${canonicalFile.name}". It may not be cached and no peers are online.`;
          setPdfLoadError(message);
          enqueueToast(message, { variant: 'error' });
        } finally {
          if (pdfLoadRequestIdRef.current === requestId) {
            setPdfLoading(false);
          }
        }
      } else if (lowerName.endsWith('.md') || lowerName.endsWith('.txt')) {
        setMarkdownHash(canonicalFile.hash);
        setMarkdownName(canonicalFile.name);
        setCurrentView('markdown');
      } else if (IMAGE_PREVIEW_EXTENSIONS.some((ext) => lowerName.endsWith(ext))) {
        setPreviewFile(canonicalFile);
        setCurrentView('image');
      } else if (CODE_PREVIEW_EXTENSIONS.some((ext) => lowerName.endsWith(ext))) {
        setPreviewFile(canonicalFile);
        setCurrentView('code');
      } else if (OFFICE_DOCUMENT_EXTENSIONS.some((ext) => lowerName.endsWith(ext))) {
        setPreviewFile(canonicalFile);
        setCurrentView('office');
      } else {
        enqueueToast(`Preview is not available for "${canonicalFile.name}". Use Download to save it.`, { variant: 'info' });
      }
    },
    [confirm, enqueueToast]
  );

  const handleRetryPdfLoad = useCallback(() => {
    if (pdfFile) {
      void handleSelectFile(pdfFile, { skipSafetyConfirm: true });
    }
  }, [pdfFile, handleSelectFile]);

  const handlePreview = useCallback((hash: string) => {
    const f = filesByHashRef.current.get(hash);
    if (f) void handleSelectFile(f, { skipSafetyConfirm: true });
  }, [handleSelectFile]);

  const runPinMutation = useCallback(
    async (
      hash: string,
      options: {
        targetSyncState: 'pinned' | 'cached';
        getSuccessMessage: (fileName: string) => string;
        successVariant: 'success' | 'info';
        errorLogPrefix: string;
        getErrorMessage: (fileName: string) => string;
      }
    ) => {
      const gen = workspaceGenRef.current;
      const seqKey = `pin:${hash}`;
      const seq = (fileMutationSeqRef.current.get(seqKey) ?? 0) + 1;
      fileMutationSeqRef.current.set(seqKey, seq);
      const previousEntry = filesByHashRef.current.get(hash);
      const previousSyncState = previousEntry?.sync_state;
      if (previousEntry) {
        setFiles((prev) => {
          const next = prev.map((f) =>
            f.hash === hash ? { ...f, sync_state: options.targetSyncState } : f
          );
          filesRef.current = next;
          return next;
        });
      }
      const fileName = previousEntry?.name ?? 'file';
      try {
        if (options.targetSyncState === 'pinned') {
          await invoke('pin_file', { hash });
        } else {
          await invoke('unpin_file', { hash });
        }
        if (workspaceGenRef.current !== gen) return;
        refetchStats();
        enqueueToast(options.getSuccessMessage(fileName), {
          id: 'file-pin-status',
          variant: options.successVariant,
        });
      } catch (err) {
        console.error(options.errorLogPrefix, err);
        if (workspaceGenRef.current !== gen) return;
        if (previousSyncState !== undefined && fileMutationSeqRef.current.get(seqKey) === seq) {
          setFiles((prev) => {
            const next = prev.map((f) =>
              f.hash === hash ? { ...f, sync_state: previousSyncState } : f
            );
            filesRef.current = next;
            return next;
          });
        }
        enqueueToast(options.getErrorMessage(fileName), { variant: 'error' });
      }
    },
    [refetchStats, enqueueToast]
  );

  const handlePin = useCallback(
    (hash: string) =>
      runPinMutation(hash, {
        targetSyncState: 'pinned',
        getSuccessMessage: (fileName) => `Pinned "${fileName}" for offline access.`,
        successVariant: 'success',
        errorLogPrefix: 'Failed to pin file:',
        getErrorMessage: (fileName) =>
          `Could not pin "${fileName}" for offline access. Please try again.`,
      }),
    [runPinMutation]
  );

  const handleUnpin = useCallback(
    (hash: string) =>
      runPinMutation(hash, {
        targetSyncState: 'cached',
        getSuccessMessage: (fileName) => `Unpinned "${fileName}" from offline storage.`,
        successVariant: 'info',
        errorLogPrefix: 'Failed to unpin file:',
        getErrorMessage: (fileName) => `Could not unpin "${fileName}". Please try again.`,
      }),
    [runPinMutation]
  );

  const handleSaveAs = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    if (!file) return;
    try {
      const destPath = await invoke<string | null>('pick_file_save_dialog', {
        defaultName: file.name,
      });
      if (!destPath) return;
      await invoke('export_file', { hash, destPath });
      enqueueToast(`Saved a copy to ${destPath}`, { variant: 'success' });
    } catch (err) {
      enqueueToast(`Could not save "${file.name}": ${err}`, { variant: 'error' });
    }
  }, [enqueueToast]);

  const handleOpenExternal = useCallback(async (hash: string) => {
    const file = filesByHashRef.current.get(hash);
    if (!file) return;
    try {
      enqueueToast(`Opening "${file.name}" in your system viewer...`, { variant: 'info' });
      await invoke<string>('open_file_with_default_app', { hash, fileName: file.name });
    } catch (err) {
      enqueueToast(`Could not open "${file.name}": ${err}`, { variant: 'error' });
    }
  }, [enqueueToast]);

  const handleRate = useCallback(async (hash: string, rating: 1 | -1 | 0) => {
    const gen = workspaceGenRef.current;
    const seqKey = `rate:${hash}`;
    const seq = (fileMutationSeqRef.current.get(seqKey) ?? 0) + 1;
    fileMutationSeqRef.current.set(seqKey, seq);
    const previousEntry = filesByHashRef.current.get(hash);
    const prevRatingSnapshot = previousEntry
      ? {
          user_rating: previousEntry.user_rating,
          upvotes: previousEntry.upvotes,
          downvotes: previousEntry.downvotes,
          net_rating: previousEntry.net_rating,
        }
      : null;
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
      if (workspaceGenRef.current !== gen) return;
      await loadWorkspaceFiles();
    } catch (err) {
      console.warn('Failed to rate file:', err);
      if (workspaceGenRef.current !== gen) return;
      if (prevRatingSnapshot && fileMutationSeqRef.current.get(seqKey) === seq) {
        setFiles((prev) => {
          const next = prev.map((f) => (f.hash === hash ? { ...f, ...prevRatingSnapshot } : f));
          filesRef.current = next;
          return next;
        });
      }
      enqueueToast(
        `Could not update rating for "${previousEntry?.name ?? 'file'}". Please try again.`,
        { variant: 'error' }
      );
    }
  }, [loadWorkspaceFiles, enqueueToast]);

  const handleToggleStar = useCallback(async (hash: string) => {
    const gen = workspaceGenRef.current;
    const seqKey = `star:${hash}`;
    const seq = (fileMutationSeqRef.current.get(seqKey) ?? 0) + 1;
    fileMutationSeqRef.current.set(seqKey, seq);
    const previousEntry = filesByHashRef.current.get(hash);
    const previousStarred = previousEntry?.is_starred;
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
      if (workspaceGenRef.current !== gen) return;
      await loadWorkspaceFiles();
    } catch (err) {
      console.warn('Failed to toggle star:', err);
      if (workspaceGenRef.current !== gen) return;
      if (previousStarred !== undefined && fileMutationSeqRef.current.get(seqKey) === seq) {
        setFiles((prev) => {
          const next = prev.map((f) => (f.hash === hash ? { ...f, is_starred: previousStarred } : f));
          filesRef.current = next;
          return next;
        });
      }
      enqueueToast(
        `Could not update favorite status for "${previousEntry?.name ?? 'file'}". Please try again.`,
        { variant: 'error' }
      );
    }
  }, [loadWorkspaceFiles, enqueueToast]);

  const handleReportDangerous = useCallback(async (hash: string, reason: string) => {
    try {
      await invoke('report_dangerous', { hash, reason });
      enqueueToast(`Security report submitted for file. Thank you for protecting the swarm!`, {
        variant: 'success',
      });
      await loadWorkspaceFiles();
    } catch (err) {
      enqueueToast(`Failed to submit report: ${err}`, { variant: 'error' });
    }
  }, [loadWorkspaceFiles, enqueueToast]);

  const handleBlockFile = useCallback(async (hash: string) => {
    try {
      await invoke('block_file', { hash, reason: 'user_blocked' });
      enqueueToast('File has been blocked locally and purged from your computer.', {
        variant: 'success',
      });
      await loadWorkspaceFiles();
      await refetchStats();
    } catch (err) {
      enqueueToast(`Failed to block file: ${err}`, { variant: 'error' });
    }
  }, [loadWorkspaceFiles, refetchStats, enqueueToast]);

  const handleInspectSecurity = useCallback((file: FileEntry) => {
    setSecurityModalTarget(file);
  }, []);

  const handleToggleAllFavorites = useCallback(() => {
    const next = !showAllFavorites;
    setShowAllFavorites(next);
    setSelectedHashes([]);
    if (next) {
      setSearchScope('all');
      setPaths([activeWorkspaceName]);
    } else if (!activeFilterId) {
      setSearchScope('folder');
    }
  }, [showAllFavorites, activeWorkspaceName, activeFilterId]);

  const handleSearchAllFolders = useCallback(() => {
    setSearchScope('all');
  }, []);

  const handleClearSearchAndFilters = useCallback(() => {
    setSearchQuery('');
    setActiveFilterId(null);
    setShowAllFavorites(false);
    setSoleSeedFilterHashes(null);
    setShowPendingDeletionOnly(false);
    setSearchScope('folder');
  }, []);

  // Preserve keyboard access to explorer search via '/' or Ctrl/Cmd+K
  useEffect(() => {
    if (currentView !== 'explorer' || onboardingComplete === false || isNavDrawerOpen) return;
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented || !searchInputRef.current) return;
      if (document.querySelector('dialog[open], [aria-modal="true"]')) return;

      const target = e.target as HTMLElement | null;
      const isEditable =
        target instanceof HTMLInputElement ||
        target instanceof HTMLTextAreaElement ||
        target instanceof HTMLSelectElement ||
        Boolean(target?.isContentEditable);

      if ((e.key === 'k' || e.key === 'K') && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        searchInputRef.current.focus();
        searchInputRef.current.select();
      } else if (e.key === '/' && !e.ctrlKey && !e.metaKey && !e.altKey && !isEditable) {
        e.preventDefault();
        searchInputRef.current.focus();
      }
    };
    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [currentView, onboardingComplete, isNavDrawerOpen]);

  const hasActiveSearchOrFilter = Boolean(searchQuery.trim() || activeFilter);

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

    if (soleSeedFilterHashes && soleSeedFilterHashes.size > 0) {
      let result = files.filter((f) => soleSeedFilterHashes.has(f.hash));
      if (searchQuery.trim()) {
        const q = searchQuery.trim().toLowerCase();
        result = result.filter(
          (f) => f.name.toLowerCase().includes(q) || f.hash.toLowerCase().includes(q)
        );
      }
      return result.sort((a, b) => a.name.localeCompare(b.name));
    }

    if (showPendingDeletionOnly) {
      const nowSecs = Math.floor(Date.now() / 1000);
      let result = files.filter(
        (f) => !f.is_dir && f.deletion_scheduled_at && f.deletion_scheduled_at > nowSecs
      );
      if (searchQuery.trim()) {
        const q = searchQuery.trim().toLowerCase();
        result = result.filter(
          (f) => f.name.toLowerCase().includes(q) || f.hash.toLowerCase().includes(q)
        );
      }
      return result.sort((a, b) => a.name.localeCompare(b.name));
    }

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
      if (searchScope === 'folder' && currentPrefix !== '') {
        return files
          .filter((f) => {
            if (!f.name.startsWith(currentPrefix)) return false;
            const relName = f.name.slice(currentPrefix.length);
            const passFilter = matchesFilter(relName);
            const passSearch =
              !q || relName.toLowerCase().includes(q) || f.hash.toLowerCase().includes(q);
            return passFilter && passSearch;
          })
          .map((f) => ({
            ...f,
            name: f.name.slice(currentPrefix.length),
          }))
          .sort((a, b) => a.name.localeCompare(b.name));
      }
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
  }, [
    files,
    customFolders,
    currentPrefix,
    searchQuery,
    searchScope,
    showAllFavorites,
    soleSeedFilterHashes,
    showPendingDeletionOnly,
    activeFilter,
  ]);

  // Wave 3.12: Inspect pending deletions across ALL workspace files (including subfolders).
  const pendingDeletionFiles = useMemo(() => {
    const nowSecs = Math.floor(Date.now() / 1000);
    return files.filter(
      (f) => !f.is_dir && f.deletion_scheduled_at && f.deletion_scheduled_at > nowSecs
    );
  }, [files]);

  // Wave 3.8: Track visible selected files in Explorer to keep OverlayStack clear of the batch bar.
  const visibleSelectedExplorerCount = useMemo(() => {
    if (currentView !== 'explorer' || selectedHashes.length === 0) return 0;
    const visibleSet = new Set(currentDisplayFiles.filter((f) => !f.is_dir).map((f) => f.hash));
    return selectedHashes.filter((h) => visibleSet.has(h)).length;
  }, [currentView, selectedHashes, currentDisplayFiles]);

  // Wave 3.12: Clear active filters/search and surface all sole-seed files (including subfolder items).
  const handleShowSoleSeeds = useCallback(async () => {
    try {
      const soleSeeds = await invoke<SoleSeedFile[]>('get_sole_seed_files');
      if (soleSeeds && soleSeeds.length > 0) {
        const hashes = soleSeeds.map((s) => s.hash);
        setCurrentView('explorer');
        setPaths([activeWorkspaceName]);
        setSearchQuery('');
        setActiveFilterId(null);
        setShowAllFavorites(false);
        setShowPendingDeletionOnly(false);
        setSearchScope('all');
        setSoleSeedFilterHashes(new Set(hashes));
        setSelectedHashes(hashes);
        enqueueToast(
          `Showing ${soleSeeds.length} rare/sole-seeded file(s) across your workspace.`,
          { variant: 'info' }
        );
      }
    } catch (err) {
      console.warn('Failed to display sole seeds:', err);
    }
  }, [activeWorkspaceName, enqueueToast]);

  // Wave 3.12: Direct shortcut from Pending Community Deletion banner to review/defend files.
  const handleShowPendingDeletions = useCallback(() => {
    setCurrentView('explorer');
    setPaths([activeWorkspaceName]);
    setSearchQuery('');
    setActiveFilterId(null);
    setShowAllFavorites(false);
    setSoleSeedFilterHashes(null);
    setSearchScope('all');
    setShowPendingDeletionOnly(true);
    setSelectedHashes([]);
  }, [activeWorkspaceName]);

  const handleSaveMarkdownNote = useCallback(
    async (newContent: string): Promise<string | void> => {
      const currentHash = markdownHashRef.current;
      if (!currentHash) return;
      const startGen = workspaceGenRef.current;
      const newHash = await invoke<string>('save_note', {
        hash: currentHash,
        name: markdownNameRef.current,
        content: newContent,
      });
      if (workspaceGenRef.current !== startGen) {
        return newHash;
      }
      if (newHash !== currentHash) {
        if (markdownHashRef.current === currentHash) {
          markdownHashRef.current = newHash;
          setMarkdownHash(newHash);
          setSelectedHash(newHash);
        }
        void loadWorkspaceFiles();
        refetchStats();
      }
      return newHash;
    },
    [loadWorkspaceFiles, refetchStats]
  );

  const activeBanners = useMemo<BannerRailItem[]>(() => {
    const items: BannerRailItem[] = [];

    // 1. Offline or Relay Unreachable (highest priority)
    if (!isOnline) {
      const isRelayIssue = disconnectReason === 'relay_unreachable';
      items.push({
        id: 'offline',
        priority: 1,
        label: isRelayIssue ? 'Relay Unreachable' : 'Offline Mode',
        summary: isRelayIssue
          ? 'Cannot reach relay server. Retry connection or check settings.'
          : 'Viewing cached files only until network restores.',
        pillTone: isRelayIssue ? 'rose' : 'amber',
        render: (overflowSwitcher) => (
          <OfflineBanner
            isOnline={isOnline}
            relayConnected={relayConnected}
            disconnectReason={disconnectReason}
            relayUrl={relayUrl}
            onOpenSettings={() => openSettingsSection('network-peers', 'swarm-relay')}
            extraActions={overflowSwitcher}
          />
        ),
      });
    }

    // 2. Pending Community Deletion (lifted from FileTree)
    if (pendingDeletionFiles.length > 0) {
      const count = pendingDeletionFiles.length;
      items.push({
        id: 'pending-deletion',
        priority: 2,
        label: 'Pending Community Deletion',
        summary: `${count} ${count === 1 ? 'file' : 'files'} scheduled for deletion after 24h grace period.`,
        pillTone: 'rose',
        render: (overflowSwitcher) => (
          <StatusBanner
            urgency="assertive"
            className="bg-red-50 border-b border-red-200 px-4 py-2.5 flex flex-wrap items-center justify-between gap-2 text-xs text-red-900 shadow-2xs"
          >
            <div className="flex items-center gap-2 min-w-0">
              <TriangleExclamationPoint className="w-4 h-4 text-red-600 shrink-0" aria-hidden="true" />
              <span>
                <strong>Pending Community Deletion:</strong> {count}{' '}
                {count === 1 ? 'file has' : 'files have'} reached the 86% delete consensus and will be permanently deleted after the 24h grace period. Review and click <strong>Defend</strong> to keep files you need!
              </span>
            </div>
            <div className="flex items-center gap-2 shrink-0">
              <button
                type="button"
                onClick={handleShowPendingDeletions}
                className="px-2.5 py-1 bg-red-100 hover:bg-red-200 text-red-900 border border-red-300 rounded font-semibold text-xs transition cursor-pointer select-none"
              >
                Review Files
              </button>
              <div className="flex items-center gap-1 font-semibold text-red-700 bg-red-100/80 px-2 py-0.5 rounded border border-red-300 shrink-0">
                <Shield className="w-3.5 h-3.5 text-red-600" aria-hidden="true" />
                <span>Grace Period Active</span>
              </div>
              {overflowSwitcher}
            </div>
          </StatusBanner>
        ),
      });
    }

    // 3. Unrecognized Wi-Fi Prompt (R17.4)
    if (networkProfile?.ssid && !networkProfile?.is_known_network && !dismissedNetworkPrompt) {
      const ssid = networkProfile.ssid;
      items.push({
        id: 'unrecognized-network',
        priority: 3,
        label: 'New Wi-Fi Detected',
        summary: `Classify "${ssid}" as Campus Stealth or Trusted.`,
        pillTone: 'dark',
        render: (overflowSwitcher) => (
          <StatusBanner
            urgency="polite"
            className="bg-gradient-to-r from-blue-900 via-indigo-900 to-blue-950 text-white px-4 py-2.5 flex flex-wrap items-center justify-between gap-2 text-xs border-b border-indigo-700/60 shadow-md animate-in fade-in"
          >
            <div className="flex items-center gap-2.5 min-w-0">
              <Wifi className="w-4 h-4 text-cyan-400 shrink-0" aria-hidden="true" />
              <span className="truncate">
                New Wi-Fi detected: <strong className="text-white font-mono">{ssid}</strong>. How should P2PStud classify this network?
              </span>
            </div>
            <div className="flex flex-wrap items-center gap-2 shrink-0">
              <button
                type="button"
                onClick={() => handleClassifyNetwork(ssid, 'campus')}
                className="px-2.5 py-1 bg-amber-500 hover:bg-amber-400 text-slate-950 font-semibold rounded text-xs transition cursor-pointer shadow-2xs"
                title="Limit background sync speeds to 512 KB/s and enable lecture stealth"
              >
                Campus Stealth
              </button>
              <button
                type="button"
                onClick={() => handleClassifyNetwork(ssid, 'trusted')}
                className="px-2.5 py-1 bg-emerald-600 hover:bg-emerald-500 text-white font-semibold rounded text-xs transition cursor-pointer shadow-2xs"
                title="Enable unrestricted high-speed sync for home or lab Wi-Fi"
              >
                Trusted Network
              </button>
              {overflowSwitcher}
              <IconButton
                label="Dismiss prompt for this session"
                title
                onClick={() => setDismissedNetworkPrompt(true)}
                className="text-gray-400 hover:text-white text-xs rounded cursor-pointer"
              >
                ✕
              </IconButton>
            </div>
          </StatusBanner>
        ),
      });
    }

    // 4. Sole-Seed Warning
    if (!isSoleSeedDismissed && soleSeedFiles.length > 0) {
      const count = soleSeedFiles.length;
      items.push({
        id: 'sole-seed',
        priority: 4,
        label: 'Sole-Seed Warning',
        summary: `You are the only online copy of ${count} course ${count === 1 ? 'file' : 'files'}.`,
        pillTone: 'amber',
        render: (overflowSwitcher) => (
          <SoleSeedBanner
            soleSeedFiles={soleSeedFiles}
            onDismiss={dismissSoleSeed}
            onShowSoleSeeds={handleShowSoleSeeds}
            extraActions={overflowSwitcher}
          />
        ),
      });
    }

    // 5. ZIP Import Progress
    if (importProgress) {
      const tone =
        importProgress.status === 'completed'
          ? 'emerald'
          : importProgress.status === 'error'
          ? 'rose'
          : 'indigo';
      items.push({
        id: 'importing',
        priority: 5,
        label:
          importProgress.status === 'completed'
            ? 'ZIP Import Complete'
            : importProgress.status === 'error'
            ? 'ZIP Import Failed'
            : 'ZIP Import Progress',
        summary: importProgress.archive_name,
        pillTone: tone,
        render: (overflowSwitcher) => (
          <ImportingBanner
            progress={importProgress}
            onDismiss={() => setImportProgress(null)}
            extraActions={overflowSwitcher}
          />
        ),
      });
    }

    return items;
  }, [
    isOnline,
    relayConnected,
    disconnectReason,
    relayUrl,
    openSettingsSection,
    pendingDeletionFiles,
    networkProfile,
    dismissedNetworkPrompt,
    isSoleSeedDismissed,
    soleSeedFiles,
    dismissSoleSeed,
    handleShowSoleSeeds,
    handleShowPendingDeletions,
    handleClassifyNetwork,
    importProgress,
  ]);

  // If first launch and onboarding is not complete, show full wizard
  if (onboardingComplete === false) {
    return <OnboardingWizard onComplete={() => setOnboardingComplete(true)} />;
  }

  const sidebarNavContent = (
    <>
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
                            e.stopPropagation();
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
                            <LoaderCircle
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
                        setSoleSeedFilterHashes(null);
                        setShowPendingDeletionOnly(false);
                        const nextFilterId = activeFilterId === filter.id ? null : filter.id;
                        setActiveFilterId(nextFilterId);
                        if (nextFilterId !== null) {
                          setSearchScope('all');
                        } else if (!showAllFavorites) {
                          setSearchScope('folder');
                        }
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
                      <Funnel className={`w-3.5 h-3.5 shrink-0 ${isActive ? 'text-blue-600' : 'text-fg-icon'}`} />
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
                        <Trash className="w-3 h-3" />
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
    </>
  );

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
                  enqueueToast(`Copied Node ID to clipboard: ${nodeId.slice(0, 16)}...`, { variant: 'success' });
                }
              }}
              className="text-[10px] font-mono text-fg-muted hover:text-blue-600 truncate max-w-[160px] sm:max-w-[200px] text-left cursor-pointer transition-colors block"
              title={nodeId ? `Click to copy full Node ID: ${nodeId}` : 'Connecting to Iroh Swarm...'}
            >
              {nodeId ? `Node: ${nodeId.slice(0, 16)}...` : 'Connecting to Iroh Swarm...'}
            </button>
          </div>
        </div>

        {/* Global Utility Action Icons */}
        <div className="flex flex-wrap items-center gap-1.5 sm:gap-2">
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
              await loadWorkspaces(true);
              await loadWorkspaceFiles();
              await refetchStats();
              await refreshNetworkProfile(true);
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

      {/* Main Body */}
      <div className="flex-1 flex flex-col md:flex-row md:overflow-hidden relative">
        {/* Left Sidebar (Desktop) & Radix Modal Navigation Drawer (Mobile) — Wave 3.2 */}
        {isNavDrawerOpen ? (
          <Dialog.Root
            open={isNavDrawerOpen}
            onOpenChange={(open) => {
              if (!open) closeNavDrawer(true);
            }}
            modal
          >
            <Dialog.Portal>
              <Dialog.Overlay className="md:hidden fixed inset-0 bg-black/40 z-[45]" />
              <Dialog.Content
                id="workspace-navigation-drawer"
                ref={navDrawerRef as React.RefObject<HTMLDivElement>}
                aria-modal="true"
                aria-label="Workspace navigation"
                aria-describedby={undefined}
                onOpenAutoFocus={(event) => {
                  event.preventDefault();
                  navCloseButtonRef.current?.focus();
                }}
                onCloseAutoFocus={(event) => {
                  if (navToggleRef.current?.isConnected) {
                    event.preventDefault();
                    navToggleRef.current.focus();
                  }
                }}
                onEscapeKeyDown={(event) => {
                  event.stopPropagation();
                  if (renamingWorkspaceDb !== null) {
                    event.preventDefault();
                    handleCancelRenameWorkspace();
                  }
                }}
                onKeyDown={(event) => {
                  if (event.key !== 'Tab') {
                    event.stopPropagation();
                  }
                }}
                className="fixed inset-y-0 left-0 z-50 flex w-64 max-w-[85vw] shadow-xl bg-gray-50 border-r border-gray-200 flex-col justify-between py-4 shrink-0 overflow-y-auto"
              >
                <Dialog.Title className="sr-only" aria-hidden="true">
                  Workspace Navigation
                </Dialog.Title>
                {sidebarNavContent}
              </Dialog.Content>
            </Dialog.Portal>
          </Dialog.Root>
        ) : (
          <aside
            id="workspace-navigation-drawer"
            ref={navDrawerRef}
            className="hidden md:static md:z-auto md:flex md:w-60 md:max-w-none md:shadow-none bg-gray-50 border-r border-gray-200 flex-col justify-between py-4 shrink-0 overflow-y-auto"
          >
            {sidebarNavContent}
          </aside>
        )}

        {/* Center / Content Area */}
        <main
          id="main-content"
          tabIndex={-1}
          className="flex-1 flex flex-col bg-white min-w-0 md:overflow-hidden"
        >
          {/* Prioritized Single-Slot System Banner Rail */}
          <BannerRail banners={activeBanners} />

          {currentView === 'explorer' && (
            <>
              <Breadcrumbs
                paths={breadcrumbPaths}
                onNavigate={handleNavigateBreadcrumbs}
                workspaceMode={isPrivateWorkspace ? 'private' : 'public'}
                isGlobalSearchScope={
                  (searchScope === 'all' && hasActiveSearchOrFilter) || showAllFavorites
                }
              />
              <ExplorerCommandToolbar
                searchQuery={searchQuery}
                onSearchQueryChange={setSearchQuery}
                searchScope={searchScope}
                onSearchScopeChange={(nextScope) => {
                  setSearchScope(nextScope);
                  if (nextScope === 'folder' && showAllFavorites) {
                    setShowAllFavorites(false);
                  }
                }}
                searchInputRef={searchInputRef}
                importingZip={importingZip}
                onCreateFolder={handleCreateFolder}
                onTriggerZipImport={handleTriggerZipImport}
                onTriggerUpload={handleTriggerUpload}
              />
              {catalogError && (
                <StatusBanner
                  urgency="assertive"
                  className="bg-rose-50 border-b border-rose-200 text-rose-950 px-4 py-2.5 flex flex-wrap items-center justify-between gap-2 text-xs"
                >
                  <div className="flex items-center gap-2 font-medium min-w-0">
                    <TriangleExclamationPoint className="w-4 h-4 text-rose-600 shrink-0" aria-hidden="true" />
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
              {soleSeedFilterHashes && soleSeedFilterHashes.size > 0 && (
                <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2 bg-amber-50/90 border-b border-amber-200 text-xs">
                  <div className="flex flex-wrap items-center gap-2 min-w-0">
                    <span className="text-amber-900 font-semibold">
                      Showing Sole-Seed Files across all folders
                    </span>
                    <span className="text-amber-700 text-[11px]">· {currentDisplayFiles.length} file(s)</span>
                  </div>
                  <button
                    type="button"
                    onClick={() => {
                      setSoleSeedFilterHashes(null);
                      setSearchScope('folder');
                    }}
                    className="text-xs text-amber-800 hover:text-amber-950 font-semibold cursor-pointer hover:underline"
                  >
                    ✕ Show All Files
                  </button>
                </div>
              )}
              {showPendingDeletionOnly && (
                <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2 bg-red-50/90 border-b border-red-200 text-xs">
                  <div className="flex flex-wrap items-center gap-2 min-w-0">
                    <Shield className="w-3.5 h-3.5 text-red-600 shrink-0" aria-hidden="true" />
                    <span className="text-red-900 font-semibold">
                      Reviewing Pending Community Deletion Files
                    </span>
                    <span className="text-red-700 text-[11px]">· {currentDisplayFiles.length} file(s)</span>
                  </div>
                  <button
                    type="button"
                    onClick={() => {
                      setShowPendingDeletionOnly(false);
                      setSearchScope('folder');
                    }}
                    className="text-xs text-red-800 hover:text-red-950 font-semibold cursor-pointer hover:underline"
                  >
                    ✕ Show All Files
                  </button>
                </div>
              )}
              {activeFilter && (
                <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2 bg-blue-50/80 border-b border-blue-200/80 text-xs">
                  <div className="flex flex-wrap items-center gap-2 min-w-0">
                    <Funnel className="w-3.5 h-3.5 text-blue-600 shrink-0" />
                    <span className="text-gray-700">
                      Active filter: <strong className="text-blue-900">{activeFilter.name}</strong> ({activeFilter.extensions.join(', ')})
                    </span>
                    <span className="text-gray-500 text-[11px]">· {currentDisplayFiles.length} file(s) matched</span>
                  </div>
                  <button
                    onClick={() => {
                      setActiveFilterId(null);
                      if (!showAllFavorites) {
                        setSearchScope('folder');
                      }
                    }}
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
                isLoading={isLoadingFiles}
                hasLoadError={Boolean(catalogError)}
                searchQuery={searchQuery}
                searchScope={searchScope}
                activeFilterName={activeFilter?.name ?? null}
                onSearchAllFolders={handleSearchAllFolders}
                onClearSearchAndFilters={handleClearSearchAndFilters}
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
                onDeleteCurrentFolder={handleDeleteCurrentFolder}
                onUploadFiles={handleExplorerHtmlDrop}
                isNativeDragging={isNativeDragging}
                onExportFolderZip={handleExportFolderZip}
                onExportCurrentFolderZip={handleExportCurrentFolderZip}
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
                showPendingDeletionBanner={false}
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
                  fileName={pdfFile?.name}
                  isLoading={pdfLoading}
                  loadError={pdfLoadError}
                  shortcutsDisabled={
                    isNavDrawerOpen ||
                    showQuitModal ||
                    showAddFilterModal ||
                    showOnboardingModal ||
                    showZipModal ||
                    Boolean(securityModalTarget)
                  }
                  onRetry={pdfFile ? handleRetryPdfLoad : undefined}
                  onDownload={pdfFile ? () => void handleSaveAs(pdfFile.hash) : undefined}
                  onOpenExternal={pdfFile ? () => void handleOpenExternal(pdfFile.hash) : undefined}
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
                  onSave={handleSaveMarkdownNote}
                  onClose={() => setCurrentView('explorer')}
                />
              </Suspense>
            </ViewerErrorBoundary>
          )}

          {currentView === 'image' && previewFile && (
            <ViewerErrorBoundary
              viewerName="Image viewer"
              resetKey={`image-${previewFile.hash}-${viewerRetryKey}`}
              onRetry={handleRetryImageViewer}
              onClose={() => setCurrentView('explorer')}
            >
              <Suspense fallback={<ViewerLoadingFallback label="Loading image viewer..." />}>
                <LazyImageViewer
                  hash={previewFile.hash}
                  fileName={previewFile.name}
                  onDownload={() => void handleSaveAs(previewFile.hash)}
                  onOpenExternal={() => void handleOpenExternal(previewFile.hash)}
                  onClose={() => setCurrentView('explorer')}
                />
              </Suspense>
            </ViewerErrorBoundary>
          )}

          {currentView === 'code' && previewFile && (
            <ViewerErrorBoundary
              viewerName="Code preview viewer"
              resetKey={`code-${previewFile.hash}-${viewerRetryKey}`}
              onRetry={handleRetryCodeViewer}
              onClose={() => setCurrentView('explorer')}
            >
              <Suspense fallback={<ViewerLoadingFallback label="Loading code preview..." />}>
                <LazyCodePreviewViewer
                  hash={previewFile.hash}
                  fileName={previewFile.name}
                  onDownload={() => void handleSaveAs(previewFile.hash)}
                  onClose={() => setCurrentView('explorer')}
                />
              </Suspense>
            </ViewerErrorBoundary>
          )}

          {currentView === 'office' && previewFile && (
            <OfficeDocumentPreview
              file={previewFile}
              onOpenExternal={() => void handleOpenExternal(previewFile.hash)}
              onSaveAs={() => void handleSaveAs(previewFile.hash)}
              onClose={() => setCurrentView('explorer')}
            />
          )}

          {currentView === 'settings' && (
            <SettingsWorkbench
              stats={stats}
              onStatsUpdated={refetchStats}
              onBackToFiles={() => setCurrentView('explorer')}
              onRerunOnboarding={() => setShowOnboardingModal(true)}
              targetSection={settingsSection}
              targetCardId={settingsCardId}
              targetSectionNonce={settingsSectionNonce}
              hasActiveTransfer={hasActiveTransfer}
            />
          )}
        </main>

        {/* Shared Bottom-Right Overlay Stack (Update Card, Upload Queue; toasts rendered by Sonner) */}
        <OverlayStack
          visibleToasts={[]}
          queuedToastCount={0}
          onDismissToast={() => {}}
          onPauseToast={() => {}}
          onResumeToast={() => {}}
          availableUpdate={availableUpdate}
          downloadProgress={downloadProgress}
          isUpdatingNow={isUpdatingNow}
          onUpdateAndRestartNow={handleUpdateAndRestartNow}
          onApplyUpdateOnRestart={handleApplyUpdateOnRestart}
          onDismissUpdateToast={handleDismissUpdateToast}
          uploadQueue={uploadQueue}
          onDismissUpload={handleDismissUpload}
          onRetryUpload={handleRetryUpload}
          onClearUploadQueue={handleClearUploadQueue}
          bottomOffsetForBatchBar={visibleSelectedExplorerCount > 0}
        />
      </div>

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
              <TriangleExclamationPoint className="w-5 h-5" aria-hidden="true" />
            </div>
            <div>
              <h3 id="quit-modal-title" className="text-sm font-bold text-gray-900">
                {isUpdatePending
                  ? 'Update Ready to Install'
                  : soleSeedsOnQuit.length > 0
                  ? 'Sole Seed Shutdown Warning'
                  : 'Exit P2P Workspace'}
              </h3>
              <div id="quit-modal-description" className="text-xs text-gray-600 mt-1 leading-relaxed space-y-2">
                <p>
                  {isUpdatePending
                    ? 'A downloaded update is ready to install. Do you want to apply it now and restart, or close without installing?'
                    : soleSeedsOnQuit.length > 0
                    ? `Warning: You are currently the ONLY active online seed for ${soleSeedsOnQuit.length} course file(s). If you close the app now, these files will be unavailable to your peers until you return.`
                    : 'Are you sure you want to exit P2PStud? Background seeding will stop.'}
                </p>
                {isUpdatePending && soleSeedsOnQuit.length > 0 && (
                  <p className="p-2.5 rounded-lg bg-amber-50 border border-amber-200 text-amber-900 font-medium">
                    Warning: You are currently the ONLY active online seed for {soleSeedsOnQuit.length} course file(s). Restarting or closing now will make these files unavailable to your peers until you return.
                  </p>
                )}
              </div>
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
              <Funnel className="w-4 h-4 text-blue-600" aria-hidden="true" />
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
          hasActiveTransfer={hasActiveTransfer}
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
