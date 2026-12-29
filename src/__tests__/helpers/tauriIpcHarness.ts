import type { Mock } from 'vitest';
import type {
  AppSettings,
  BackupArchiveInfo,
  BatteryMode,
  DoctorReport,
  NetworkDatabaseInfo,
  NetworkProfileInfo,
  PeerInfo,
  SsidRule,
  TransferSummary,
  UpdateInfo,
} from '../../types';

export interface TauriEvent<T = unknown> {
  event: string;
  id: number;
  payload: T;
}

export type TauriEventCallback<T = unknown> = (event: TauriEvent<T>) => void;

export type TauriCommandHandler = (
  args: Record<string, unknown>,
  state: TauriIpcState
) => unknown | Promise<unknown>;

export interface TauriCallRecord {
  command: string;
  args: Record<string, unknown>;
}

export interface TauriIpcState {
  settings: AppSettings;
  databases: NetworkDatabaseInfo[];
  ssidRules: SsidRule[];
  networkProfile: NetworkProfileInfo;
  peers: PeerInfo[];
  nodeId: string;
  nodeTicket: string;
  nodeAddr: string;
  rendezvousTopic: string;
  updateInfo: UpdateInfo;
  swarmMedianVersion: string | null;
  saveDialogQueue: Array<string | null>;
  defaultSavePath: string | null;
  restoreDialogQueue: Array<string | null>;
  defaultRestorePath: string | null;
  approvedSavePath: string | null;
  approvedRestorePath: string | null;
  backupArchiveInfoByPath: Record<string, BackupArchiveInfo>;
  doctorReport: DoctorReport;
}

export interface TauriIpcHarnessOptions {
  settings?: Partial<AppSettings>;
  databases?: NetworkDatabaseInfo[];
  ssidRules?: SsidRule[];
  networkProfile?: Partial<NetworkProfileInfo>;
  peers?: PeerInfo[];
  nodeId?: string;
  nodeTicket?: string;
  nodeAddr?: string;
  rendezvousTopic?: string;
  updateInfo?: Partial<UpdateInfo>;
  swarmMedianVersion?: string | null;
  saveDialogQueue?: Array<string | null>;
  defaultSavePath?: string | null;
  restoreDialogQueue?: Array<string | null>;
  defaultRestorePath?: string | null;
  backupArchiveInfoByPath?: Record<string, BackupArchiveInfo>;
  doctorReport?: DoctorReport;
}

export interface TauriIpcHarness {
  state: TauriIpcState;
  callLog: TauriCallRecord[];
  invoke: <T = unknown>(command: string, args?: Record<string, unknown>) => Promise<T>;
  listen: <T = unknown>(
    event: string,
    handler: TauriEventCallback<T>
  ) => Promise<() => void>;
  emit: <T = unknown>(event: string, payload: T) => void;
  listenerCount: (event?: string) => number;
  setCommandHandler: (command: string, handler: TauriCommandHandler) => void;
  clearCommandHandler: (command: string) => void;
  failNext: (command: string, error: string | Error) => void;
  getCalls: (command?: string) => TauriCallRecord[];
  bind: (invokeMock: Mock, listenMock?: Mock) => void;
}

function makeDisplayName(secret: string): string {
  return secret ? `Private Workspace (${secret.slice(0, 6)}...)` : 'Default Open Network';
}

function makeDbFile(secret: string): string {
  return secret ? `p2pstud_${secret.replace(/[^a-zA-Z0-9_-]/g, '_').slice(0, 12)}.db` : 'p2pstud.db';
}

function clone<T>(value: T): T {
  return structuredClone(value);
}

export function createTauriIpcHarness(options: TauriIpcHarnessOptions = {}): TauriIpcHarness {
  const initialSettings: AppSettings = {
    relay_url: 'https://euc1-1.relay.n0.iroh.link/',
    cache_limit_bytes: 5 * 1024 * 1024 * 1024,
    full_mirror: false,
    network_secret: '',
    onboarding_complete: 'true',
    bandwidth_cap: '512kb',
    battery_mode: 'pause',
    warn_metered: true,
    auto_host_public_files: false,
    ...options.settings,
  };

  const initialDatabases: NetworkDatabaseInfo[] = options.databases
    ? clone(options.databases)
    : [
        {
          network_secret: '',
          display_name: 'Default Open Network',
          db_file: 'p2pstud.db',
          file_count: 5,
          seedable_file_count: 3,
          is_active: initialSettings.network_secret === '',
          sync_enabled: initialSettings.network_secret === '',
        },
      ];

  const state: TauriIpcState = {
    settings: initialSettings,
    databases: initialDatabases,
    ssidRules: options.ssidRules ? clone(options.ssidRules) : [
      { ssid: 'eduroam', profile: 'campus', added_at: 1700000000 },
    ],
    networkProfile: {
      profile: 'campus',
      ssid: 'eduroam',
      lecture_throttle_active: false,
      override_active: null,
      background_cap_bps: 512 * 1024,
      is_known_network: true,
      ...options.networkProfile,
    },
    peers: options.peers ? clone(options.peers) : [],
    nodeId: options.nodeId ?? 'node-id-0123456789abcdef0123456789abcdef',
    nodeTicket: options.nodeTicket ?? 'node-ticket-test-1234',
    nodeAddr: options.nodeAddr ?? '127.0.0.1:11204',
    rendezvousTopic: options.rendezvousTopic ?? 'p2pstud-open-swarm',
    updateInfo: {
      current_version: '0.1.64',
      version: '0.1.64',
      notes: 'All systems nominal.',
      download_size_bytes: 24 * 1024 * 1024,
      is_pending: false,
      update_available: false,
      ...options.updateInfo,
    },
    swarmMedianVersion:
      options.swarmMedianVersion !== undefined ? options.swarmMedianVersion : '0.1.64',
    saveDialogQueue: options.saveDialogQueue ? [...options.saveDialogQueue] : [],
    defaultSavePath:
      options.defaultSavePath !== undefined ? options.defaultSavePath : '/backups/p2pstud-backup.zip',
    restoreDialogQueue: options.restoreDialogQueue ? [...options.restoreDialogQueue] : [],
    defaultRestorePath:
      options.defaultRestorePath !== undefined
        ? options.defaultRestorePath
        : '/backups/p2pstud-restore.zip',
    approvedSavePath: null,
    approvedRestorePath: null,
    backupArchiveInfoByPath: options.backupArchiveInfoByPath
      ? clone(options.backupArchiveInfoByPath)
      : {},
    doctorReport: options.doctorReport ?? {
      results: [
        { test: 'engine_local', ok: true, detail: 'Engine running' },
        { test: 'relay_tcp', ok: true, detail: 'Relay reachable over TLS 443' },
        { test: 'direct_udp', ok: true, detail: 'Direct QUIC ready' },
        { test: 'swarm_peers', ok: true, detail: '1 peer seen' },
      ],
      advice: [],
    },
  };

  const callLog: TauriCallRecord[] = [];
  const customHandlers = new Map<string, TauriCommandHandler>();
  const queuedFailures = new Map<string, Array<string | Error>>();
  const listeners = new Map<string, Set<TauriEventCallback<any>>>();
  const backgroundSyncSecrets = new Set<string>(
    state.databases
      .filter((db) => !db.is_active && db.sync_enabled)
      .map((db) => db.network_secret)
  );
  let nextEventId = 1;

  const ensureActiveDatabase = (secret: string) => {
    let found = false;
    for (const db of state.databases) {
      if (db.network_secret === secret) {
        db.is_active = true;
        db.sync_enabled = true;
        found = true;
      } else {
        db.is_active = false;
        db.sync_enabled = backgroundSyncSecrets.has(db.network_secret);
      }
    }
    if (!found) {
      state.databases.push({
        network_secret: secret,
        display_name: makeDisplayName(secret),
        custom_name: null,
        db_file: makeDbFile(secret),
        file_count: 0,
        seedable_file_count: 0,
        is_active: true,
        sync_enabled: true,
      });
    }
  };

  const recomputeEffectiveProfile = () => {
    const override = state.networkProfile.override_active;
    if (override === 'campus' || override === 'trusted') {
      state.networkProfile.profile = override;
      return;
    }
    const matchingRule = state.ssidRules.find((r) => r.ssid === state.networkProfile.ssid);
    if (matchingRule) {
      state.networkProfile.profile = matchingRule.profile;
    } else {
      state.networkProfile.profile = 'unknown';
    }
  };

  const builtinDispatch = async (
    command: string,
    args: Record<string, unknown>
  ): Promise<unknown> => {
    switch (command) {
      case 'get_app_settings':
        return clone(state.settings);

      case 'update_app_settings': {
        const incoming = (args.settings ?? {}) as Partial<AppSettings>;
        state.settings = { ...state.settings, ...incoming };
        if (incoming.network_secret !== undefined) {
          ensureActiveDatabase(incoming.network_secret);
        }
        return undefined;
      }

      case 'set_network_secret': {
        const secret = String(args.secret ?? '').trim();
        const name = args.name !== undefined ? String(args.name).trim() : '';
        if (name && (!secret || name === secret)) {
          throw new Error(
            !secret
              ? 'Cannot assign a custom name to the default open network.'
              : 'Workspace name cannot match the secret passphrase (to avoid exposing your passphrase on screen).'
          );
        }
        state.settings.network_secret = secret;
        ensureActiveDatabase(secret);
        if (secret && name) {
          const target = state.databases.find((db) => db.network_secret === secret);
          if (target) {
            target.custom_name = name;
            target.display_name = name;
          }
        }
        return undefined;
      }

      case 'set_full_mirror': {
        state.settings.full_mirror = Boolean(args.enabled);
        return undefined;
      }

      case 'set_cache_limit': {
        if (typeof args.bytes === 'number') {
          state.settings.cache_limit_bytes = args.bytes;
        }
        if (args.fullMirror !== undefined) {
          state.settings.full_mirror = Boolean(args.fullMirror);
        }
        return undefined;
      }

      case 'set_network_profile_override': {
        const profile = String(args.profile ?? 'auto');
        state.networkProfile.override_active = profile === 'auto' ? null : profile;
        recomputeEffectiveProfile();
        return undefined;
      }

      case 'set_bandwidth_cap': {
        state.settings.bandwidth_cap = String(args.cap ?? '512kb');
        return undefined;
      }

      case 'set_battery_mode': {
        const mode = String(args.mode ?? 'pause') as BatteryMode;
        state.settings.battery_mode = mode;
        return undefined;
      }

      case 'set_warn_metered': {
        state.settings.warn_metered = Boolean(args.warn);
        return undefined;
      }

      case 'set_relay_url': {
        state.settings.relay_url = String(args.relayUrl ?? '');
        return undefined;
      }

      case 'get_network_profile':
        return clone(state.networkProfile);

      case 'list_ssid_rules':
        return clone(state.ssidRules);

      case 'add_ssid_rule': {
        const ssid = String(args.ssid ?? '');
        const profile = (args.profile === 'trusted' ? 'trusted' : 'campus') as 'campus' | 'trusted';
        const existing = state.ssidRules.find((r) => r.ssid === ssid);
        if (existing) {
          existing.profile = profile;
        } else {
          state.ssidRules.push({ ssid, profile, added_at: Date.now() });
        }
        recomputeEffectiveProfile();
        return undefined;
      }

      case 'delete_ssid_rule': {
        const ssid = String(args.ssid ?? '');
        state.ssidRules = state.ssidRules.filter((r) => r.ssid !== ssid);
        recomputeEffectiveProfile();
        return undefined;
      }

      case 'list_network_databases':
        return clone(state.databases);

      case 'switch_network_database': {
        const secret = String(args.secret ?? '');
        state.settings.network_secret = secret;
        ensureActiveDatabase(secret);
        return undefined;
      }

      case 'set_workspace_sync_enabled': {
        const secret = String(args.secret ?? '');
        const enabled = Boolean(args.enabled);
        const target = state.databases.find((db) => db.network_secret === secret);
        if (!target) {
          throw new Error('Workspace not found');
        }
        if (target.is_active && !enabled) {
          throw new Error('Cannot disable syncing for the currently active workspace');
        }
        if (enabled) {
          backgroundSyncSecrets.add(secret);
        } else {
          backgroundSyncSecrets.delete(secret);
        }
        target.sync_enabled = target.is_active || backgroundSyncSecrets.has(secret);
        return clone(state.databases);
      }

      case 'set_workspace_name': {
        const secret = String(args.secret ?? '').trim();
        const rawName = String(args.name ?? '').trim();
        if (!secret) {
          throw new Error('Cannot assign a custom name to the default open network.');
        }
        if (rawName.length > 64) {
          throw new Error('Workspace name cannot exceed 64 characters.');
        }
        if (rawName && rawName === secret) {
          throw new Error(
            'Workspace name cannot match the secret passphrase (to avoid exposing your passphrase on screen).'
          );
        }
        const target = state.databases.find((db) => db.network_secret === secret);
        if (!target) {
          throw new Error('Workspace not found');
        }
        if (rawName) {
          target.custom_name = rawName;
          target.display_name = rawName;
        } else {
          target.custom_name = null;
          target.display_name = makeDisplayName(secret);
        }
        return clone(state.databases);
      }

      case 'delete_network_database': {
        const secret = String(args.secret ?? '').trim();
        const active = state.databases.find((db) => db.is_active);
        if (active && active.network_secret === secret) {
          throw new Error(
            'Cannot delete the active network database. Switch to another network first.'
          );
        }
        backgroundSyncSecrets.delete(secret);
        state.databases = state.databases.filter((db) => db.network_secret !== secret);
        emit('workspace-sync-updated', undefined);
        return undefined;
      }

      case 'clear_active_database': {
        const active = state.databases.find((db) => db.is_active);
        if (active) {
          active.file_count = 0;
          active.seedable_file_count = 0;
        }
        return undefined;
      }

      case 'transfer_network_files': {
        const sourceSecret = String(args.sourceSecret ?? '').trim();
        const targetSecret = String(args.targetSecret ?? '').trim();
        if (sourceSecret === targetSecret) {
          throw new Error('Source and target network cannot be the same');
        }
        const sourceDb = state.databases.find((db) => db.network_secret === sourceSecret);
        if (!sourceDb) {
          throw new Error('Source network database not found');
        }
        const transferredCount = sourceDb.seedable_file_count;
        const skippedCloudOnly = Math.max(0, sourceDb.file_count - sourceDb.seedable_file_count);
        let targetDb = state.databases.find((db) => db.network_secret === targetSecret);
        if (!targetDb) {
          targetDb = {
            network_secret: targetSecret,
            display_name: makeDisplayName(targetSecret),
            custom_name: null,
            db_file: makeDbFile(targetSecret),
            file_count: 0,
            seedable_file_count: 0,
            is_active: false,
            sync_enabled: false,
          };
          state.databases.push(targetDb);
        }
        targetDb.file_count += transferredCount;
        targetDb.seedable_file_count += transferredCount;

        const summary: TransferSummary = {
          transferred_count: transferredCount,
          skipped_cloud_only_count: skippedCloudOnly,
          total_bytes_transferred: transferredCount * 4 * 1024 * 1024,
        };
        emit('workspace-sync-updated', undefined);
        return summary;
      }

      case 'get_node_id':
        return state.nodeId;

      case 'get_node_ticket':
        return state.nodeTicket;

      case 'get_node_addr':
        return state.nodeAddr;

      case 'list_peers':
        return clone(state.peers);

      case 'get_rendezvous_topic':
        return state.rendezvousTopic;

      case 'trigger_swarm_discovery':
        return undefined;

      case 'connect_peer': {
        const nodeId = String(args.nodeId ?? args.nodeAddrOrTicket ?? '');
        const relayUrl = args.relayUrl ? String(args.relayUrl) : undefined;
        if (!state.peers.some((p) => p.node_id === nodeId)) {
          state.peers.push({ node_id: nodeId, relay_url: relayUrl });
        }
        return undefined;
      }

      case 'run_connection_doctor':
        return clone(state.doctorReport);

      case 'check_app_update':
        return clone(state.updateInfo);

      case 'get_swarm_version_info':
        return { median_version: state.swarmMedianVersion };

      case 'pick_backup_save_dialog': {
        const chosen =
          state.saveDialogQueue.length > 0
            ? state.saveDialogQueue.shift() ?? null
            : state.defaultSavePath;
        state.approvedSavePath = chosen;
        return chosen;
      }

      case 'export_app_backup': {
        const destPath = String(args.destPath ?? '');
        if (!destPath || state.approvedSavePath !== destPath) {
          throw new Error('Backup destination path must be approved via native save dialog');
        }
        // Consume the one-shot picker approval
        state.approvedSavePath = null;
        return destPath;
      }

      case 'pick_backup_restore_dialog': {
        const chosen =
          state.restoreDialogQueue.length > 0
            ? state.restoreDialogQueue.shift() ?? null
            : state.defaultRestorePath;
        state.approvedRestorePath = chosen;
        return chosen;
      }

      case 'inspect_app_backup': {
        const filePath = String(args.filePath ?? '');
        if (!filePath || state.approvedRestorePath !== filePath) {
          throw new Error('Backup restore path must be approved via native open dialog');
        }
        return (
          state.backupArchiveInfoByPath[filePath] ?? {
            has_database: true,
            has_encrypted_identity: false,
            has_legacy_identity: false,
          }
        );
      }

      case 'restore_app_backup': {
        const filePath = String(args.filePath ?? '');
        if (!filePath || state.approvedRestorePath !== filePath) {
          throw new Error('Backup restore path must be approved via native open dialog');
        }
        // Consume the one-shot picker approval
        state.approvedRestorePath = null;
        return `Workspace restored successfully from ${filePath}`;
      }

      case 'download_app_update': {
        state.updateInfo.is_pending = true;
        return `Update v${state.updateInfo.version} downloaded and staged for restart.`;
      }

      case 'install_app_update':
        return undefined;

      case 'restart_app':
        return undefined;

      case 'set_native_drop_enabled':
        return undefined;

      default:
        throw new Error(`Unhandled Tauri IPC command in test harness: ${command}`);
    }
  };

  const invoke = async <T = unknown>(
    command: string,
    args: Record<string, unknown> = {}
  ): Promise<T> => {
    callLog.push({ command, args: clone(args) });

    const failureQueue = queuedFailures.get(command);
    if (failureQueue && failureQueue.length > 0) {
      const nextErr = failureQueue.shift()!;
      throw typeof nextErr === 'string' ? new Error(nextErr) : nextErr;
    }

    const custom = customHandlers.get(command);
    if (custom) {
      return (await custom(args, state)) as T;
    }

    return (await builtinDispatch(command, args)) as T;
  };

  const listen = async <T = unknown>(
    event: string,
    handler: TauriEventCallback<T>
  ): Promise<() => void> => {
    let set = listeners.get(event);
    if (!set) {
      set = new Set();
      listeners.set(event, set);
    }
    set.add(handler as TauriEventCallback<any>);

    return () => {
      const current = listeners.get(event);
      if (current) {
        current.delete(handler as TauriEventCallback<any>);
        if (current.size === 0) {
          listeners.delete(event);
        }
      }
    };
  };

  const emit = <T = unknown>(event: string, payload: T) => {
    const set = listeners.get(event);
    if (!set) return;
    const evt: TauriEvent<T> = {
      event,
      id: nextEventId++,
      payload,
    };
    for (const cb of Array.from(set)) {
      cb(evt);
    }
  };

  const listenerCount = (event?: string): number => {
    if (event !== undefined) {
      return listeners.get(event)?.size ?? 0;
    }
    let total = 0;
    for (const set of listeners.values()) {
      total += set.size;
    }
    return total;
  };

  const setCommandHandler = (command: string, handler: TauriCommandHandler) => {
    customHandlers.set(command, handler);
  };

  const clearCommandHandler = (command: string) => {
    customHandlers.delete(command);
  };

  const failNext = (command: string, error: string | Error) => {
    const queue = queuedFailures.get(command) ?? [];
    queue.push(error);
    queuedFailures.set(command, queue);
  };

  const getCalls = (command?: string): TauriCallRecord[] => {
    if (!command) return callLog;
    return callLog.filter((c) => c.command === command);
  };

  const bind = (invokeMock: Mock, listenMock?: Mock) => {
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) =>
      invoke(cmd, args)
    );
    if (listenMock) {
      listenMock.mockReset();
      listenMock.mockImplementation((event: string, cb: TauriEventCallback<any>) =>
        listen(event, cb)
      );
    }
  };

  return {
    state,
    callLog,
    invoke,
    listen,
    emit,
    listenerCount,
    setCommandHandler,
    clearCommandHandler,
    failNext,
    getCalls,
    bind,
  };
}
