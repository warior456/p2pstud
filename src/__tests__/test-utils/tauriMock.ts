import { act } from '@testing-library/react';
import { vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type {
  AppSettings,
  ConnectionStatus,
  NetworkProfileInfo,
  PeerInfo,
  SoleSeedFile,
  StorageStats,
  UpdateInfo,
} from '../../types';

export interface MockBlobRecord {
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
  user_rating?: -1 | 0 | 1;
  is_starred?: boolean;
}

export type InvokeHandler = (
  args?: any,
  options?: { headers?: HeadersInit }
) => unknown | Promise<unknown>;

export interface TauriMockOptions {
  files?: MockBlobRecord[];
  folders?: string[];
  settings?: Record<string, string | null>;
  soleSeeds?: SoleSeedFile[];
  storageStats?: StorageStats;
  connectionStatus?: ConnectionStatus;
  networkProfile?: NetworkProfileInfo;
  nodeId?: string;
  peers?: PeerInfo[];
  appSettings?: AppSettings;
  updateInfo?: UpdateInfo;
  handlers?: Record<string, InvokeHandler>;
}

const DEFAULT_STORAGE_STATS: StorageStats = {
  used_bytes: 1_073_741_824,
  quota_bytes: 5_368_709_120,
  pinned_bytes: 268_435_456,
  peer_count: 3,
  full_mirror: false,
  upload_bytes_per_sec: 0,
  download_bytes_per_sec: 0,
  is_online: true,
  relay_connected: true,
  db_bytes: 1_048_576,
  wal_bytes: 65_536,
};

const DEFAULT_CONNECTION_STATUS: ConnectionStatus = {
  is_online: true,
  peer_count: 3,
  relay_connected: true,
  relay_url: 'https://relay.example.com',
};

const DEFAULT_NETWORK_PROFILE: NetworkProfileInfo = {
  profile: 'trusted',
  ssid: 'CampusLab',
  lecture_throttle_active: false,
  override_active: null,
  background_cap_bps: 0,
  is_known_network: true,
};

const DEFAULT_APP_SETTINGS: AppSettings = {
  relay_url: 'https://relay.example.com',
  cache_limit_bytes: 5_368_709_120,
  full_mirror: false,
  node_id: '0'.repeat(64),
  network_secret: 'campus-demo-secret',
  onboarding_complete: 'true',
  bandwidth_cap: 'unlimited',
  battery_mode: 'eco',
  warn_metered: true,
  auto_host_public_files: false,
};

const DEFAULT_UPDATE_INFO: UpdateInfo = {
  current_version: '0.1.64',
  version: '0.1.64',
  notes: '',
  download_size_bytes: 0,
  is_pending: false,
  update_available: false,
};

/**
 * Configures mocked `@tauri-apps/api/core` (`invoke`) and `@tauri-apps/api/event` (`listen`)
 * for mounting `App.tsx` cleanly in jsdom without unhandled IPC rejections.
 *
 * Call `vi.mock('@tauri-apps/api/core', ...)` and `vi.mock('@tauri-apps/api/event', ...)`
 * at the top of the test file before calling `setupTauriMock(...)`.
 */
export function setupTauriMock(options: TauriMockOptions = {}) {
  const settingsMap: Record<string, string | null> = {
    onboarding_complete: 'true',
    update_pending: 'false',
    auto_host_public_files: 'false',
    ...(options.settings ?? {}),
  };

  const listeners = new Map<string, Set<(event: { event: string; payload: unknown }) => void>>();

  vi.mocked(listen).mockImplementation(async (eventName, callback) => {
    const key = String(eventName);
    let set = listeners.get(key);
    if (!set) {
      set = new Set();
      listeners.set(key, set);
    }
    const wrapped = callback as (event: { event: string; payload: unknown }) => void;
    set.add(wrapped);
    return () => {
      set?.delete(wrapped);
    };
  });

  vi.mocked(invoke).mockImplementation(async (cmd, rawArgs, invokeOptions) => {
    const command = String(cmd);
    const isBinaryBody =
      ArrayBuffer.isView(rawArgs) ||
      Object.prototype.toString.call(rawArgs) === '[object ArrayBuffer]';
    const args = isBinaryBody ? rawArgs : ((rawArgs ?? {}) as Record<string, unknown>);

    if (options.handlers && command in options.handlers) {
      return await options.handlers[command](args, invokeOptions);
    }

    const objArgs = (isBinaryBody ? {} : args) as Record<string, unknown>;
    switch (command) {
      case 'get_setting': {
        const key = String(objArgs.key ?? '');
        return key in settingsMap ? settingsMap[key] : null;
      }
      case 'list_files':
        return options.files ?? [];
      case 'list_folders':
        return options.folders ?? [];
      case 'get_storage_stats':
        return options.storageStats ?? DEFAULT_STORAGE_STATS;
      case 'get_node_id':
        return options.nodeId ?? 'a'.repeat(64);
      case 'list_peers':
        return options.peers ?? [];
      case 'get_connection_status':
        return options.connectionStatus ?? DEFAULT_CONNECTION_STATUS;
      case 'get_network_profile':
        return options.networkProfile ?? DEFAULT_NETWORK_PROFILE;
      case 'get_sole_seed_files':
        return options.soleSeeds ?? [];
      case 'check_app_update':
        return options.updateInfo ?? DEFAULT_UPDATE_INFO;
      case 'is_autostart_enabled':
        return false;
      case 'get_cache_directory':
        return '/tmp/p2pstud-cache';
      case 'list_blocked_files_detailed':
        return [];
      case 'get_app_settings':
        return options.appSettings ?? DEFAULT_APP_SETTINGS;
      case 'list_ssid_rules':
        return [];
      case 'list_network_databases':
        return [];
      case 'get_node_ticket':
        return 'node-ticket-mock';
      case 'get_node_addr':
        return '127.0.0.1:4000';
      case 'get_rendezvous_topic':
        return 'campus-topic-mock';
      case 'get_swarm_version_info':
        return {
          current_version: '0.1.64',
          swarm_median_version: '0.1.64',
          peer_versions: [],
        };
      default:
        return undefined;
    }
  });

  async function emitEvent(eventName: string, payload: unknown = null) {
    const callbacks = Array.from(listeners.get(eventName) ?? []);
    await act(async () => {
      for (const cb of callbacks) {
        await cb({ event: eventName, payload });
      }
    });
  }

  return {
    invokeMock: vi.mocked(invoke),
    listenMock: vi.mocked(listen),
    emitEvent,
    listeners,
  };
}
