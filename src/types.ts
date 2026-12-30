export interface FileEntry {
  name: string;
  hash: string;
  size_bytes: number;
  is_dir: boolean;
  sync_state: 'cloud_only' | 'cached' | 'pinned' | 'downloading';
  download_progress?: number; // 0-100 when downloading
  owner_node_id?: string;
  last_accessed_at?: number;
  delete_votes?: string[]; // Node IDs who voted to mark this file for deletion
  keep_votes?: string[]; // Node IDs who voted to KEEP/DEFEND this file against deletion
  deletion_scheduled_at?: number; // Unix timestamp when file will be permanently deleted (grace period)
  seeds_count?: number; // Active peer seeds hosting this file
  item_count?: number; // For virtual folders: number of nested items
  is_quarantined?: boolean;
  quarantine_expires_at?: number | null;
  quarantine_report_count?: number;
  upvotes?: number;
  downvotes?: number;
  net_rating?: number;
  user_rating?: -1 | 0 | 1;
  is_starred?: boolean;
}

export type UploadStage = 'preparing' | 'uploading' | 'completed' | 'error';

export function isActiveUploadStage(status: UploadStage): boolean {
  return status === 'preparing' || status === 'uploading';
}

export interface UploadItem {
  id: string;
  name: string;
  size_bytes: number;
  status: UploadStage;
  error?: string;
  /** Database filename of the workspace active when this upload was initiated. */
  workspaceDbFile?: string;
  /** Original virtual folder prefix (e.g. "Lectures/") preserved across retries. */
  targetFolderPrefix?: string;
  /** Retained in-memory File for direct retry via upload_file_bytes. */
  retryFile?: File;
  /** Retained raw bytes for direct retry via upload_file_bytes (e.g. single-file ZIP upload). */
  retryBytes?: Uint8Array;
}

export interface StorageStats {
  used_bytes: number;
  quota_bytes: number;
  pinned_bytes: number;
  peer_count: number;
  full_mirror: boolean;
  upload_bytes_per_sec: number;
  download_bytes_per_sec: number;
  current_version?: string;
  swarm_median_version?: string;
  is_online?: boolean;
  relay_connected?: boolean;
  db_bytes?: number;
  wal_bytes?: number;
}

export interface ConnectionStatus {
  is_online: boolean;
  peer_count: number;
  relay_connected: boolean;
  relay_url?: string | null;
}

export interface NetworkDatabaseInfo {
  network_secret: string;
  display_name: string;
  custom_name?: string | null;
  db_file: string;
  file_count: number;
  seedable_file_count: number;
  is_active: boolean;
  sync_enabled?: boolean;
}

/**
 * Defense-in-depth workspace label helper (AUDIT-57):
 * - Always returns `'Default Network (Open Swarm)'` for the public open swarm (`!ws.network_secret`).
 * - Masks `display_name` to `'Private Workspace'` whenever a private workspace's `display_name`
 *   is empty or equals its plaintext `network_secret`.
 */
export function getSafeWorkspaceLabel(
  ws: Pick<NetworkDatabaseInfo, 'network_secret' | 'display_name'> | null | undefined
): string {
  if (!ws || !ws.network_secret) {
    return 'Default Network (Open Swarm)';
  }
  const trimmedName = (ws.display_name || '').trim();
  const trimmedSecret = ws.network_secret.trim();
  if (!trimmedName || trimmedName === trimmedSecret) {
    return 'Private Workspace';
  }
  return trimmedName;
}

export interface TransferSummary {
  transferred_count: number;
  skipped_cloud_only_count: number;
  total_bytes_transferred: number;
}

export interface PeerInfo {
  node_id: string;
  relay_url?: string;
  latency_ms?: number;
}

export interface AppSettings {
  relay_url: string;
  cache_limit_bytes: number;
  full_mirror: boolean;
  node_id?: string;
  network_secret: string;
  onboarding_complete?: string;
  bandwidth_cap?: string;
  battery_mode?: BatteryMode;
  warn_metered?: boolean;
  auto_host_public_files?: boolean;
}

export type BatteryMode = 'pause' | 'eco' | 'normal';

export interface NetworkProfileInfo {
  profile: 'campus' | 'trusted' | 'unknown';
  ssid: string | null;
  lecture_throttle_active: boolean;
  override_active: string | null;
  background_cap_bps: number;
  is_known_network?: boolean;
}

export interface SsidRule {
  ssid: string;
  profile: 'campus' | 'trusted';
  added_at: number;
}

export interface QuarantineStatus {
  is_quarantined: boolean;
  report_count: number;
}

export interface QuarantineInfo {
  is_quarantined: boolean;
  report_count: number;
  reasons: string[];
}

export interface BlockedFileRecord {
  hash: string;
  blocked_at: number;
  reason: string | null;
}

export interface SoleSeedFile {
  hash: string;
  name: string | null;
  size_bytes: number;
}

export interface ExportPreflightInfo {
  locally_available: number;
  needs_download: number;
  total_size_bytes: number;
}

export interface BackupArchiveInfo {
  has_database: boolean;
  has_encrypted_identity: boolean;
  has_legacy_identity: boolean;
}

export interface UpdateInfo {
  current_version: string;
  version: string;
  notes: string;
  download_size_bytes: number;
  is_pending: boolean;
  update_available: boolean;
  has_staged_installer?: boolean;
}

export interface UpdateDownloadProgress {
  downloaded_bytes: number;
  total_bytes: number;
  percentage: number;
}

export interface DoctorTestResult {
  test: string;
  ok: boolean;
  detail: string;
}

export interface DoctorReport {
  results: DoctorTestResult[];
  advice: string[];
}

export interface ZipImportSummary {
  files_imported: number;
  total_bytes: number;
  errors: string[];
}

export interface SelectedFileInfo {
  path: string;
  name: string;
  size_bytes: number;
}

export interface NativeFileDropPayload {
  files: SelectedFileInfo[];
  rejected: string[];
}

export interface ImportProgress {
  import_id?: string;
  archive_name: string;
  current_entry: number;
  total_entries: number;
  bytes_processed: number;
  total_bytes: number;
  current_file: string;
  bytes_per_sec: number;
  status: 'importing' | 'completed' | 'error';
  error?: string | null;
}
