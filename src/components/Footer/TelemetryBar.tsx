import { Users, Database, Shield, Wifi, PackageOpen, Lock, Globe } from 'lucide-react';
import {
  StorageStats,
  NetworkProfileInfo,
  ImportProgress,
  NetworkDatabaseInfo,
  getSafeWorkspaceLabel,
} from '../../types';
import { formatGigabytes, formatSpeed } from '../../utils/formatters';

interface TelemetryBarProps {
  stats: StorageStats | null;
  networkProfile?: NetworkProfileInfo | null;
  importProgress?: ImportProgress | null;
  activeWorkspace?: NetworkDatabaseInfo | null;
  onOpenSettings?: () => void;
  onOpenNetworkSettings?: () => void;
  onOpenBandwidthSettings?: () => void;
  onOpenWorkspacesSettings?: () => void;
}

export const TelemetryBar: React.FC<TelemetryBarProps> = ({ 
  stats, 
  networkProfile,
  importProgress,
  activeWorkspace,
  onOpenSettings,
  onOpenNetworkSettings,
  onOpenBandwidthSettings,
  onOpenWorkspacesSettings,
}) => {
  const isConnected = stats ? stats.peer_count > 0 : false;
  const peerCount = stats?.peer_count ?? 0;

  const usedGb = stats ? formatGigabytes(stats.used_bytes) : '0.0';
  const quotaDisplay = stats
    ? stats.full_mirror
      ? 'Mirror'
      : `${formatGigabytes(stats.quota_bytes)} GB`
    : '5.0 GB';

  const upSpeed = formatSpeed(stats?.upload_bytes_per_sec ?? 0);
  const downSpeed = formatSpeed(stats?.download_bytes_per_sec ?? 0);

  const isCampus = networkProfile?.profile === 'campus';
  const ssidName = networkProfile?.ssid || 'Unknown SSID';

  return (
    <footer className="min-h-9 py-1.5 bg-gray-900 text-gray-300 text-xs px-4 flex flex-wrap items-center justify-between gap-x-3 gap-y-1.5 border-t border-gray-800">
      {/* Left: Peer Connection status & Network Profile Badge */}
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 min-w-0">
        <div className="flex items-center gap-1.5 font-medium">
          <span
            className={`w-2 h-2 rounded-full ${
              isConnected ? 'bg-emerald-400 animate-pulse motion-reduce:animate-none' : 'bg-gray-500'
            }`}
          />
          <span className={isConnected ? 'text-gray-200' : 'text-gray-400'}>
            {isConnected ? 'Swarm Connected' : 'Seeking Peers'}
          </span>
        </div>

        <div className="h-3 w-px bg-gray-700 hidden sm:block" />

        <div className="flex flex-wrap items-center gap-1.5 text-gray-400">
          <Users className="w-3.5 h-3.5" />
          <span>Peers: {peerCount}</span>
          <span
            className="text-[10px] bg-gray-800 text-emerald-300 px-1.5 py-0.5 rounded font-mono border border-emerald-900/50"
            title={`Application Build Version: v${stats?.current_version || '0.1.48'}`}
          >
            v{stats?.current_version || '0.1.48'}
          </span>
          {stats?.swarm_median_version && stats.swarm_median_version !== stats.current_version && (
            <span
              className="text-[10px] bg-gray-800 text-blue-300 px-1.5 py-0.5 rounded font-mono border border-blue-900/50"
              title={`Swarm Median Version: v${stats.swarm_median_version}`}
            >
              Swarm: v{stats.swarm_median_version}
            </span>
          )}
        </div>

        {/* Active Workspace Badge */}
        {activeWorkspace && (
          <>
            <div className="h-3 w-px bg-gray-700 hidden sm:block" />
            {(() => {
              const isPrivate = activeWorkspace.network_secret !== '';
              const modeLabel = isPrivate ? 'Private' : 'Public';
              const safeLabel = getSafeWorkspaceLabel(activeWorkspace);
              return (
                <button
                  type="button"
                  onClick={onOpenWorkspacesSettings}
                  className="target-min inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full bg-slate-800/90 hover:bg-slate-700/90 border border-slate-700 text-slate-200 text-[11px] font-medium transition-colors cursor-pointer select-none max-w-[260px]"
                  title={`Active workspace: ${safeLabel} (${isPrivate ? 'Private isolated swarm' : 'Public open swarm'}). Click to manage workspaces.`}
                >
                  {isPrivate ? (
                    <Lock className="w-3 h-3 text-indigo-400 shrink-0" aria-hidden="true" />
                  ) : (
                    <Globe className="w-3 h-3 text-amber-400 shrink-0" aria-hidden="true" />
                  )}
                  <span className="truncate">
                    Workspace: {safeLabel} ({modeLabel})
                  </span>
                </button>
              );
            })()}
          </>
        )}

        {/* Network Stealth / Campus Profile Badge */}
        {networkProfile && (
          <>
            <div className="h-3 w-px bg-gray-700 hidden sm:block" />
            <button
              type="button"
              onClick={onOpenNetworkSettings}
              className={`target-min gap-1.5 px-2 py-0.5 rounded text-[11px] font-medium transition-colors cursor-pointer select-none border ${
                isCampus
                  ? 'bg-amber-950/60 text-amber-300 border-amber-800/80 hover:bg-amber-900/60'
                  : 'bg-emerald-950/60 text-emerald-300 border-emerald-800/80 hover:bg-emerald-900/60'
              }`}
              title={`Network: ${ssidName} (${isCampus ? 'Campus Stealth Mode - Relay only' : 'Trusted Network - LAN mDNS active'}). Click to manage SSID rules.`}
            >
              {isCampus ? (
                <>
                  <Shield className="w-3 h-3 text-amber-400" />
                  <span>Campus Stealth ({ssidName})</span>
                  {networkProfile.lecture_throttle_active && (
                    <span className="text-[9px] bg-amber-500/30 text-amber-200 px-1 rounded">Lecture Hrs</span>
                  )}
                </>
              ) : (
                <>
                  <Wifi className="w-3 h-3 text-emerald-400" />
                  <span>Trusted ({ssidName})</span>
                </>
              )}
            </button>
          </>
        )}
      </div>

      {/* Center: Live dynamic network speeds & active importing badge */}
      <div className="flex flex-wrap items-center gap-2 sm:gap-4 font-mono text-xs min-w-0">
        <button
          type="button"
          onClick={onOpenBandwidthSettings}
          className="target-min gap-3 sm:gap-4 bg-gray-950/70 hover:bg-gray-800/80 px-2.5 py-1 rounded border border-gray-800/80 transition-colors cursor-pointer select-none"
          title="Live P2P Network Speeds. Click to configure Bandwidth & Battery Defense limits."
        >
          <div className="flex items-center gap-1.5 text-blue-400 font-medium">
            <span className="text-sm">↑</span>
            <span>{upSpeed}</span>
          </div>
          <div className="flex items-center gap-1.5 text-emerald-400 font-medium">
            <span className="text-sm">↓</span>
            <span>{downSpeed}</span>
          </div>
        </button>

        {importProgress && importProgress.status === 'importing' && (
          <div
            className="flex flex-wrap items-center gap-2 px-2.5 py-1 bg-indigo-950/90 border border-indigo-700/70 rounded text-indigo-300 text-[11px] animate-pulse motion-reduce:animate-none"
            title={`Importing: ${importProgress.archive_name} (${formatSpeed(importProgress.bytes_per_sec)})`}
          >
            <PackageOpen className="w-3.5 h-3.5 text-indigo-400 shrink-0" />
            <span className="font-semibold text-indigo-200">Importing:</span>
            <span className="truncate max-w-[120px]" title={importProgress.archive_name}>
              {importProgress.archive_name}
            </span>
            <span className="font-mono text-indigo-300">
              {formatSpeed(importProgress.bytes_per_sec)}
            </span>
          </div>
        )}
      </div>

      {/* Right: Cache footprint & settings shortcut */}
      <div className="flex items-center gap-3">
        <button
          type="button"
          onClick={onOpenSettings}
          className="target-min gap-1.5 px-1 text-gray-400 hover:text-gray-200 rounded transition-colors cursor-pointer select-none"
          title="Click to view host cache settings"
        >
          <Database className="w-3.5 h-3.5 text-blue-400" />
          <span>Cache: {usedGb} / {quotaDisplay}</span>
        </button>
      </div>
    </footer>
  );
};
