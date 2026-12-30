import { invoke } from '@tauri-apps/api/core';
import type { NetworkDatabaseInfo } from '../types';
import {
  refreshSharedWorkspaces,
  setSharedWorkspaces,
} from '../hooks/useSharedWorkspaceState';

export const ACTIVE_TRANSFER_WORKSPACE_GUARD_MSG =
  'Cannot switch workspaces or change network secret while an upload or import is in progress. Please wait for it to finish.';

export interface WorkspaceActionResult {
  ok: boolean;
  error?: string;
  safeLabel?: string;
  databases?: NetworkDatabaseInfo[];
}

export async function joinOrSaveWorkspaceSecret(params: {
  secret: string;
  name?: string;
  hasActiveTransfer?: boolean;
}): Promise<WorkspaceActionResult> {
  if (params.hasActiveTransfer) {
    return { ok: false, error: ACTIVE_TRANSFER_WORKSPACE_GUARD_MSG };
  }

  const trimmedSecret = params.secret.trim();
  const trimmedName = (params.name ?? '').trim();

  try {
    if (trimmedSecret && trimmedName) {
      await invoke('set_network_secret', { secret: trimmedSecret, name: trimmedName });
    } else {
      await invoke('set_network_secret', { secret: trimmedSecret });
    }
    const databases = await refreshSharedWorkspaces(true);
    const safeLabel = trimmedSecret
      ? trimmedName && trimmedName !== trimmedSecret
        ? trimmedName
        : 'Private Workspace'
      : 'Default Network (Open Swarm)';
    return { ok: true, safeLabel, databases };
  } catch (err) {
    return { ok: false, error: String(err) };
  }
}

export async function switchWorkspaceDatabase(params: {
  secret: string;
  hasActiveTransfer?: boolean;
}): Promise<WorkspaceActionResult> {
  if (params.hasActiveTransfer) {
    return {
      ok: false,
      error:
        'Cannot switch workspaces while an upload or import is in progress. Please wait for it to finish.',
    };
  }

  try {
    await invoke('switch_network_database', { secret: params.secret });
    const databases = await refreshSharedWorkspaces(true);
    const safeLabel = params.secret ? 'Private Network' : 'Default Open Network';
    return { ok: true, safeLabel, databases };
  } catch (err) {
    return { ok: false, error: String(err) };
  }
}

export async function setWorkspaceSyncEnabled(params: {
  secret: string;
  enabled: boolean;
}): Promise<WorkspaceActionResult> {
  try {
    const updated = await invoke<NetworkDatabaseInfo[]>('set_workspace_sync_enabled', {
      secret: params.secret,
      enabled: params.enabled,
    });
    if (Array.isArray(updated)) {
      setSharedWorkspaces(updated);
      return { ok: true, databases: updated };
    }
    const databases = await refreshSharedWorkspaces(true);
    return { ok: true, databases };
  } catch (err) {
    return { ok: false, error: String(err) };
  }
}

export async function renameWorkspaceDatabase(params: {
  secret: string;
  name: string;
}): Promise<WorkspaceActionResult> {
  try {
    const updated = await invoke<NetworkDatabaseInfo[]>('set_workspace_name', {
      secret: params.secret,
      name: params.name,
    });
    if (Array.isArray(updated)) {
      setSharedWorkspaces(updated);
      return { ok: true, databases: updated };
    }
    const databases = await refreshSharedWorkspaces(true);
    return { ok: true, databases };
  } catch (err) {
    return { ok: false, error: String(err) };
  }
}
