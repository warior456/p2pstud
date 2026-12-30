import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { NetworkDatabaseInfo, NetworkProfileInfo } from '../types';
import { areArraysEqual, areShallowEqual } from '../utils/equality';

// ---------------------------------------------------------------------------
// Shared Network Profile Store (deduplicated IPC + monotonic staleness guard)
// ---------------------------------------------------------------------------

let sharedProfile: NetworkProfileInfo | null = null;
let profileReqSeq = 0;
let profileAppliedSeq = 0;
let inFlightProfilePromise: Promise<NetworkProfileInfo | null> | null = null;
const profileSubscribers = new Set<(val: NetworkProfileInfo | null) => void>();
let profileEventUnlisten: (() => void) | null = null;
let profileEventInitInFlight = false;
let profileEventEpoch = 0;

function emitProfile(next: NetworkProfileInfo | null) {
  if (areShallowEqual(sharedProfile, next)) return;
  sharedProfile = next;
  for (const cb of profileSubscribers) {
    cb(next);
  }
}

export function setSharedNetworkProfile(profile: NetworkProfileInfo | null) {
  const seq = ++profileReqSeq;
  profileAppliedSeq = seq;
  emitProfile(profile);
}

export async function refreshSharedNetworkProfile(force = false): Promise<NetworkProfileInfo | null> {
  if (!force && inFlightProfilePromise) {
    return inFlightProfilePromise;
  }

  const seq = ++profileReqSeq;
  const promise = invoke<NetworkProfileInfo>('get_network_profile')
    .then((profile) => {
      if (seq < profileAppliedSeq) {
        return sharedProfile;
      }
      profileAppliedSeq = seq;
      if (profile) {
        emitProfile(profile);
      }
      return profile ?? sharedProfile;
    })
    .catch((err) => {
      console.warn('Failed to load network profile:', err);
      return sharedProfile;
    })
    .finally(() => {
      if (inFlightProfilePromise === promise) {
        inFlightProfilePromise = null;
      }
    });

  inFlightProfilePromise = promise;
  return promise;
}

function ensureProfileEventSubscription() {
  if (profileEventUnlisten || profileEventInitInFlight) return;
  const epoch = profileEventEpoch;
  profileEventInitInFlight = true;
  listen<NetworkProfileInfo>('network-profile-changed', (e) => {
    if (epoch !== profileEventEpoch || profileSubscribers.size === 0) return;
    setSharedNetworkProfile(e.payload);
  })
    .then((unlisten) => {
      if (epoch === profileEventEpoch) {
        profileEventInitInFlight = false;
      }
      if (
        epoch !== profileEventEpoch ||
        profileSubscribers.size === 0 ||
        profileEventUnlisten !== null
      ) {
        unlisten();
      } else {
        profileEventUnlisten = unlisten;
      }
    })
    .catch(() => {
      if (epoch === profileEventEpoch) {
        profileEventInitInFlight = false;
      }
    });
}

function resetProfileStoreIfUnused() {
  if (profileSubscribers.size > 0) return;
  profileEventEpoch += 1;
  if (profileEventUnlisten) {
    profileEventUnlisten();
    profileEventUnlisten = null;
  }
  profileEventInitInFlight = false;
  sharedProfile = null;
  profileAppliedSeq = ++profileReqSeq;
  inFlightProfilePromise = null;
}

export function useSharedNetworkProfile() {
  const [networkProfile, setNetworkProfile] = useState<NetworkProfileInfo | null>(
    () => sharedProfile
  );

  useEffect(() => {
    profileSubscribers.add(setNetworkProfile);
    if (sharedProfile !== null) {
      setNetworkProfile(sharedProfile);
    }
    ensureProfileEventSubscription();

    return () => {
      profileSubscribers.delete(setNetworkProfile);
      resetProfileStoreIfUnused();
    };
  }, []);

  const refresh = useCallback((force = false) => refreshSharedNetworkProfile(force), []);

  return {
    networkProfile,
    refreshNetworkProfile: refresh,
    setNetworkProfile: setSharedNetworkProfile,
  };
}

// ---------------------------------------------------------------------------
// Shared Workspaces (list_network_databases) Store
// ---------------------------------------------------------------------------

let sharedWorkspaces: NetworkDatabaseInfo[] = [];
let workspacesReqSeq = 0;
let workspacesAppliedSeq = 0;
let inFlightWorkspacesPromise: Promise<NetworkDatabaseInfo[]> | null = null;
const workspaceSubscribers = new Set<(val: NetworkDatabaseInfo[]) => void>();

function emitWorkspaces(next: NetworkDatabaseInfo[]) {
  if (areArraysEqual(sharedWorkspaces, next, areShallowEqual)) return;
  sharedWorkspaces = next;
  for (const cb of workspaceSubscribers) {
    cb(next);
  }
}

export function setSharedWorkspaces(list: NetworkDatabaseInfo[]) {
  const seq = ++workspacesReqSeq;
  workspacesAppliedSeq = seq;
  emitWorkspaces(Array.isArray(list) ? list : []);
}

export async function refreshSharedWorkspaces(force = false): Promise<NetworkDatabaseInfo[]> {
  if (!force && inFlightWorkspacesPromise) {
    return inFlightWorkspacesPromise;
  }

  const seq = ++workspacesReqSeq;
  const promise = invoke<NetworkDatabaseInfo[]>('list_network_databases')
    .then((list) => {
      if (seq < workspacesAppliedSeq) {
        return sharedWorkspaces;
      }
      workspacesAppliedSeq = seq;
      const normalized = Array.isArray(list) ? list : [];
      emitWorkspaces(normalized);
      return normalized;
    })
    .catch((err) => {
      console.warn('Failed to load network databases:', err);
      return sharedWorkspaces;
    })
    .finally(() => {
      if (inFlightWorkspacesPromise === promise) {
        inFlightWorkspacesPromise = null;
      }
    });

  inFlightWorkspacesPromise = promise;
  return promise;
}

function resetWorkspacesStoreIfUnused() {
  if (workspaceSubscribers.size > 0) return;
  sharedWorkspaces = [];
  workspacesAppliedSeq = ++workspacesReqSeq;
  inFlightWorkspacesPromise = null;
}

export function useSharedWorkspaces() {
  const [workspaces, setWorkspaces] = useState<NetworkDatabaseInfo[]>(() => sharedWorkspaces);

  useEffect(() => {
    workspaceSubscribers.add(setWorkspaces);
    setWorkspaces(sharedWorkspaces);
    return () => {
      workspaceSubscribers.delete(setWorkspaces);
      resetWorkspacesStoreIfUnused();
    };
  }, []);

  const refresh = useCallback((force = false) => refreshSharedWorkspaces(force), []);

  return {
    workspaces,
    refreshWorkspaces: refresh,
    setWorkspaces: setSharedWorkspaces,
  };
}
