import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import {
  SsidRule,
  PeerInfo,
  TransferSummary,
  AppSettings,
  getSafeWorkspaceLabel,
} from '../../types';
import { useInterval } from '../../hooks/useInterval';
import { useAutoSaveSetting } from '../../hooks/useAutoSaveSetting';
import {
  useSharedNetworkProfile,
  useSharedWorkspaces,
} from '../../hooks/useSharedWorkspaceState';
import { areArraysEqual, areShallowEqual } from '../../utils/equality';
import { useDialog } from '../Modals/DialogProvider';
import {
  joinOrSaveWorkspaceSecret,
  switchWorkspaceDatabase,
  setWorkspaceSyncEnabled,
  renameWorkspaceDatabase,
} from '../../utils/workspaceController';

export interface UseNetworkSettingsOptions {
  pollDynamic?: boolean;
  hasActiveTransfer?: boolean;
}

export function useNetworkSettingsData(options: UseNetworkSettingsOptions = {}) {
  const { pollDynamic = true, hasActiveTransfer = false } = options;
  const hasActiveTransferRef = useRef<boolean>(hasActiveTransfer);
  hasActiveTransferRef.current = hasActiveTransfer;
  const mountedRef = useRef<boolean>(true);
  const workspaceActionBusyRef = useRef<boolean>(false);
  const [workspaceGuardError, setWorkspaceGuardError] = useState<string | null>(null);
  const [secretFeedback, setSecretFeedback] = useState<{ msg: string; isError: boolean } | null>(null);
  const [workspaceFeedback, setWorkspaceFeedback] = useState<{ msg: string; isError: boolean } | null>(null);
  const [relayFeedback, setRelayFeedback] = useState<{ msg: string; isError: boolean } | null>(null);
  const { confirm, notify, dialogHost } = useDialog();

  useEffect(() => {
    if (!hasActiveTransfer) {
      setWorkspaceGuardError(null);
    }
  }, [hasActiveTransfer]);

  // Shared deduplicated Network Profile & Workspaces state (Wave 3.5)
  const {
    networkProfile: profileInfo,
    refreshNetworkProfile,
  } = useSharedNetworkProfile();
  const {
    workspaces: databases,
    refreshWorkspaces,
  } = useSharedWorkspaces();

  const [ssidRules, setSsidRules] = useState<SsidRule[]>([]);
  const [newSsid, setNewSsid] = useState<string>('');
  const [newProfile, setNewProfile] = useState<'campus' | 'trusted'>('campus');
  const [showDoctor, setShowDoctor] = useState<boolean>(false);
  const [isSavingRule, setIsSavingRule] = useState<boolean>(false);
  const [ruleError, setRuleError] = useState<string | null>(null);

  // Identity & Swarm Peers
  const [nodeId, setNodeId] = useState<string>('');
  const [nodeTicket, setNodeTicket] = useState<string>('');
  const [nodeAddr, setNodeAddr] = useState<string>('');
  const [relayUrl, setRelayUrl] = useState<string>('https://euc1-1.relay.n0.iroh.link/');
  const [peerInput, setPeerInput] = useState<string>('');
  const [peerRelayInput, setPeerRelayInput] = useState<string>('');
  const [networkSecret, setNetworkSecret] = useState<string>('');
  const [workspaceName, setWorkspaceName] = useState<string>('');
  const [savingSecret, setSavingSecret] = useState<boolean>(false);
  const [showSecret, setShowSecret] = useState<boolean>(false);
  const [connectStatus, setConnectStatus] = useState<{ msg: string; isError: boolean } | null>(null);
  const [connecting, setConnecting] = useState<boolean>(false);
  const [savingRelay, setSavingRelay] = useState<boolean>(false);
  const [copiedId, setCopiedId] = useState<boolean>(false);
  const [copiedTicket, setCopiedTicket] = useState<boolean>(false);
  const [peers, setPeers] = useState<PeerInfo[]>([]);
  const [rendezvousTopic, setRendezvousTopic] = useState<string>('');
  const [triggeringDiscovery, setTriggeringDiscovery] = useState<boolean>(false);
  const [discoveryMsg, setDiscoveryMsg] = useState<string | null>(null);

  // Network Databases & Multi-Swarm Workspaces
  const [switchingDb, setSwitchingDb] = useState<string | null>(null);
  const [togglingSyncDb, setTogglingSyncDb] = useState<string | null>(null);
  const [renamingDb, setRenamingDb] = useState<string | null>(null);
  const [transferSource, setTransferSource] = useState<string | null>(null);
  const [transferTarget, setTransferTarget] = useState<string>('');
  const [transferring, setTransferring] = useState<boolean>(false);
  const [transferSummary, setTransferSummary] = useState<TransferSummary | null>(null);
  const secretInputRef = useRef<HTMLInputElement>(null);

  // Monotonic request-ID guards (Wave 3.5)
  const rulesReqIdRef = useRef<number>(0);
  const settingsReqIdRef = useRef<number>(0);
  const staticIdentityReqIdRef = useRef<number>(0);
  const dynamicNetworkReqIdRef = useRef<number>(0);

  const focusNetworkSecretInput = useCallback(() => {
    const input = secretInputRef.current;
    if (input) {
      if (typeof input.scrollIntoView === 'function') {
        input.scrollIntoView({ behavior: 'smooth', block: 'center' });
      }
      input.focus();
    }
  }, []);

  const overrideSetting = useAutoSaveSetting<string>({
    initialValue: 'auto',
    onSave: async (mode) => {
      await invoke('set_network_profile_override', { profile: mode });
      await refreshNetworkProfile(true);
      const rules = await invoke<SsidRule[]>('list_ssid_rules');
      if (mountedRef.current) {
        setSsidRules(rules || []);
      }
    },
    formatError: (err) => `Failed to set override: ${String(err)}`,
  });

  // Sync overrideSetting whenever shared profile updates
  useEffect(() => {
    if (profileInfo) {
      overrideSetting.syncValue(profileInfo.override_active || 'auto');
    }
  }, [profileInfo, overrideSetting.syncValue]);

  const fetchProfileAndRules = useCallback(async () => {
    const reqId = ++rulesReqIdRef.current;
    try {
      const info = await refreshNetworkProfile(false);
      if (!mountedRef.current || rulesReqIdRef.current !== reqId) return;
      if (info) {
        overrideSetting.syncValue(info.override_active || 'auto');
      }

      const rules = await invoke<SsidRule[]>('list_ssid_rules');
      if (!mountedRef.current || rulesReqIdRef.current !== reqId) return;
      setSsidRules(rules || []);
    } catch (err) {
      console.warn('Failed to load profile and rules:', err);
    }
  }, [overrideSetting.syncValue, refreshNetworkProfile]);

  const fetchDatabases = useCallback(async (force = false) => {
    await refreshWorkspaces(force);
  }, [refreshWorkspaces]);

  const loadSettingsOnce = useCallback(async () => {
    const reqId = ++settingsReqIdRef.current;
    try {
      const settings = await invoke<AppSettings>('get_app_settings');
      if (!mountedRef.current || settingsReqIdRef.current !== reqId) return;
      if (settings?.relay_url) setRelayUrl(settings.relay_url);
      if (settings?.network_secret !== undefined) setNetworkSecret(settings.network_secret);
    } catch {
      // Fallback
    }
  }, []);

  const nodeIdRef = useRef<string>(nodeId);
  nodeIdRef.current = nodeId;
  const rendezvousTopicRef = useRef<string>(rendezvousTopic);
  rendezvousTopicRef.current = rendezvousTopic;
  const nodeTicketRef = useRef<string>(nodeTicket);
  nodeTicketRef.current = nodeTicket;
  const nodeAddrRef = useRef<string>(nodeAddr);
  nodeAddrRef.current = nodeAddr;
  const peersRef = useRef<PeerInfo[]>(peers);
  peersRef.current = peers;

  const loadStaticIdentity = useCallback(async () => {
    const reqId = ++staticIdentityReqIdRef.current;
    const [idResult, topicResult] = await Promise.allSettled([
      invoke<string>('get_node_id'),
      invoke<string>('get_rendezvous_topic'),
    ]);
    if (!mountedRef.current || staticIdentityReqIdRef.current !== reqId) return;

    if (idResult.status === 'fulfilled' && idResult.value && nodeIdRef.current !== idResult.value) {
      nodeIdRef.current = idResult.value;
      setNodeId(idResult.value);
    }
    if (
      topicResult.status === 'fulfilled' &&
      topicResult.value &&
      rendezvousTopicRef.current !== topicResult.value
    ) {
      rendezvousTopicRef.current = topicResult.value;
      setRendezvousTopic(topicResult.value);
    }
  }, []);

  const loadDynamicNetworkInfo = useCallback(async () => {
    const reqId = ++dynamicNetworkReqIdRef.current;
    const [ticketResult, addrResult, peersResult] = await Promise.allSettled([
      invoke<string>('get_node_ticket'),
      invoke<string>('get_node_addr'),
      invoke<PeerInfo[]>('list_peers'),
    ]);
    if (!mountedRef.current || dynamicNetworkReqIdRef.current !== reqId) return;

    if (
      ticketResult.status === 'fulfilled' &&
      ticketResult.value &&
      nodeTicketRef.current !== ticketResult.value
    ) {
      nodeTicketRef.current = ticketResult.value;
      setNodeTicket(ticketResult.value);
    }
    if (
      addrResult.status === 'fulfilled' &&
      addrResult.value &&
      nodeAddrRef.current !== addrResult.value
    ) {
      nodeAddrRef.current = addrResult.value;
      setNodeAddr(addrResult.value);
    }
    if (peersResult.status === 'fulfilled' && peersResult.value) {
      const peerList = peersResult.value;
      if (!areArraysEqual(peersRef.current, peerList, areShallowEqual)) {
        peersRef.current = peerList;
        setPeers(peerList);
      }
    }
  }, []);

  const loadNetworkInfo = useCallback(async () => {
    await Promise.all([loadStaticIdentity(), loadDynamicNetworkInfo()]);
  }, [loadStaticIdentity, loadDynamicNetworkInfo]);

  const handleTriggerDiscovery = async () => {
    setTriggeringDiscovery(true);
    setDiscoveryMsg(null);
    try {
      await invoke('trigger_swarm_discovery');
      setDiscoveryMsg('Presence announced! Polling for swarm peers...');
      setTimeout(() => {
        loadDynamicNetworkInfo();
      }, 1500);
    } catch (err) {
      setDiscoveryMsg(`Discovery trigger failed: ${err}`);
    } finally {
      setTimeout(() => setTriggeringDiscovery(false), 2000);
    }
  };

  useEffect(() => {
    mountedRef.current = true;
    let active = true;
    fetchProfileAndRules();
    loadSettingsOnce();
    fetchDatabases(false);
    loadNetworkInfo();

    let unlistenReady: (() => void) | undefined;
    let unlistenSwitched: (() => void) | undefined;
    let unlistenSyncUpdated: (() => void) | undefined;
    listen('iroh-node-ready', () => {
      loadNetworkInfo();
    })
      .then((unlisten) => {
        if (!active) {
          unlisten();
        } else {
          unlistenReady = unlisten;
        }
      })
      .catch(() => {});

    listen('network-database-switched', () => {
      fetchDatabases(true);
      loadSettingsOnce();
      loadStaticIdentity();
      loadDynamicNetworkInfo();
    })
      .then((unlisten) => {
        if (!active) {
          unlisten();
        } else {
          unlistenSwitched = unlisten;
        }
      })
      .catch(() => {});

    listen('workspace-sync-updated', () => {
      fetchDatabases(true);
    })
      .then((unlisten) => {
        if (!active) {
          unlisten();
        } else {
          unlistenSyncUpdated = unlisten;
        }
      })
      .catch(() => {});

    return () => {
      active = false;
      mountedRef.current = false;
      if (unlistenReady) unlistenReady();
      if (unlistenSwitched) unlistenSwitched();
      if (unlistenSyncUpdated) unlistenSyncUpdated();
    };
  }, [
    fetchProfileAndRules,
    loadSettingsOnce,
    fetchDatabases,
    loadNetworkInfo,
    loadStaticIdentity,
    loadDynamicNetworkInfo,
  ]);

  useInterval(loadDynamicNetworkInfo, pollDynamic ? 3000 : null);

  const handleSetOverride = (mode: string) => {
    overrideSetting.setValue(mode);
  };

  const handleAddRule = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!newSsid.trim()) return;

    setIsSavingRule(true);
    setRuleError(null);
    try {
      await invoke('add_ssid_rule', { ssid: newSsid.trim(), profile: newProfile });
      setNewSsid('');
      await fetchProfileAndRules();
    } catch (err) {
      setRuleError(`Failed to add SSID rule: ${String(err)}`);
    } finally {
      setIsSavingRule(false);
    }
  };

  const handleDeleteRule = async (ssid: string) => {
    setRuleError(null);
    try {
      await invoke('delete_ssid_rule', { ssid });
      await fetchProfileAndRules();
    } catch (err) {
      setRuleError(`Failed to delete SSID rule: ${String(err)}`);
    }
  };

  const handleConnectPeer = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!peerInput.trim()) return;

    setConnecting(true);
    setConnectStatus(null);
    try {
      await invoke('connect_peer', {
        nodeId: peerInput.trim(),
        nodeAddrOrTicket: peerInput.trim(),
        relayUrl: peerRelayInput.trim() || null,
      });
      setConnectStatus({ msg: 'Successfully connected and initiated sync!', isError: false });
      setPeerInput('');
      setPeerRelayInput('');
      await loadNetworkInfo();
    } catch (err) {
      setConnectStatus({ msg: String(err), isError: true });
    } finally {
      setConnecting(false);
    }
  };

  const handleSaveSecret = async (e: React.FormEvent) => {
    e.preventDefault();
    if (workspaceActionBusyRef.current) return;
    workspaceActionBusyRef.current = true;
    setWorkspaceGuardError(null);
    setSecretFeedback(null);
    setSavingSecret(true);
    try {
      const res = await joinOrSaveWorkspaceSecret({
        secret: networkSecret,
        name: workspaceName,
        hasActiveTransfer: hasActiveTransferRef.current,
      });
      if (!res.ok) {
        const msg = res.error || 'Failed to save network secret.';
        if (hasActiveTransferRef.current) {
          setWorkspaceGuardError(msg);
          notify(msg, { variant: 'warning' });
        } else {
          const errMsg = `Failed to save network secret: ${msg}`;
          setSecretFeedback({ msg: errMsg, isError: true });
          notify(errMsg, { variant: 'error' });
        }
        return;
      }
      setWorkspaceName('');
      await loadStaticIdentity();
      const okMsg = 'P2P Network Secret saved! Active workspace database switched.';
      setSecretFeedback({ msg: okMsg, isError: false });
      notify(okMsg, { variant: 'success' });
    } finally {
      workspaceActionBusyRef.current = false;
      setSavingSecret(false);
    }
  };

  const handleSwitchDatabase = async (secret: string) => {
    if (workspaceActionBusyRef.current) return;
    workspaceActionBusyRef.current = true;
    setWorkspaceGuardError(null);
    setWorkspaceFeedback(null);
    setSwitchingDb(secret);
    try {
      const res = await switchWorkspaceDatabase({
        secret,
        hasActiveTransfer: hasActiveTransferRef.current,
      });
      if (!res.ok) {
        const msg = res.error || 'Failed to switch network.';
        if (hasActiveTransferRef.current) {
          setWorkspaceGuardError(msg);
          notify(msg, { variant: 'warning' });
        } else {
          const errMsg = `Failed to switch network: ${msg}`;
          setWorkspaceFeedback({ msg: errMsg, isError: true });
          notify(errMsg, { variant: 'error' });
        }
        return;
      }
      setNetworkSecret(secret);
      await loadNetworkInfo();
      const okMsg = `Switched active network to: ${res.safeLabel}`;
      setWorkspaceFeedback({ msg: okMsg, isError: false });
      notify(okMsg, { variant: 'success' });
    } finally {
      workspaceActionBusyRef.current = false;
      setSwitchingDb(null);
    }
  };

  const handleToggleWorkspaceSync = async (secret: string, enabled: boolean) => {
    if (workspaceActionBusyRef.current) return;
    workspaceActionBusyRef.current = true;
    setWorkspaceFeedback(null);
    setTogglingSyncDb(secret);
    try {
      const res = await setWorkspaceSyncEnabled({ secret, enabled });
      if (!res.ok) {
        const errMsg = `Failed to update workspace sync: ${res.error}`;
        setWorkspaceFeedback({ msg: errMsg, isError: true });
        notify(errMsg, { variant: 'error' });
      }
    } finally {
      workspaceActionBusyRef.current = false;
      setTogglingSyncDb(null);
    }
  };

  const handleRenameWorkspace = async (
    secret: string,
    name: string
  ): Promise<{ ok: boolean; error?: string }> => {
    if (workspaceActionBusyRef.current) {
      return { ok: false, error: 'Another workspace operation is in progress.' };
    }
    workspaceActionBusyRef.current = true;
    setRenamingDb(secret);
    try {
      const res = await renameWorkspaceDatabase({ secret, name });
      if (res.ok) {
        const trimmed = name.trim();
        notify(
          trimmed ? `Renamed workspace to "${trimmed}"` : 'Reset workspace name to default',
          { variant: 'success' }
        );
      }
      return { ok: res.ok, error: res.error };
    } finally {
      workspaceActionBusyRef.current = false;
      setRenamingDb(null);
    }
  };

  const handleDeleteDatabase = async (secret: string) => {
    const target = databases.find((d) => d.network_secret === secret);
    const label = target
      ? getSafeWorkspaceLabel(target)
      : secret
        ? 'Private Workspace'
        : 'Default Network (Open Swarm)';
    const accepted = await confirm({
      title: 'Delete Workspace Database',
      message: `Are you sure you want to permanently delete the database for "${label}"? This removes its catalog index and file records.`,
      confirmLabel: 'Delete Database',
      cancelLabel: 'Cancel',
      variant: 'danger',
    });
    if (!accepted) return;
    setWorkspaceFeedback(null);
    try {
      await invoke('delete_network_database', { secret });
      await fetchDatabases(true);
      const okMsg = `Deleted database for "${label}".`;
      setWorkspaceFeedback({ msg: okMsg, isError: false });
      notify(okMsg, { variant: 'success' });
    } catch (err) {
      const errMsg = `Failed to delete database: ${err}`;
      setWorkspaceFeedback({ msg: errMsg, isError: true });
      notify(errMsg, { variant: 'error' });
    }
  };

  const handleClearActiveDatabase = async () => {
    const accepted = await confirm({
      title: 'Clear Active Workspace Database',
      message:
        'Are you sure you want to clear all file records from this active network database?\n\nThis will reset the workspace file catalog for this network back to empty.',
      confirmLabel: 'Clear Database',
      cancelLabel: 'Cancel',
      variant: 'danger',
    });
    if (!accepted) return;
    setWorkspaceFeedback(null);
    try {
      await invoke('clear_active_database');
      await fetchDatabases(true);
      const okMsg = 'Active network database has been cleared.';
      setWorkspaceFeedback({ msg: okMsg, isError: false });
      notify(okMsg, { variant: 'success' });
    } catch (err) {
      const errMsg = `Failed to clear database: ${err}`;
      setWorkspaceFeedback({ msg: errMsg, isError: true });
      notify(errMsg, { variant: 'error' });
    }
  };

  const handleExecuteTransfer = async () => {
    if (transferSource === null) return;
    setWorkspaceFeedback(null);
    if (transferSource.trim() === transferTarget.trim()) {
      const errMsg = 'Source and target network cannot be the same.';
      setWorkspaceFeedback({ msg: errMsg, isError: true });
      notify(errMsg, { variant: 'warning' });
      return;
    }
    setTransferring(true);
    try {
      const summary = await invoke<TransferSummary>('transfer_network_files', {
        sourceSecret: transferSource,
        targetSecret: transferTarget.trim(),
      });
      setTransferSummary(summary);
      await fetchDatabases(true);
    } catch (err) {
      const errMsg = `Transfer failed: ${err}`;
      setWorkspaceFeedback({ msg: errMsg, isError: true });
      notify(errMsg, { variant: 'error' });
    } finally {
      setTransferring(false);
    }
  };

  const handleSaveRelay = async (e: React.FormEvent) => {
    e.preventDefault();
    setSavingRelay(true);
    setRelayFeedback(null);
    try {
      await invoke('set_relay_url', { relayUrl: relayUrl.trim() });
      const okMsg = 'Relay URL saved. Active connection will use the new relay.';
      setRelayFeedback({ msg: okMsg, isError: false });
      notify(okMsg, { variant: 'success' });
    } catch (err) {
      const errMsg = `Failed to save relay URL: ${err}`;
      setRelayFeedback({ msg: errMsg, isError: true });
      notify(errMsg, { variant: 'error' });
    } finally {
      setSavingRelay(false);
    }
  };

  const setPresetRelay = (url: string) => {
    setRelayUrl(url);
  };

  const copyToClipboard = (text: string, isTicket: boolean) => {
    navigator.clipboard.writeText(text);
    if (isTicket) {
      setCopiedTicket(true);
      setTimeout(() => setCopiedTicket(false), 2000);
    } else {
      setCopiedId(true);
      setTimeout(() => setCopiedId(false), 2000);
    }
  };

  return {
    profileInfo,
    ssidRules,
    overrideSetting,
    newSsid,
    setNewSsid,
    newProfile,
    setNewProfile,
    showDoctor,
    setShowDoctor,
    isSavingRule,
    ruleError,
    nodeId,
    nodeTicket,
    nodeAddr,
    relayUrl,
    setRelayUrl,
    peerInput,
    setPeerInput,
    peerRelayInput,
    setPeerRelayInput,
    networkSecret,
    setNetworkSecret,
    workspaceName,
    setWorkspaceName,
    savingSecret,
    showSecret,
    setShowSecret,
    connectStatus,
    connecting,
    savingRelay,
    copiedId,
    copiedTicket,
    peers,
    rendezvousTopic,
    triggeringDiscovery,
    discoveryMsg,
    databases,
    switchingDb,
    togglingSyncDb,
    renamingDb,
    hasActiveTransfer,
    isWorkspaceBusy:
      switchingDb !== null || togglingSyncDb !== null || renamingDb !== null || savingSecret,
    workspaceGuardError,
    secretFeedback,
    workspaceFeedback,
    relayFeedback,
    dialogHost,
    transferSource,
    setTransferSource,
    transferTarget,
    setTransferTarget,
    transferring,
    transferSummary,
    setTransferSummary,
    secretInputRef,
    focusNetworkSecretInput,
    fetchDatabases,
    loadNetworkInfo,
    handleTriggerDiscovery,
    handleSetOverride,
    handleAddRule,
    handleDeleteRule,
    handleConnectPeer,
    handleSaveSecret,
    handleSwitchDatabase,
    handleToggleWorkspaceSync,
    handleRenameWorkspace,
    handleDeleteDatabase,
    handleClearActiveDatabase,
    handleExecuteTransfer,
    handleSaveRelay,
    setPresetRelay,
    copyToClipboard,
  };
}

export type NetworkSettingsData = ReturnType<typeof useNetworkSettingsData>;
