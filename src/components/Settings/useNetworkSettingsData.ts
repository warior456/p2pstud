import { useState, useEffect, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import {
  NetworkProfileInfo,
  SsidRule,
  PeerInfo,
  NetworkDatabaseInfo,
  TransferSummary,
  AppSettings,
  getSafeWorkspaceLabel,
} from '../../types';
import { useInterval } from '../../hooks/useInterval';
import { useAutoSaveSetting } from '../../hooks/useAutoSaveSetting';
import { areArraysEqual, areShallowEqual } from '../../utils/equality';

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

  useEffect(() => {
    if (!hasActiveTransfer) {
      setWorkspaceGuardError(null);
    }
  }, [hasActiveTransfer]);
  // Network Profile & Stealth
  const [profileInfo, setProfileInfo] = useState<NetworkProfileInfo | null>(null);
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
  const [databases, setDatabases] = useState<NetworkDatabaseInfo[]>([]);
  const [switchingDb, setSwitchingDb] = useState<string | null>(null);
  const [togglingSyncDb, setTogglingSyncDb] = useState<string | null>(null);
  const [renamingDb, setRenamingDb] = useState<string | null>(null);
  const [transferSource, setTransferSource] = useState<string | null>(null);
  const [transferTarget, setTransferTarget] = useState<string>('');
  const [transferring, setTransferring] = useState<boolean>(false);
  const [transferSummary, setTransferSummary] = useState<TransferSummary | null>(null);
  const secretInputRef = useRef<HTMLInputElement>(null);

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
      const info = await invoke<NetworkProfileInfo>('get_network_profile');
      if (info) {
        setProfileInfo(info);
      }
      const rules = await invoke<SsidRule[]>('list_ssid_rules');
      setSsidRules(rules || []);
    },
    formatError: (err) => `Failed to set override: ${String(err)}`,
  });

  const fetchProfileAndRules = useCallback(async () => {
    try {
      const info = await invoke<NetworkProfileInfo>('get_network_profile');
      if (!mountedRef.current) return;
      if (info) {
        setProfileInfo(info);
        overrideSetting.syncValue(info.override_active || 'auto');
      }

      const rules = await invoke<SsidRule[]>('list_ssid_rules');
      if (!mountedRef.current) return;
      setSsidRules(rules || []);
    } catch (err) {
      console.warn('Failed to load profile and rules:', err);
    }
  }, [overrideSetting.syncValue]);

  const fetchDatabases = useCallback(async () => {
    try {
      const list = await invoke<NetworkDatabaseInfo[]>('list_network_databases');
      if (!mountedRef.current) return;
      setDatabases(Array.isArray(list) ? list : []);
    } catch (err) {
      console.warn('Failed to list network databases:', err);
    }
  }, []);

  const loadSettingsOnce = useCallback(async () => {
    try {
      const settings = await invoke<AppSettings>('get_app_settings');
      if (!mountedRef.current) return;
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
    const [idResult, topicResult] = await Promise.allSettled([
      invoke<string>('get_node_id'),
      invoke<string>('get_rendezvous_topic'),
    ]);
    if (!mountedRef.current) return;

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
    const [ticketResult, addrResult, peersResult] = await Promise.allSettled([
      invoke<string>('get_node_ticket'),
      invoke<string>('get_node_addr'),
      invoke<PeerInfo[]>('list_peers'),
    ]);
    if (!mountedRef.current) return;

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
    fetchDatabases();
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
      fetchDatabases();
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
      fetchDatabases();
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
    if (hasActiveTransferRef.current) {
      const msg =
        'Cannot switch workspaces or change network secret while an upload or import is in progress. Please wait for it to finish.';
      setWorkspaceGuardError(msg);
      alert(msg);
      return;
    }
    if (workspaceActionBusyRef.current) return;
    workspaceActionBusyRef.current = true;
    setWorkspaceGuardError(null);
    setSavingSecret(true);
    try {
      const trimmedSecret = networkSecret.trim();
      const trimmedName = workspaceName.trim();
      if (trimmedSecret && trimmedName) {
        await invoke('set_network_secret', { secret: trimmedSecret, name: trimmedName });
      } else {
        await invoke('set_network_secret', { secret: trimmedSecret });
      }
      setWorkspaceName('');
      await fetchDatabases();
      await loadStaticIdentity();
      alert('P2P Network Secret saved! Active workspace database switched.');
    } catch (err) {
      alert(`Failed to save network secret: ${err}`);
    } finally {
      workspaceActionBusyRef.current = false;
      setSavingSecret(false);
    }
  };

  const handleSwitchDatabase = async (secret: string) => {
    if (hasActiveTransferRef.current) {
      const msg =
        'Cannot switch workspaces while an upload or import is in progress. Please wait for it to finish.';
      setWorkspaceGuardError(msg);
      alert(msg);
      return;
    }
    if (workspaceActionBusyRef.current) return;
    workspaceActionBusyRef.current = true;
    setWorkspaceGuardError(null);
    setSwitchingDb(secret);
    try {
      await invoke('switch_network_database', { secret });
      setNetworkSecret(secret);
      await fetchDatabases();
      await loadNetworkInfo();
      const safeLabel = secret ? 'Private Network' : 'Default Open Network';
      alert(`Switched active network to: ${safeLabel}`);
    } catch (err) {
      alert(`Failed to switch network: ${err}`);
    } finally {
      workspaceActionBusyRef.current = false;
      setSwitchingDb(null);
    }
  };

  const handleToggleWorkspaceSync = async (secret: string, enabled: boolean) => {
    if (workspaceActionBusyRef.current) return;
    workspaceActionBusyRef.current = true;
    setTogglingSyncDb(secret);
    try {
      const updated = await invoke<NetworkDatabaseInfo[]>('set_workspace_sync_enabled', {
        secret,
        enabled,
      });
      if (Array.isArray(updated)) {
        setDatabases(updated);
      } else {
        await fetchDatabases();
      }
    } catch (err) {
      alert(`Failed to update workspace sync: ${err}`);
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
      const updated = await invoke<NetworkDatabaseInfo[]>('set_workspace_name', {
        secret,
        name,
      });
      if (Array.isArray(updated)) {
        setDatabases(updated);
      } else {
        await fetchDatabases();
      }
      return { ok: true };
    } catch (err) {
      return { ok: false, error: String(err) };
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
    if (
      !confirm(
        `Are you sure you want to permanently delete the database for "${label}"? This removes its catalog index and file records.`
      )
    )
      return;
    try {
      await invoke('delete_network_database', { secret });
      await fetchDatabases();
    } catch (err) {
      alert(`Failed to delete database: ${err}`);
    }
  };

  const handleClearActiveDatabase = async () => {
    if (
      !confirm(
        'Are you sure you want to clear all file records from this active network database?\n\nThis will reset the workspace file catalog for this network back to empty.'
      )
    )
      return;
    try {
      await invoke('clear_active_database');
      await fetchDatabases();
      alert('Active network database has been cleared.');
    } catch (err) {
      alert(`Failed to clear database: ${err}`);
    }
  };

  const handleExecuteTransfer = async () => {
    if (transferSource === null) return;
    if (transferSource.trim() === transferTarget.trim()) {
      alert('Source and target network cannot be the same.');
      return;
    }
    setTransferring(true);
    try {
      const summary = await invoke<TransferSummary>('transfer_network_files', {
        sourceSecret: transferSource,
        targetSecret: transferTarget.trim(),
      });
      setTransferSummary(summary);
      await fetchDatabases();
    } catch (err) {
      alert(`Transfer failed: ${err}`);
    } finally {
      setTransferring(false);
    }
  };

  const handleSaveRelay = async (e: React.FormEvent) => {
    e.preventDefault();
    setSavingRelay(true);
    try {
      await invoke('set_relay_url', { relayUrl: relayUrl.trim() });
      alert('Relay URL saved. Active connection will use the new relay.');
    } catch (err) {
      alert(`Failed to save relay URL: ${err}`);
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
