import React, { useId, useState, useMemo, useEffect } from 'react';
import {
  Plus,
  Trash,
  Shield,
  House,
  Stethoscope,
  Radio,
  Copy,
  Check,
  UserPlus,
  Network,
  RefreshCw,
  Key,
  Lock,
  Server,
  Globe,
  Wifi,
  Database as DatabaseIcon,
  ArrowRightLeft,
  CircleCheck,
  Pencil,
  X,
} from 'lucide-react';
import { getSafeWorkspaceLabel } from '../../types';
import { ConnectionDoctor } from '../Onboarding/ConnectionDoctor';
import { FormField, IconButton, PassphraseInput, StatusBanner } from '../ui';
import { PublicSwarmSafetyNotice } from '../ui/PublicSwarmSafetyNotice';
import { SaveStatusPill } from './SaveStatusPill';
import { useNetworkSettingsData, type NetworkSettingsData } from './useNetworkSettingsData';

export { useNetworkSettingsData };
export type { NetworkSettingsData };

export const WifiProfileCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const doctorPanelId = useId();
  const { profileInfo, showDoctor, setShowDoctor } = data;

  return (
    <div className="space-y-4">
      <div className="bg-white border border-slate-200 rounded-xl p-5 flex flex-wrap items-center justify-between gap-4 shadow-xs">
        <div className="space-y-1.5">
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-[11px] font-semibold text-fg-muted uppercase tracking-wider">
              Current Wi-Fi Profile
            </span>
            {profileInfo?.profile === 'campus' && (
              <span className="px-2 py-0.5 bg-indigo-50 text-indigo-700 text-xs font-bold rounded-full flex items-center gap-1 border border-indigo-200">
                <Shield className="w-3 h-3 text-indigo-600" />
                Privacy Shield / Stealth Active
              </span>
            )}
            {profileInfo?.profile === 'trusted' && (
              <span className="px-2 py-0.5 bg-emerald-50 text-emerald-700 text-xs font-bold rounded-full flex items-center gap-1 border border-emerald-200">
                <House className="w-3 h-3 text-emerald-600" />
                Trusted Network Active
              </span>
            )}
            {profileInfo?.profile === 'unknown' && (
              <span className="px-2 py-0.5 bg-slate-100 text-slate-700 text-xs font-medium rounded-full">
                Unclassified Network
              </span>
            )}
          </div>
          <div className="text-sm font-medium text-slate-900 flex flex-wrap items-center gap-2">
            <span>
              SSID: <strong className="font-mono">{profileInfo?.ssid || 'Ethernet / Unknown'}</strong>
            </span>
            {profileInfo?.lecture_throttle_active && (
              <span className="text-xs text-amber-600 font-medium">(Lecture Hours: Cap 512 KB/s)</span>
            )}
          </div>
        </div>

        <button
          type="button"
          aria-expanded={showDoctor}
          aria-controls={doctorPanelId}
          onClick={() => setShowDoctor(!showDoctor)}
          className="inline-flex items-center gap-1.5 px-3.5 py-2 bg-blue-50/70 text-blue-700 hover:bg-blue-100/80 rounded-lg text-xs font-semibold transition border border-blue-200 cursor-pointer shrink-0"
        >
          <Stethoscope className="w-3.5 h-3.5" />
          {showDoctor ? 'Hide Connection Doctor' : 'Connection Doctor'}
        </button>
      </div>

      {showDoctor && (
        <div id={doctorPanelId} className="animate-in fade-in slide-in-from-top duration-200">
          <ConnectionDoctor />
        </div>
      )}
    </div>
  );
};

export const NetworkProfilesCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const {
    overrideSetting,
    handleSetOverride,
    ssidRules,
    handleDeleteRule,
    handleAddRule,
    newSsid,
    setNewSsid,
    newProfile,
    setNewProfile,
    isSavingRule,
    ruleError,
  } = data;

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-5">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="flex items-start gap-3">
          <div className="w-8 h-8 rounded-lg bg-indigo-50 text-indigo-600 flex items-center justify-center shrink-0 mt-0.5">
            <Shield className="w-4 h-4" />
          </div>
          <div>
            <h3 className="text-sm font-bold text-slate-900">Network Profiles & Campus Stealth</h3>
            <p className="text-xs text-slate-500 mt-0.5">
              Configure profile detection on university Wi-Fi networks (disables mDNS/DHT, enforces port 443 relay).
            </p>
          </div>
        </div>
        <SaveStatusPill status={overrideSetting.status} error={overrideSetting.error} />
      </div>

      <div>
        <div className="text-xs font-semibold text-slate-800 mb-2.5">Profile Override Mode</div>
        <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
          <button
            type="button"
            aria-pressed={overrideSetting.value === 'auto'}
            disabled={overrideSetting.isSaving}
            onClick={() => handleSetOverride('auto')}
            className={`p-3.5 rounded-xl border text-left transition cursor-pointer disabled:opacity-60 ${
              overrideSetting.value === 'auto'
                ? 'border-blue-600 bg-blue-50/40 ring-1 ring-blue-600'
                : 'border-slate-200 bg-white hover:border-slate-300 hover:bg-slate-50'
            }`}
          >
            <div className="flex items-center gap-2 text-xs font-semibold text-slate-900">
              <Globe className="w-4 h-4 text-blue-600 shrink-0" />
              Auto-Detect
            </div>
            <p className="text-[11px] text-slate-500 mt-1">Detect via SSID rules</p>
          </button>

          <button
            type="button"
            aria-pressed={overrideSetting.value === 'campus'}
            disabled={overrideSetting.isSaving}
            onClick={() => handleSetOverride('campus')}
            className={`p-3.5 rounded-xl border text-left transition cursor-pointer disabled:opacity-60 ${
              overrideSetting.value === 'campus'
                ? 'border-indigo-600 bg-indigo-50/40 ring-1 ring-indigo-600'
                : 'border-slate-200 bg-white hover:border-slate-300 hover:bg-slate-50'
            }`}
          >
            <div className="flex items-center gap-2 text-xs font-semibold text-indigo-950">
              <Shield className="w-4 h-4 text-indigo-600 shrink-0" />
              Privacy Shield / Stealth
            </div>
            <p className="text-[11px] text-slate-500 mt-1">Tunnel over 443 relay; hides IP</p>
          </button>

          <button
            type="button"
            aria-pressed={overrideSetting.value === 'trusted'}
            disabled={overrideSetting.isSaving}
            onClick={() => handleSetOverride('trusted')}
            className={`p-3.5 rounded-xl border text-left transition cursor-pointer disabled:opacity-60 ${
              overrideSetting.value === 'trusted'
                ? 'border-emerald-600 bg-emerald-50/40 ring-1 ring-emerald-600'
                : 'border-slate-200 bg-white hover:border-slate-300 hover:bg-slate-50'
            }`}
          >
            <div className="flex items-center gap-2 text-xs font-semibold text-emerald-900">
              <House className="w-4 h-4 text-emerald-600 shrink-0" />
              Force Trusted
            </div>
            <p className="text-[11px] text-slate-500 mt-1">Unrestricted transfer</p>
          </button>
        </div>
      </div>

      <div className="space-y-3 pt-3 border-t border-slate-100">
        <div className="text-xs font-semibold text-slate-800">Configured SSID Rules</div>
        {ssidRules.length > 0 && (
          <div className="border border-slate-200 rounded-lg overflow-hidden divide-y divide-slate-100">
            {ssidRules.map((rule) => (
              <div key={rule.ssid} className="p-3 flex items-center justify-between bg-white text-xs">
                <div className="flex items-center gap-2">
                  <Wifi className="w-3.5 h-3.5 text-fg-icon" />
                  <span className="font-mono font-medium text-slate-900">{rule.ssid}</span>
                </div>
                <div className="flex items-center gap-3">
                  <span
                    className={`px-2 py-0.5 rounded-full text-[10px] font-bold ${
                      rule.profile === 'campus'
                        ? 'bg-amber-50 text-amber-700 border border-amber-200'
                        : 'bg-emerald-50 text-emerald-700 border border-emerald-200'
                    }`}
                  >
                    {rule.profile === 'campus' ? 'Campus Stealth' : 'Trusted Network'}
                  </span>
                  <IconButton
                    label={`Delete rule for ${rule.ssid}`}
                    title="Delete rule"
                    onClick={() => handleDeleteRule(rule.ssid)}
                    className="text-fg-icon hover:text-red-600 rounded transition cursor-pointer"
                  >
                    <Trash className="w-3.5 h-3.5" />
                  </IconButton>
                </div>
              </div>
            ))}
          </div>
        )}

        <form onSubmit={handleAddRule} className="flex flex-wrap gap-2.5 pt-1">
          <FormField label="Wi-Fi SSID Name" visuallyHiddenLabel className="flex-1 min-w-[200px]">
            {(controlProps) => (
              <input
                {...controlProps}
                type="text"
                placeholder="Wi-Fi SSID name (e.g. eduroam, LibraryGuest)"
                value={newSsid}
                onChange={(e) => setNewSsid(e.target.value)}
                className="w-full bg-white border border-slate-200 rounded-lg px-3 py-2 text-xs text-slate-900 placeholder-slate-400 focus:border-blue-500 shadow-2xs"
              />
            )}
          </FormField>
          <FormField label="Network Profile for SSID Rule" visuallyHiddenLabel>
            {(controlProps) => (
              <select
                {...controlProps}
                value={newProfile}
                onChange={(e) => setNewProfile(e.target.value as 'campus' | 'trusted')}
                className="bg-white border border-slate-200 rounded-lg px-3 py-2 text-xs text-slate-800 focus:border-blue-500 shadow-2xs"
              >
                <option value="campus">Campus Stealth</option>
                <option value="trusted">Trusted Network</option>
              </select>
            )}
          </FormField>
          <button
            type="submit"
            disabled={isSavingRule || !newSsid.trim()}
            className="px-4 py-2 bg-blue-600 hover:bg-blue-700 disabled:opacity-50 text-white rounded-lg text-xs font-semibold flex items-center gap-1 shadow-2xs transition cursor-pointer shrink-0"
          >
            <Plus className="w-3.5 h-3.5" />
            <span>Add Rule</span>
          </button>
        </form>

        <StatusBanner
          urgency="assertive"
          visible={Boolean(ruleError)}
          keepMounted
          className="p-2.5 rounded-lg text-xs font-medium bg-red-50 text-red-700 border border-red-200"
        >
          {ruleError}
        </StatusBanner>
      </div>
    </div>
  );
};

export const SwarmIdentityCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const { nodeId, nodeTicket, nodeAddr, copiedId, copiedTicket, copyToClipboard } = data;

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-4">
      <div className="flex items-center gap-2.5 border-b border-slate-100 pb-3">
        <Radio className="w-5 h-5 text-indigo-600" />
        <div>
          <h3 className="text-sm font-bold text-slate-900">Your Swarm Identity</h3>
          <p className="text-xs text-slate-500">
            Share your Node ID or Ticket with classmates to form direct mesh sync paths.
          </p>
        </div>
      </div>

      <div className="space-y-3">
        <FormField label="Public Node ID" labelClassName="text-xs font-semibold text-slate-700">
          {(controlProps) => (
            <div className="flex gap-2 mt-1">
              <input
                {...controlProps}
                type="text"
                readOnly
                value={nodeId || 'Generating node identity...'}
                className="w-full text-xs font-mono bg-slate-50 border border-slate-200 rounded-lg px-3 py-2 text-slate-600 select-all"
              />
              <button
                type="button"
                onClick={() => copyToClipboard(nodeId, false)}
                disabled={!nodeId}
                className="px-3 py-2 bg-slate-100 hover:bg-slate-200 text-slate-700 rounded-lg text-xs font-semibold transition flex items-center gap-1.5 shrink-0 cursor-pointer"
              >
                {copiedId ? <Check className="w-3.5 h-3.5 text-emerald-600" /> : <Copy className="w-3.5 h-3.5" />}
                {copiedId ? 'Copied' : 'Copy'}
              </button>
            </div>
          )}
        </FormField>

        <FormField
          label="Complete Node Ticket (Recommended)"
          labelClassName="text-xs font-semibold text-slate-700"
          description="This ticket encodes your Node ID, direct IPs, and relay addresses. Friends can paste this directly to link."
          descriptionClassName="text-[11px] text-fg-muted mt-1"
        >
          {(controlProps) => (
            <div className="flex gap-2 mt-1">
              <input
                {...controlProps}
                type="text"
                readOnly
                value={nodeTicket || 'Generating ticket...'}
                className="w-full text-xs font-mono bg-slate-50 border border-slate-200 rounded-lg px-3 py-2 text-slate-600 select-all"
              />
              <button
                type="button"
                onClick={() => copyToClipboard(nodeTicket, true)}
                disabled={!nodeTicket}
                className="px-3 py-2 bg-indigo-50 hover:bg-indigo-100 text-indigo-700 border border-indigo-200 rounded-lg text-xs font-semibold transition flex items-center gap-1.5 shrink-0 cursor-pointer"
              >
                {copiedTicket ? <Check className="w-3.5 h-3.5 text-emerald-600" /> : <Copy className="w-3.5 h-3.5" />}
                {copiedTicket ? 'Copied Ticket' : 'Copy Ticket'}
              </button>
            </div>
          )}
        </FormField>
        {nodeAddr && (
          <p className="text-[10px] font-mono text-fg-muted truncate">Direct Socket Address: {nodeAddr}</p>
        )}
      </div>
    </div>
  );
};

export const SwarmRendezvousCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const { rendezvousTopic, triggeringDiscovery, discoveryMsg, handleTriggerDiscovery } = data;

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-4">
      <div className="flex items-center justify-between border-b border-slate-100 pb-3 flex-wrap gap-2">
        <div className="flex items-center gap-2.5">
          <Radio className="w-5 h-5 text-indigo-600" />
          <div>
            <h3 className="text-sm font-bold text-slate-900">Automated Swarm Rendezvous</h3>
            <p className="text-xs text-slate-500">
              Zero-config discovery over HTTPS (Port 443). Bypasses router client isolation and campus firewalls.
            </p>
          </div>
        </div>
        <button
          type="button"
          onClick={handleTriggerDiscovery}
          disabled={triggeringDiscovery}
          className="px-3 py-1.5 bg-indigo-50 hover:bg-indigo-100 text-indigo-700 border border-indigo-200 rounded-lg text-xs font-semibold flex items-center gap-1.5 transition-colors disabled:opacity-50 cursor-pointer"
        >
          <RefreshCw className={`w-3.5 h-3.5 ${triggeringDiscovery ? 'animate-spin' : ''}`} />
          <span>{triggeringDiscovery ? 'Broadcasting...' : 'Discover Peers Now'}</span>
        </button>
      </div>

      <div className="bg-indigo-50/60 rounded-lg p-3 text-xs space-y-2 border border-indigo-100">
        <div className="flex items-center justify-between flex-wrap gap-2">
          <span className="font-semibold text-indigo-950">Active Swarm Rendezvous Topic:</span>
          <code className="bg-white border border-indigo-200 px-2 py-0.5 rounded text-[11px] font-mono text-indigo-700 select-all">
            {rendezvousTopic || 'p2pstud-open-swarm'}
          </code>
        </div>
        <p className="text-[11px] text-indigo-900 leading-relaxed">
          Automated discovery runs continuously: every 15s when searching for peers, and automatically relaxes to every 60s once swarm peers are connected. Once connected, workspace files synchronize directly peer-to-peer or via the encrypted EU relay.
        </p>
        <StatusBanner
          urgency={discoveryMsg?.toLowerCase().includes('fail') ? 'assertive' : 'polite'}
          visible={Boolean(discoveryMsg)}
          keepMounted
          className={`mt-2 text-xs font-medium p-2 rounded border ${
            discoveryMsg?.toLowerCase().includes('fail') || discoveryMsg?.toLowerCase().includes('wait')
              ? 'text-amber-800 bg-amber-50 border-amber-200'
              : 'text-emerald-800 bg-emerald-50 border-emerald-200'
          }`}
        >
          {discoveryMsg}
        </StatusBanner>
      </div>
    </div>
  );
};

export const ConnectPeerCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const {
    peerInput,
    setPeerInput,
    peerRelayInput,
    setPeerRelayInput,
    connectStatus,
    connecting,
    handleConnectPeer,
  } = data;

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-4">
      <div className="flex items-center gap-2.5 border-b border-slate-100 pb-3">
        <UserPlus className="w-5 h-5 text-blue-600" />
        <div>
          <h3 className="text-sm font-bold text-slate-900">Connect Remote Peer / Anchor Node</h3>
          <p className="text-xs text-slate-500">
            Paste an anchor&apos;s or peer&apos;s Node Ticket or Node ID. Connected anchors are saved as your persistent bootstrap peer.
          </p>
        </div>
      </div>

      <form onSubmit={handleConnectPeer} className="space-y-3">
        <FormField label="Peer / Anchor Ticket or Node ID" labelClassName="text-xs font-semibold text-slate-700">
          {(controlProps) => (
            <input
              {...controlProps}
              type="text"
              placeholder="node... or 64-char hex Node ID (e.g. node_id@ip:port)"
              value={peerInput}
              onChange={(e) => setPeerInput(e.target.value)}
              className="w-full mt-1 text-xs font-mono bg-slate-50 border border-slate-200 rounded-lg px-3 py-2 focus:bg-white focus:border-blue-500 transition-all"
            />
          )}
        </FormField>

        <FormField
          label="Relay URL (Optional for raw Node ID)"
          labelClassName="text-xs font-semibold text-slate-700"
        >
          {(controlProps) => (
            <input
              {...controlProps}
              type="text"
              placeholder="Leave empty to use default relay"
              value={peerRelayInput}
              onChange={(e) => setPeerRelayInput(e.target.value)}
              className="w-full mt-1 text-xs font-mono bg-slate-50 border border-slate-200 rounded-lg px-3 py-2 focus:bg-white focus:border-blue-500 transition-all"
            />
          )}
        </FormField>

        <StatusBanner
          urgency={connectStatus?.isError ? 'assertive' : 'polite'}
          visible={Boolean(connectStatus)}
          keepMounted
          className={`p-3 rounded-lg text-xs font-medium ${
            connectStatus?.isError
              ? 'bg-red-50 text-red-700 border border-red-200'
              : 'bg-emerald-50 text-emerald-700 border border-emerald-200'
          }`}
        >
          {connectStatus?.msg}
        </StatusBanner>

        <button
          type="submit"
          disabled={connecting || !peerInput.trim()}
          className="px-4 py-2 bg-blue-600 hover:bg-blue-700 text-white rounded-lg text-xs font-semibold shadow-xs transition-colors disabled:opacity-50 flex items-center gap-1.5 cursor-pointer"
        >
          <Plus className="w-3.5 h-3.5" />
          {connecting ? 'Connecting...' : 'Add Peer / Anchor to Swarm'}
        </button>
      </form>
    </div>
  );
};

export const ActivePeersCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const { peers, loadNetworkInfo } = data;

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-4">
      <div className="flex items-center justify-between border-b border-slate-100 pb-3">
        <div className="flex items-center gap-2.5">
          <Network className="w-5 h-5 text-emerald-600" />
          <div>
            <h3 className="text-sm font-bold text-slate-900">Active Swarm Peers</h3>
            <p className="text-xs text-slate-500">
              Live peers contributing and syncing documents with your local node.
            </p>
          </div>
        </div>
        <IconButton
          label="Refresh Peers"
          title
          onClick={loadNetworkInfo}
          className="p-1.5 hover:bg-slate-100 rounded-lg text-slate-500 hover:text-slate-700 transition"
        >
          <RefreshCw className="w-4 h-4" />
        </IconButton>
      </div>

      {peers.length === 0 ? (
        <div className="text-center py-6 border border-dashed border-slate-200 rounded-lg">
          <Radio className="w-8 h-8 text-fg-icon mx-auto mb-2" />
          <p className="text-xs font-medium text-slate-500">No peers currently connected</p>
          <p className="text-[11px] text-fg-muted mt-0.5">
            Share your Node Ticket above or join the same Wi-Fi to auto-discover peers.
          </p>
        </div>
      ) : (
        <div className="divide-y divide-slate-100">
          {peers.map((p, idx) => (
            <div key={idx} className="py-2.5 flex items-center justify-between text-xs">
              <div>
                <span className="font-mono font-medium text-slate-900">
                  {p.node_id.slice(0, 16)}...{p.node_id.slice(-8)}
                </span>
                {p.relay_url && <p className="text-[10px] text-fg-muted truncate max-w-sm">{p.relay_url}</p>}
              </div>
              <div className="flex items-center gap-2">
                <span className="inline-flex items-center gap-1 px-2 py-0.5 bg-emerald-50 text-emerald-700 text-[10px] font-bold rounded-full">
                  <span className="w-1.5 h-1.5 rounded-full bg-emerald-500 animate-pulse" />
                  Connected
                </span>
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
};

export const NetworkSecretCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const {
    networkSecret,
    setNetworkSecret,
    workspaceName,
    setWorkspaceName,
    showSecret,
    setShowSecret,
    savingSecret,
    isWorkspaceBusy,
    hasActiveTransfer,
    workspaceGuardError,
    secretFeedback,
    handleSaveSecret,
    secretInputRef,
  } = data;

  const isPrivateSecret = networkSecret.trim().length > 0;

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-4">
      <div className="flex items-center gap-2.5 border-b border-slate-100 pb-3">
        <Key className="w-5 h-5 text-indigo-600" />
        <div>
          <h3 className="text-sm font-bold text-slate-900">P2P Network Passphrase / Swarm Secret</h3>
          <p className="text-xs text-slate-500">
            Isolates your peer swarm from public discovery. Only peers with the exact same secret passphrase can connect and sync files with you.
          </p>
        </div>
      </div>

      <StatusBanner
        urgency="polite"
        visible={Boolean(hasActiveTransfer || workspaceGuardError)}
        keepMounted
        className="p-2.5 rounded-lg text-xs font-medium bg-amber-50 text-amber-800 border border-amber-200"
      >
        {workspaceGuardError ||
          'Workspace switching is paused while an upload or archive import is in progress.'}
      </StatusBanner>

      <form onSubmit={handleSaveSecret} className="space-y-3">
        <PassphraseInput
          label="Network Secret Passphrase"
          labelClassName="text-xs font-semibold text-slate-700"
          description="Leave blank to use the default open network. Changing this secret isolates your workspace from other student groups."
          descriptionClassName="text-[11px] text-fg-muted mt-1"
          inputWrapperClassName="relative mt-1"
          inputRef={secretInputRef}
          visible={showSecret}
          onVisibleChange={setShowSecret}
          showLabel="Show passphrase"
          hideLabel="Hide passphrase"
          placeholder="Enter secret passphrase (e.g. course-group-2026)"
          value={networkSecret}
          onChange={setNetworkSecret}
          inputClassName="w-full text-xs font-mono bg-slate-50 border border-slate-200 rounded-lg pl-3 pr-12 py-2 focus:bg-white focus:border-indigo-500 transition-all"
        />

        <FormField
          label="Workspace Name (Optional)"
          labelClassName="text-xs font-semibold text-slate-700"
          description="Friendly local label for this private workspace (never shared over the network and must differ from your passphrase)."
          descriptionClassName="text-[11px] text-fg-muted mt-1"
        >
          {(controlProps) => (
            <input
              {...controlProps}
              type="text"
              maxLength={64}
              disabled={!isPrivateSecret || isWorkspaceBusy}
              placeholder={
                isPrivateSecret
                  ? 'e.g. Algorithms CS301, Thesis Team'
                  : 'Enter a secret passphrase above to assign a workspace name'
              }
              value={isPrivateSecret ? workspaceName : ''}
              onChange={(e) => setWorkspaceName(e.target.value)}
              className="w-full mt-1 text-xs bg-slate-50 border border-slate-200 rounded-lg px-3 py-2 focus:bg-white focus:border-indigo-500 transition-all disabled:opacity-50"
            />
          )}
        </FormField>

        <PublicSwarmSafetyNotice hasSecret={isPrivateSecret} theme="light" />

        <StatusBanner
          urgency={secretFeedback?.isError ? 'assertive' : 'polite'}
          visible={Boolean(secretFeedback)}
          keepMounted
          className={`p-2.5 rounded-lg text-xs font-medium ${
            secretFeedback?.isError
              ? 'bg-red-50 text-red-700 border border-red-200'
              : 'bg-emerald-50 text-emerald-800 border border-emerald-200'
          }`}
        >
          {secretFeedback?.msg}
        </StatusBanner>

        <button
          type="submit"
          disabled={isWorkspaceBusy}
          className="px-4 py-2 bg-indigo-600 hover:bg-indigo-700 text-white rounded-lg text-xs font-semibold shadow-xs transition-colors flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
        >
          <Lock className="w-3.5 h-3.5" />
          {savingSecret ? 'Saving Secret...' : 'Save Network Secret'}
        </button>
      </form>
    </div>
  );
};

export const SwarmRelayCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const { relayUrl, setRelayUrl, savingRelay, relayFeedback, handleSaveRelay, setPresetRelay } = data;

  return (
    <div id="swarm-relay" className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-4 scroll-mt-4">
      <div className="flex items-center gap-2.5 border-b border-slate-100 pb-3">
        <Server className="w-5 h-5 text-blue-600" />
        <div>
          <h3 className="text-sm font-bold text-slate-900">Encrypted Swarm Relay</h3>
          <p className="text-xs text-slate-500">
            High-speed encrypted fallback tunnel (TLS 443) for university firewalls. Uses the official Western Europe relay.
          </p>
        </div>
      </div>

      <div className="space-y-2">
        <div className="flex items-center gap-2">
          <span className="inline-flex items-center gap-1.5 px-3 py-1.5 bg-blue-50 text-blue-700 text-xs font-semibold rounded-lg border border-blue-200">
            🇪🇺 Western Europe (EU) Active: <code className="font-mono">https://euc1-1.relay.n0.iroh.link/</code>
          </span>
        </div>
        <p className="text-[11px] text-slate-500 leading-relaxed">
          🛡️ <strong>Relay Privacy & Terms of Service:</strong> Traffic is end-to-end encrypted (QUIC TLS 1.3). The relay operated by n0 serves strictly as a blind packet forwarder; relay operators cannot inspect or read your document contents. Used in compliance with official Iroh network acceptable use policies.
        </p>
      </div>

      <form onSubmit={handleSaveRelay} className="space-y-3">
        <FormField label="Relay Server URL" labelClassName="text-xs font-semibold text-slate-700">
          {(controlProps) => (
            <input
              {...controlProps}
              type="text"
              value={relayUrl}
              onChange={(e) => setRelayUrl(e.target.value)}
              placeholder="https://euc1-1.relay.n0.iroh.link/"
              className="w-full mt-1 text-xs font-mono bg-slate-50 border border-slate-200 rounded-lg px-3 py-2 focus:bg-white focus:border-blue-500 transition-all"
            />
          )}
        </FormField>

        <StatusBanner
          urgency={relayFeedback?.isError ? 'assertive' : 'polite'}
          visible={Boolean(relayFeedback)}
          keepMounted
          className={`p-2.5 rounded-lg text-xs font-medium ${
            relayFeedback?.isError
              ? 'bg-red-50 text-red-700 border border-red-200'
              : 'bg-emerald-50 text-emerald-800 border border-emerald-200'
          }`}
        >
          {relayFeedback?.msg}
        </StatusBanner>

        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={() => setPresetRelay('https://euc1-1.relay.n0.iroh.link/')}
            className="px-3 py-1.5 bg-slate-100 hover:bg-slate-200 text-slate-700 text-xs font-medium rounded-lg transition cursor-pointer"
          >
            Reset to Official EU Relay
          </button>
          <button
            type="submit"
            disabled={savingRelay || !relayUrl.trim()}
            className="px-4 py-1.5 bg-blue-600 hover:bg-blue-700 text-white rounded-lg text-xs font-semibold shadow-xs transition-colors disabled:opacity-50 flex items-center gap-1.5 cursor-pointer"
          >
            <Server className="w-3.5 h-3.5" />
            {savingRelay ? 'Saving...' : 'Save Relay Configuration'}
          </button>
        </div>
      </form>
    </div>
  );
};

export const WorkspacesCard: React.FC<{ data: NetworkSettingsData }> = ({ data }) => {
  const {
    databases,
    switchingDb,
    togglingSyncDb,
    renamingDb,
    isWorkspaceBusy,
    hasActiveTransfer,
    workspaceGuardError,
    workspaceFeedback,
    dialogHost,
    transferSource,
    setTransferSource,
    transferTarget,
    setTransferTarget,
    transferring,
    transferSummary,
    setTransferSummary,
    focusNetworkSecretInput,
    fetchDatabases,
    handleSwitchDatabase,
    handleToggleWorkspaceSync,
    handleRenameWorkspace,
    handleDeleteDatabase,
    handleClearActiveDatabase,
    handleExecuteTransfer,
  } = data;

  const [transferSelection, setTransferSelection] = useState<string>('');
  const [showTransferSecret, setShowTransferSecret] = useState<boolean>(false);
  const [editingSecret, setEditingSecret] = useState<string | null>(null);
  const [editingNameDraft, setEditingNameDraft] = useState<string>('');
  const [renameError, setRenameError] = useState<string | null>(null);

  const startRename = (secret: string, currentCustomName?: string | null) => {
    setEditingSecret(secret);
    setEditingNameDraft(currentCustomName ?? '');
    setRenameError(null);
  };

  const cancelRename = () => {
    setEditingSecret(null);
    setEditingNameDraft('');
    setRenameError(null);
  };

  const submitRename = async (e: React.FormEvent, secret: string) => {
    e.preventDefault();
    setRenameError(null);
    const result = await handleRenameWorkspace(secret, editingNameDraft);
    if (result.ok) {
      setEditingSecret(null);
      setEditingNameDraft('');
    } else {
      setRenameError(result.error || 'Failed to rename workspace.');
    }
  };

  const destinationOptions = useMemo(
    () => databases.filter((db) => db.network_secret !== transferSource),
    [databases, transferSource]
  );

  const sourceWorkspace = useMemo(
    () => databases.find((db) => db.network_secret === transferSource) ?? null,
    [databases, transferSource]
  );

  const hasPublicInDestinations = useMemo(
    () => destinationOptions.some((db) => db.network_secret === ''),
    [destinationOptions]
  );

  const showExplicitPublicOption =
    transferSource !== null && transferSource !== '' && !hasPublicInDestinations;

  useEffect(() => {
    if (editingSecret !== null && !databases.some((db) => db.network_secret === editingSecret)) {
      setEditingSecret(null);
      setEditingNameDraft('');
      setRenameError(null);
    }
  }, [databases, editingSecret]);

  // Reset transfer panel if the source database disappears, or clear stale known destination selection.
  useEffect(() => {
    if (transferSource !== null && !databases.some((db) => db.network_secret === transferSource)) {
      setTransferSource(null);
      setTransferTarget('');
      setTransferSelection('');
      setTransferSummary(null);
      setShowTransferSecret(false);
    }
  }, [databases, transferSource, setTransferSource, setTransferTarget, setTransferSummary]);

  useEffect(() => {
    if (
      transferSelection &&
      transferSelection !== '__manual__' &&
      transferSelection !== '__public__' &&
      !destinationOptions.some((dest) => dest.db_file === transferSelection)
    ) {
      setTransferSelection('');
      setTransferTarget('');
    }
  }, [destinationOptions, transferSelection, setTransferTarget]);

  const isTransferDisabled =
    transferring ||
    transferSelection === '' ||
    (transferSelection === '__manual__' && transferTarget.trim().length === 0);

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-4">
      <div className="flex items-center justify-between border-b border-slate-100 pb-3.5 gap-2">
        <div className="flex items-center gap-2.5">
          <DatabaseIcon className="w-5 h-5 text-purple-600 shrink-0" />
          <div>
            <h3 className="text-sm font-bold text-slate-900">Network Databases & Workspaces</h3>
            <p className="text-xs text-slate-500">
              Each P2P secret has its own isolated database. Enable background sync on multiple workspaces to sync them simultaneously, or transfer files you seed between workspaces.
            </p>
          </div>
        </div>
        <IconButton
          label="Refresh database list"
          title="Refresh workspaces"
          onClick={() => void fetchDatabases(true)}
          className="p-1.5 hover:bg-slate-100 rounded-lg text-slate-400 hover:text-slate-600 transition shrink-0"
        >
          <RefreshCw className="w-4 h-4" />
        </IconButton>
      </div>

      <StatusBanner
        urgency="polite"
        visible={Boolean(hasActiveTransfer || workspaceGuardError)}
        keepMounted
        className="p-2.5 rounded-lg text-xs font-medium bg-amber-50 text-amber-800 border border-amber-200"
      >
        {workspaceGuardError ||
          'Workspace switching is paused while an upload or archive import is in progress.'}
      </StatusBanner>

      <StatusBanner
        urgency={workspaceFeedback?.isError ? 'assertive' : 'polite'}
        visible={Boolean(workspaceFeedback)}
        keepMounted
        className={`p-2.5 rounded-lg text-xs font-medium ${
          workspaceFeedback?.isError
            ? 'bg-red-50 text-red-700 border border-red-200'
            : 'bg-emerald-50 text-emerald-800 border border-emerald-200'
        }`}
      >
        {workspaceFeedback?.msg}
      </StatusBanner>

      {databases.length === 0 ? (
        <div className="py-10 text-center max-w-md mx-auto">
          <div className="w-10 h-10 rounded-full bg-slate-100 text-slate-400 flex items-center justify-center mx-auto mb-3">
            <DatabaseIcon className="w-5 h-5" />
          </div>
          <div className="text-sm font-semibold text-slate-800">No isolated workspaces found</div>
          <p className="text-xs text-slate-500 mt-1 leading-relaxed">
            Network secrets automatically provision isolated peer-to-peer databases. Join or create a workspace with a shared network secret to see it listed here.
          </p>
          <div className="mt-4 flex flex-wrap items-center justify-center gap-2">
            <button
              type="button"
              onClick={focusNetworkSecretInput}
              className="inline-flex items-center gap-1.5 px-3.5 py-1.5 text-xs font-semibold text-white bg-indigo-600 hover:bg-indigo-700 rounded-lg transition cursor-pointer shadow-2xs"
            >
              <Key className="w-3.5 h-3.5" />
              Join or Create Workspace
            </button>
            <button
              type="button"
              onClick={() => void fetchDatabases(true)}
              className="inline-flex items-center gap-1.5 px-3.5 py-1.5 text-xs font-semibold text-slate-700 bg-white border border-slate-200 rounded-lg hover:bg-slate-50 transition cursor-pointer shadow-2xs"
            >
              <RefreshCw className="w-3.5 h-3.5" />
              Refresh
            </button>
          </div>
        </div>
      ) : (
        <div className="space-y-3">
          {databases.map((db) => {
            const safeLabel = getSafeWorkspaceLabel(db);
            const isPrivate = db.network_secret !== '';
            const isEditingThis = isPrivate && editingSecret === db.network_secret;
            const isSavingThisRename = renamingDb === db.network_secret;
            return (
              <div
                key={db.db_file || '__default__'}
                className={`p-4 rounded-xl border transition-all ${
                  db.is_active
                    ? 'border-indigo-300 bg-indigo-50/40 shadow-xs'
                    : 'border-slate-200 bg-white hover:border-slate-300'
                }`}
              >
                <div className="flex flex-wrap items-center justify-between gap-3">
                  <div className="min-w-0 flex-1">
                    {isEditingThis ? (
                      <form
                        onSubmit={(e) => submitRename(e, db.network_secret)}
                        className="space-y-1.5 max-w-md"
                      >
                        <div className="flex items-center gap-1.5">
                          <input
                            type="text"
                            aria-label="Workspace name"
                            maxLength={64}
                            autoFocus
                            disabled={isSavingThisRename}
                            value={editingNameDraft}
                            onChange={(e) => setEditingNameDraft(e.target.value)}
                            onKeyDown={(e) => {
                              if (e.key === 'Escape') {
                                e.preventDefault();
                                cancelRename();
                              }
                            }}
                            placeholder="Workspace name (leave blank to reset)"
                            className="flex-1 min-w-0 bg-white border border-indigo-300 rounded-lg px-2.5 py-1 text-xs text-slate-900 placeholder-slate-400 focus:border-indigo-500"
                          />
                          <button
                            type="submit"
                            disabled={isSavingThisRename}
                            className="px-2.5 py-1 text-xs bg-indigo-600 hover:bg-indigo-700 text-white rounded-lg font-medium transition cursor-pointer inline-flex items-center gap-1 disabled:opacity-50"
                          >
                            <Check className="w-3 h-3" />
                            Save
                          </button>
                          <button
                            type="button"
                            disabled={isSavingThisRename}
                            onClick={cancelRename}
                            className="px-2 py-1 text-xs bg-slate-100 hover:bg-slate-200 text-slate-700 rounded-lg font-medium transition cursor-pointer inline-flex items-center gap-1 disabled:opacity-50"
                          >
                            <X className="w-3 h-3" />
                            Cancel
                          </button>
                        </div>
                        {renameError && (
                          <p role="alert" className="text-[11px] font-medium text-red-600">
                            {renameError}
                          </p>
                        )}
                      </form>
                    ) : (
                      <div className="flex items-center gap-2 flex-wrap">
                        <span className="font-semibold text-xs text-slate-900">{safeLabel}</span>
                        {isPrivate && (
                          <button
                            type="button"
                            disabled={isWorkspaceBusy}
                            onClick={() => startRename(db.network_secret, db.custom_name)}
                            aria-label={`Rename ${safeLabel}`}
                            title="Assign or edit local workspace name"
                            className="inline-flex items-center gap-1 px-1.5 py-0.5 text-[11px] font-medium text-slate-500 hover:text-indigo-700 hover:bg-indigo-50 rounded-md transition cursor-pointer disabled:opacity-50"
                          >
                            <Pencil className="w-3 h-3" />
                            <span>Rename</span>
                          </button>
                        )}
                        {db.is_active && (
                          <span className="px-2 py-0.5 bg-indigo-100 text-indigo-700 text-[10px] font-bold rounded-full">
                            ACTIVE NETWORK
                          </span>
                        )}
                        {!db.is_active && db.sync_enabled && (
                          <span className="px-2 py-0.5 bg-emerald-100 text-emerald-700 text-[10px] font-bold rounded-full">
                            SYNCING
                          </span>
                        )}
                      </div>
                    )}
                    <p className="text-[11px] font-mono text-fg-muted mt-0.5">
                      File: {db.db_file} • {db.file_count} total file(s) •{' '}
                      <strong className="text-emerald-700">{db.seedable_file_count} seedable</strong>
                    </p>
                  </div>

                  <div className="flex flex-wrap items-center gap-2">
                    {!db.is_active && (
                      <button
                        type="button"
                        role="switch"
                        aria-checked={Boolean(db.sync_enabled)}
                        disabled={isWorkspaceBusy}
                        onClick={() =>
                          handleToggleWorkspaceSync(db.network_secret, !db.sync_enabled)
                        }
                        className={`px-2.5 py-1 text-xs rounded-lg font-medium transition cursor-pointer flex items-center gap-1 border disabled:opacity-60 ${
                          db.sync_enabled
                            ? 'bg-emerald-50 hover:bg-emerald-100 text-emerald-700 border-emerald-200'
                            : 'bg-slate-50 hover:bg-slate-100 text-slate-600 border-slate-200'
                        }`}
                        title={
                          db.sync_enabled
                            ? 'Syncing in background alongside active workspace (click to pause)'
                            : 'Enable simultaneous background P2P syncing for this workspace'
                        }
                      >
                        <RefreshCw
                          className={`w-3 h-3 ${
                            togglingSyncDb === db.network_secret
                              ? 'animate-spin motion-reduce:animate-none'
                              : ''
                          }`}
                        />
                        {db.sync_enabled ? 'Background Sync: On' : 'Background Sync: Off'}
                      </button>
                    )}
                    {!db.is_active && (
                      <button
                        type="button"
                        onClick={() => handleSwitchDatabase(db.network_secret)}
                        disabled={isWorkspaceBusy}
                        className="px-2.5 py-1 text-xs bg-indigo-600 hover:bg-indigo-700 text-white rounded-lg font-medium transition cursor-pointer disabled:opacity-50"
                      >
                        {switchingDb === db.network_secret ? 'Switching...' : 'Switch Network'}
                      </button>
                    )}
                    <button
                      type="button"
                      onClick={() => {
                        const candidates = databases.filter(
                          (candidate) => candidate.network_secret !== db.network_secret
                        );
                        const needsExplicitPublic =
                          db.network_secret !== '' &&
                          !candidates.some((candidate) => candidate.network_secret === '');
                        setTransferSource(db.network_secret);
                        setTransferTarget('');
                        setTransferSelection(
                          candidates.length > 0 || needsExplicitPublic ? '' : '__manual__'
                        );
                        setTransferSummary(null);
                        setShowTransferSecret(false);
                      }}
                      className="px-2.5 py-1 text-xs bg-slate-100 hover:bg-slate-200 text-slate-700 rounded-lg font-medium transition cursor-pointer flex items-center gap-1"
                      title="Transfer files from this network to another"
                    >
                      <ArrowRightLeft className="w-3 h-3" />
                      Transfer Files...
                    </button>
                    {db.is_active ? (
                      <button
                        type="button"
                        onClick={handleClearActiveDatabase}
                        className="px-2.5 py-1 text-xs bg-rose-50 hover:bg-rose-100 text-rose-700 border border-rose-200 rounded-lg font-medium transition cursor-pointer flex items-center gap-1"
                        title="Clear and reset all files in this active network"
                      >
                        <Trash className="w-3.5 h-3.5 text-rose-600" />
                        Clear Database
                      </button>
                    ) : (
                      <button
                        type="button"
                        onClick={() => handleDeleteDatabase(db.network_secret)}
                        className="px-2.5 py-1 text-xs bg-rose-50 hover:bg-rose-100 text-rose-700 border border-rose-200 rounded-lg font-medium transition cursor-pointer flex items-center gap-1"
                        title="Permanently delete this network database"
                      >
                        <Trash className="w-3.5 h-3.5 text-rose-600" />
                        Delete Database
                      </button>
                    )}
                  </div>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {transferSource !== null && (
        <div className="p-4 bg-slate-50 border border-slate-200 rounded-xl space-y-3">
          <div className="flex items-center justify-between">
            <span className="text-xs font-bold text-slate-900 flex items-center gap-1.5">
              <ArrowRightLeft className="w-4 h-4 text-indigo-600" />
              Transfer Seedable Files from:{' '}
              <code className="bg-white px-1.5 py-0.5 rounded border border-slate-200">
                {sourceWorkspace
                  ? getSafeWorkspaceLabel(sourceWorkspace)
                  : transferSource
                  ? 'Private Workspace'
                  : 'Default Network (Open Swarm)'}
              </code>
            </span>
            <button
              type="button"
              onClick={() => {
                setTransferSource(null);
                setTransferTarget('');
                setTransferSelection('');
                setShowTransferSecret(false);
              }}
              className="text-fg-muted hover:text-slate-600 text-xs cursor-pointer"
            >
              ✕ Cancel
            </button>
          </div>

          <p className="text-[11px] text-slate-600 leading-relaxed">
            ⚠️ <strong>Strict Seed Guarantee:</strong> Only files you have cached or pinned will be transferred, and your node will become their authoritative owner and seeder in the target network. Cloud-only files are skipped to avoid creating dead files on the swarm.
          </p>

          <FormField
            label="Destination Workspace"
            labelClassName="text-xs font-semibold text-slate-700"
            className="space-y-1.5"
          >
            {(controlProps) => (
              <select
                {...controlProps}
                value={transferSelection}
                onChange={(e) => {
                  const val = e.target.value;
                  setTransferSelection(val);
                  if (val === '__manual__' || val === '' || val === '__public__') {
                    setTransferTarget('');
                  } else {
                    const picked = destinationOptions.find((dest) => dest.db_file === val);
                    setTransferTarget(picked ? picked.network_secret : '');
                  }
                }}
                className="w-full text-xs bg-white border border-slate-200 rounded-lg px-3 py-2 focus:border-indigo-500"
              >
                {(destinationOptions.length > 0 || showExplicitPublicOption) && (
                  <option value="">Select a destination workspace...</option>
                )}
                {destinationOptions.map((dest) => (
                  <option key={dest.db_file} value={dest.db_file}>
                    {getSafeWorkspaceLabel(dest)} ({dest.network_secret ? 'Private' : 'Public'})
                  </option>
                ))}
                {showExplicitPublicOption && (
                  <option value="__public__">Default Network (Open Swarm) (Public)</option>
                )}
                <option value="__manual__">Enter a new passphrase...</option>
              </select>
            )}
          </FormField>

          {transferSelection === '__manual__' && (
            <FormField
              label="Destination Network Passphrase"
              labelClassName="text-xs font-semibold text-slate-700"
              className="space-y-1.5"
            >
              {(controlProps) => (
                <div className="relative">
                  <input
                    {...controlProps}
                    type={showTransferSecret ? 'text' : 'password'}
                    placeholder="Enter target network secret passphrase"
                    value={transferTarget}
                    onChange={(e) => setTransferTarget(e.target.value)}
                    className="w-full text-xs font-mono bg-white border border-slate-200 rounded-lg px-3 py-2 pr-16 focus:border-indigo-500"
                  />
                  <button
                    type="button"
                    onClick={() => setShowTransferSecret((v) => !v)}
                    className="target-min absolute right-2 top-1/2 -translate-y-1/2 px-1.5 text-[11px] text-slate-500 hover:text-slate-700 rounded cursor-pointer"
                  >
                    {showTransferSecret ? 'Hide' : 'Show'}
                  </button>
                </div>
              )}
            </FormField>
          )}

          <StatusBanner
            urgency="polite"
            visible={Boolean(transferSummary)}
            keepMounted
            className="p-3 bg-emerald-50 border border-emerald-200 rounded-lg text-xs space-y-1"
          >
            {transferSummary && (
              <>
                <div className="flex items-center gap-1 text-emerald-800 font-bold">
                  <CircleCheck className="w-4 h-4" />
                  Transfer Completed!
                </div>
                <p className="text-emerald-700">
                  Transferred <strong>{transferSummary.transferred_count}</strong> seedable file(s) (
                  {Math.round(transferSummary.total_bytes_transferred / (1024 * 1024))} MB).
                  {transferSummary.skipped_cloud_only_count > 0 && (
                    <span> Skipped {transferSummary.skipped_cloud_only_count} cloud-only un-cached file(s).</span>
                  )}
                </p>
              </>
            )}
          </StatusBanner>

          <button
            type="button"
            onClick={handleExecuteTransfer}
            disabled={isTransferDisabled}
            className="px-4 py-2 bg-indigo-600 hover:bg-indigo-700 text-white rounded-lg text-xs font-semibold shadow-xs transition flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
          >
            <ArrowRightLeft className="w-3.5 h-3.5" />
            {transferring ? 'Transferring Files...' : 'Execute Seedable File Transfer'}
          </button>
        </div>
      )}
      {dialogHost}
    </div>
  );
};

export function NetworkSettings() {
  const data = useNetworkSettingsData();

  return (
    <div className="max-w-3xl mx-auto space-y-4 pb-12">
      <WifiProfileCard data={data} />
      <NetworkProfilesCard data={data} />
      <SwarmIdentityCard data={data} />
      <SwarmRendezvousCard data={data} />
      <ConnectPeerCard data={data} />
      <ActivePeersCard data={data} />
      <NetworkSecretCard data={data} />
      <WorkspacesCard data={data} />
      <SwarmRelayCard data={data} />
    </div>
  );
}
