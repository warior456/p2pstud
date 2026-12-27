import React, { useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  Gauge,
  BatteryCharging,
  Wifi,
  ArrowUpRight,
  ArrowDownLeft,
  Shield,
  Leaf,
  Power,
} from 'lucide-react';
import { AppSettings, BatteryMode, StorageStats } from '../../types';
import { formatSpeed } from '../../utils/formatters';
import { FormField, FieldsetGroup } from '../ui';
import { useAutoSaveSetting } from '../../hooks/useAutoSaveSetting';
import { SaveStatusPill, combineSaveStatuses } from './SaveStatusPill';

export interface BandwidthSettingsProps {
  stats?: StorageStats | null;
  onStatsUpdated?: () => void;
}

export type TelemetryBadgeState = 'live' | 'seeking' | 'offline';

export function getTelemetryBadgeState(stats?: StorageStats | null): TelemetryBadgeState {
  const isOnline = Boolean(stats?.is_online);
  if (!isOnline) return 'offline';
  const hasActiveConnectivity = (stats?.peer_count ?? 0) > 0 || Boolean(stats?.relay_connected);
  return hasActiveConnectivity ? 'live' : 'seeking';
}

export const LiveBandwidthCard: React.FC<{ stats?: StorageStats | null }> = ({ stats }) => {
  const badgeState = getTelemetryBadgeState(stats);

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-slate-100 pb-3">
        <div className="flex items-center gap-2.5">
          <Gauge className="w-5 h-5 text-indigo-600" />
          <div>
            <h3 className="text-sm font-bold text-slate-900">Live Swarm Bandwidth</h3>
            <p className="text-xs text-slate-500">Real-time peer-to-peer upload and download throughput.</p>
          </div>
        </div>
        {badgeState === 'live' && (
          <span className="text-[11px] font-medium text-status-success bg-emerald-50 border border-emerald-200 px-2.5 py-1 rounded-full flex items-center gap-1.5">
            <span className="w-2 h-2 rounded-full bg-emerald-500 animate-pulse" aria-hidden="true" />
            Live Monitoring
          </span>
        )}
        {badgeState === 'seeking' && (
          <span className="text-[11px] font-medium text-amber-800 bg-amber-50 border border-amber-200 px-2.5 py-1 rounded-full flex items-center gap-1.5">
            <span className="w-2 h-2 rounded-full bg-amber-500" aria-hidden="true" />
            Seeking Peers
          </span>
        )}
        {badgeState === 'offline' && (
          <span className="text-[11px] font-medium text-slate-600 bg-slate-100 border border-slate-200 px-2.5 py-1 rounded-full flex items-center gap-1.5">
            <span className="w-2 h-2 rounded-full bg-slate-400" aria-hidden="true" />
            Offline
          </span>
        )}
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
        <div className="p-4 bg-slate-50 border border-slate-200 rounded-xl space-y-1">
          <div className="flex items-center justify-between text-xs font-semibold text-slate-500">
            <span className="flex items-center gap-1.5">
              <ArrowUpRight className="w-4 h-4 text-emerald-600" />
              Upload / Seeding Rate
            </span>
          </div>
          <div className="text-xl font-bold font-mono text-slate-900">
            {formatSpeed(stats?.upload_bytes_per_sec, 2)}
          </div>
          <p className="text-[10px] text-fg-subtle">Serving course chunks to peers</p>
        </div>

        <div className="p-4 bg-slate-50 border border-slate-200 rounded-xl space-y-1">
          <div className="flex items-center justify-between text-xs font-semibold text-slate-500">
            <span className="flex items-center gap-1.5">
              <ArrowDownLeft className="w-4 h-4 text-blue-600" />
              Download / Fetch Rate
            </span>
          </div>
          <div className="text-xl font-bold font-mono text-slate-900">
            {formatSpeed(stats?.download_bytes_per_sec, 2)}
          </div>
          <p className="text-[10px] text-fg-subtle">Receiving course documents</p>
        </div>
      </div>
    </div>
  );
};

export const BandwidthControlsCard: React.FC = () => {
  const bandwidthCap = useAutoSaveSetting<string>({
    initialValue: '512kb',
    onSave: async (cap) => {
      await invoke('set_bandwidth_cap', { cap });
    },
    formatError: (err) => `Failed to save bandwidth limit: ${String(err)}`,
  });

  const batteryMode = useAutoSaveSetting<BatteryMode>({
    initialValue: 'pause',
    onSave: async (mode) => {
      await invoke('set_battery_mode', { mode });
    },
    formatError: (err) => `Failed to save battery mode: ${String(err)}`,
  });

  const warnMetered = useAutoSaveSetting<boolean>({
    initialValue: true,
    onSave: async (warn) => {
      await invoke('set_warn_metered', { warn });
    },
    formatError: (err) => `Failed to save metered warning: ${String(err)}`,
  });

  useEffect(() => {
    let active = true;
    invoke<AppSettings>('get_app_settings')
      .then((settings) => {
        if (!active) return;
        if (settings?.bandwidth_cap) bandwidthCap.syncValue(settings.bandwidth_cap);
        if (settings?.battery_mode) batteryMode.syncValue(settings.battery_mode);
        if (settings?.warn_metered !== undefined) warnMetered.syncValue(settings.warn_metered);
      })
      .catch((err) => console.warn('Failed to load bandwidth settings:', err));
    return () => {
      active = false;
    };
  }, [bandwidthCap.syncValue, batteryMode.syncValue, warnMetered.syncValue]);

  const cardStatus = combineSaveStatuses([bandwidthCap, batteryMode, warnMetered]);

  return (
    <div className="bg-white p-5 sm:p-6 rounded-xl border border-slate-200 shadow-xs space-y-5">
      <div className="flex flex-wrap items-start justify-between gap-2 border-b border-slate-100 pb-3">
        <div className="flex items-center gap-2.5">
          <Shield className="w-5 h-5 text-indigo-600 shrink-0" />
          <div>
            <h3 className="text-sm font-bold text-slate-900">Bandwidth & Battery Defense Controls</h3>
            <p className="text-xs text-slate-500">
              Protect your laptop&apos;s battery life, throttle background uploads, and avoid cellular hotspot data consumption.
            </p>
          </div>
        </div>
        <SaveStatusPill status={cardStatus.status} error={cardStatus.error} />
      </div>

      <div className="space-y-5">
        <FormField
          label="Background Seeding Speed Limit"
          labelIcon={<Gauge className="w-4 h-4 text-indigo-500" />}
          labelClassName="text-xs font-bold text-slate-800 flex items-center gap-1.5"
          description="Caps unpinned cache replication and chunk seeding so it never saturates university Wi-Fi (Eduroam) or home connections."
          descriptionPosition="above"
          className="space-y-1.5"
        >
          {(controlProps) => (
            <select
              {...controlProps}
              value={bandwidthCap.value}
              disabled={bandwidthCap.isSaving}
              onChange={(e) => bandwidthCap.setValue(e.target.value)}
              className="w-full text-xs bg-slate-50 border border-slate-200 rounded-lg px-3 py-2.5 text-slate-800 font-medium focus:bg-white focus:border-indigo-500 transition-all cursor-pointer disabled:opacity-60"
            >
              <option value="128kb">128 KB/s — Ultra-stealth / strict lecture hall mode</option>
              <option value="512kb">512 KB/s — Recommended for university campus networks</option>
              <option value="1mb">1.0 MB/s — Balanced residential broadband / library</option>
              <option value="2mb">2.0 MB/s — High-speed broadband / dorm Wi-Fi</option>
              <option value="unlimited">Unlimited — Uncapped high-speed LAN synchronization</option>
            </select>
          )}
        </FormField>

        <div className="space-y-3 pt-3 border-t border-slate-100">
          <FieldsetGroup
            legend="Battery Behaviour"
            legendIcon={<BatteryCharging className="w-4 h-4 text-amber-500" />}
            description="Choose what P2PStud may do while your laptop is unplugged. Manual downloads always work."
            className="space-y-1.5"
          >
            <div className="grid gap-2">
              {(
                [
                  {
                    value: 'pause' as BatteryMode,
                    icon: Power,
                    title: 'Pause background seeding',
                    desc: 'Stops all background seeding and cache auto-fill on battery. Lowest power usage; manual downloads still work on demand.',
                  },
                  {
                    value: 'eco' as BatteryMode,
                    icon: Leaf,
                    title: 'Eco — protect only scarce files',
                    desc: 'Keeps rare single-seed course files alive, but limits replication to one file at a time, at most once every 90 seconds, capped at 128 KB/s.',
                  },
                  {
                    value: 'normal' as BatteryMode,
                    icon: BatteryCharging,
                    title: 'Full background activity',
                    desc: 'Seeds and replicates normally even on battery. Fastest swarm contribution, but uses more power.',
                  },
                ] as const
              ).map((option) => {
                const Icon = option.icon;
                const active = batteryMode.value === option.value;
                return (
                  <label
                    key={option.value}
                    className={`flex items-start gap-3 p-3 rounded-xl border transition cursor-pointer select-none ${
                      active
                        ? 'bg-indigo-50 border-indigo-300 ring-1 ring-indigo-200'
                        : 'bg-slate-50 hover:bg-slate-100/80 border-slate-200'
                    }`}
                  >
                    <input
                      type="radio"
                      name="battery_mode"
                      value={option.value}
                      checked={active}
                      disabled={batteryMode.isSaving}
                      onChange={() => batteryMode.setValue(option.value)}
                      className="mt-0.5 border-slate-300 text-indigo-600 cursor-pointer"
                    />
                    <div className="space-y-0.5">
                      <span className="text-xs font-bold text-slate-900 flex items-center gap-1.5">
                        <Icon className={`w-4 h-4 ${active ? 'text-indigo-600' : 'text-fg-icon'}`} aria-hidden="true" />
                        {option.title}
                      </span>
                      <p className="text-[11px] text-slate-500 leading-relaxed">{option.desc}</p>
                    </div>
                  </label>
                );
              })}
            </div>
          </FieldsetGroup>

          <label className="flex items-start gap-3 p-3 bg-slate-50 hover:bg-slate-100/80 rounded-xl border border-slate-200 transition cursor-pointer select-none">
            <input
              type="checkbox"
              checked={warnMetered.value}
              disabled={warnMetered.isSaving}
              onChange={(e) => warnMetered.setValue(e.target.checked)}
              className="mt-0.5 rounded border-slate-300 text-indigo-600 cursor-pointer"
            />
            <div className="space-y-0.5">
              <span className="text-xs font-bold text-slate-900 flex items-center gap-1.5">
                <Wifi className="w-4 h-4 text-blue-500" />
                Warn on Mobile Hotspots & Metered Connections
              </span>
              <p className="text-[11px] text-slate-500 leading-relaxed">
                Pauses background seeding and multi-gigabyte cache replication when tethered to mobile hotspot data or a metered Wi-Fi network.
              </p>
            </div>
          </label>
        </div>
      </div>
    </div>
  );
};

export const BandwidthSettings: React.FC<BandwidthSettingsProps> = ({ stats }) => {
  return (
    <div className="max-w-3xl mx-auto space-y-4">
      <LiveBandwidthCard stats={stats} />
      <BandwidthControlsCard />
    </div>
  );
};
