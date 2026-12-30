import { useEffect, useId, useState } from 'react';
import { Sparkles, SlidersVertical, BookOpen, X } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import type { AppSettings } from '../../types';
import { OnboardingSimple } from './OnboardingSimple';
import { OnboardingAdvanced } from './OnboardingAdvanced';
import { ModalDialog } from '../Modals/ModalDialog';
import { StatusBanner } from '../ui';
import { ACTIVE_TRANSFER_WORKSPACE_GUARD_MSG, joinOrSaveWorkspaceSecret } from '../../utils/workspaceController';

interface OnboardingWizardProps {
  isOpen?: boolean;
  hasActiveTransfer?: boolean;
  onComplete: () => void;
  onCancel?: () => void;
}

export function OnboardingWizard({
  isOpen = true,
  hasActiveTransfer = false,
  onComplete,
  onCancel,
}: OnboardingWizardProps) {
  const [mode, setMode] = useState<'select' | 'simple' | 'advanced'>('select');
  const [saveError, setSaveError] = useState<string | null>(null);
  const [initialPassphrase, setInitialPassphrase] = useState<string>('');
  const [existingSettings, setExistingSettings] = useState<AppSettings | null>(null);
  const titleId = useId();
  const dismissible = Boolean(onCancel);

  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const appSettings = await invoke<AppSettings>('get_app_settings');
        if (!cancelled && appSettings) {
          setExistingSettings(appSettings);
          if (typeof appSettings.network_secret === 'string') {
            setInitialPassphrase(appSettings.network_secret.trim());
          }
        }
      } catch {
        // Ignore load failure and fall back to defaults
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  const finishWizard = async (settings: {
    passphrase?: string;
    workspaceName?: string;
    passphraseExplicitlyCleared?: boolean;
    cacheQuotaBytes?: number;
    fullMirror?: boolean;
    relayUrl?: string;
    campusModeDefault?: boolean;
    bandwidthCap?: string;
    pauseOnBattery?: boolean;
    warnMetered?: boolean;
  }) => {
    try {
      const trimmedPassphrase = settings.passphrase?.trim() ?? '';
      const effectiveNetworkSecret =
        trimmedPassphrase !== ''
          ? trimmedPassphrase
          : settings.passphraseExplicitlyCleared
            ? ''
            : initialPassphrase;

      const secretChanged = effectiveNetworkSecret !== initialPassphrase;
      const hasWorkspaceNameChange = Boolean(settings.workspaceName?.trim());
      if (hasActiveTransfer && (secretChanged || hasWorkspaceNameChange)) {
        setSaveError(ACTIVE_TRANSFER_WORKSPACE_GUARD_MSG);
        return;
      }

      if (secretChanged || hasWorkspaceNameChange) {
        const res = await joinOrSaveWorkspaceSecret({
          secret: effectiveNetworkSecret,
          name: effectiveNetworkSecret ? settings.workspaceName : undefined,
          hasActiveTransfer,
        });
        if (!res.ok) {
          setSaveError(`Could not save settings: ${res.error || 'Unknown error'}`);
          return;
        }
      }

      if (settings.fullMirror !== undefined) {
        await invoke('set_full_mirror', { enabled: Boolean(settings.fullMirror) });
      }

      if (settings.cacheQuotaBytes !== undefined && !settings.fullMirror) {
        await invoke('set_cache_limit', { bytes: settings.cacheQuotaBytes, fullMirror: false });
      }

      if (settings.campusModeDefault !== undefined) {
        await invoke('set_network_profile_override', {
          profile: settings.campusModeDefault ? 'campus' : 'auto',
        });
      }

      if (settings.bandwidthCap) {
        await invoke('set_bandwidth_cap', { cap: settings.bandwidthCap });
      }

      const effectiveBatteryMode =
        settings.pauseOnBattery !== undefined
          ? settings.pauseOnBattery === false
            ? 'normal'
            : 'pause'
          : existingSettings?.battery_mode || 'pause';

      if (settings.pauseOnBattery !== undefined) {
        await invoke('set_battery_mode', { mode: effectiveBatteryMode });
      }

      if (settings.warnMetered !== undefined) {
        await invoke('set_warn_metered', { warn: settings.warnMetered });
      }

      setSaveError(null);
      // Persist all current app settings in one go (switches network DB first, validates relay URL)
      await invoke('update_app_settings', {
        settings: {
          relay_url:
            settings.relayUrl ||
            existingSettings?.relay_url ||
            'https://euc1-1.relay.n0.iroh.link/',
          cache_limit_bytes:
            settings.cacheQuotaBytes ??
            existingSettings?.cache_limit_bytes ??
            5368709120,
          full_mirror:
            settings.fullMirror !== undefined
              ? Boolean(settings.fullMirror)
              : Boolean(existingSettings?.full_mirror),
          network_secret: effectiveNetworkSecret,
          onboarding_complete: 'true',
          bandwidth_cap:
            settings.bandwidthCap || existingSettings?.bandwidth_cap || '512kb',
          battery_mode: effectiveBatteryMode,
          warn_metered:
            settings.warnMetered !== undefined
              ? settings.warnMetered
              : existingSettings?.warn_metered !== undefined
                ? existingSettings.warn_metered
                : true,
        },
      });
      onComplete();
    } catch (err) {
      console.error('Failed to save onboarding settings:', err);
      setSaveError(`Could not save settings: ${String(err)}`);
    }
  };

  return (
    <ModalDialog
      isOpen={isOpen}
      onClose={onCancel}
      titleId={titleId}
      dismissible={dismissible}
      className="max-w-lg"
      backdropClassName="backdrop:bg-slate-950/95 backdrop:backdrop-blur-md"
    >
      <div className="relative w-full bg-slate-900 border border-slate-800 rounded-2xl shadow-2xl p-6 space-y-6">
        {onCancel && (
          <button
            type="button"
            onClick={onCancel}
            aria-label="Close onboarding wizard"
            className="absolute top-4 right-4 p-1.5 rounded-lg text-slate-400 hover:text-slate-200 hover:bg-slate-800 transition-colors cursor-pointer"
          >
            <X className="w-4 h-4" aria-hidden="true" />
          </button>
        )}
        {mode !== 'select' && (
          <h1 id={titleId} className="sr-only">
            {mode === 'simple' ? 'Quick Setup' : 'Custom / Advanced Setup'}
          </h1>
        )}
        <StatusBanner
          urgency="assertive"
          visible={Boolean(saveError)}
          keepMounted
          className="p-3 rounded-lg bg-red-950/60 border border-red-800 text-xs text-red-200"
        >
          {saveError}
        </StatusBanner>
        {mode === 'select' && (
          <div className="space-y-6 text-center">
            <div className="w-14 h-14 bg-blue-600/10 text-blue-400 rounded-2xl flex items-center justify-center mx-auto border border-blue-500/20 shadow-inner">
              <BookOpen className="w-7 h-7" aria-hidden="true" />
            </div>

            <div className="space-y-2">
              <h1 id={titleId} className="text-xl font-bold text-slate-100 tracking-tight">
                Welcome to P2P Campus Workspace
              </h1>
              <p className="text-xs text-slate-400 max-w-md mx-auto leading-relaxed">
                Cooperative "Host-to-Play" academic file sharing. Dedicate a small portion of disk space to cache and seed course materials across university networks.
              </p>
            </div>

            <div className="grid grid-cols-1 md:grid-cols-2 gap-4 pt-2">
              <button
                type="button"
                onClick={() => setMode('simple')}
                className="bg-slate-800/80 hover:bg-slate-800 border border-slate-700/80 hover:border-blue-500/50 rounded-xl p-4 text-left space-y-2 transition group"
              >
                <div className="w-8 h-8 rounded-lg bg-blue-500/10 text-blue-400 flex items-center justify-center group-hover:bg-blue-500/20 transition">
                  <Sparkles className="w-4 h-4" aria-hidden="true" />
                </div>
                <div>
                  <h3 className="text-xs font-semibold text-slate-100 group-hover:text-blue-300 transition">
                    Quick Setup (Recommended)
                  </h3>
                  <p className="text-[11px] text-slate-400 mt-1 leading-normal">
                    Enter your class passphrase and confirm storage size in 2 simple steps.
                  </p>
                </div>
              </button>

              <button
                type="button"
                onClick={() => setMode('advanced')}
                className="bg-slate-800/80 hover:bg-slate-800 border border-slate-700/80 hover:border-indigo-500/50 rounded-xl p-4 text-left space-y-2 transition group"
              >
                <div className="w-8 h-8 rounded-lg bg-indigo-500/10 text-indigo-400 flex items-center justify-center group-hover:bg-indigo-500/20 transition">
                  <SlidersVertical className="w-4 h-4" aria-hidden="true" />
                </div>
                <div>
                  <h3 className="text-xs font-semibold text-slate-100 group-hover:text-indigo-300 transition">
                    Custom / Advanced Setup
                  </h3>
                  <p className="text-[11px] text-slate-400 mt-1 leading-normal">
                    Fine-tune Eduroam stealth profiles, custom relay URLs, and bandwidth limits.
                  </p>
                </div>
              </button>
            </div>
          </div>
        )}

        {mode === 'simple' && (
          <OnboardingSimple
            initialPassphrase={initialPassphrase}
            onFinish={(res) => finishWizard({
              passphrase: res.passphrase,
              workspaceName: res.workspaceName,
              passphraseExplicitlyCleared: res.passphraseExplicitlyCleared,
              cacheQuotaBytes: res.cacheQuotaBytes,
              fullMirror: res.fullMirror,
            })}
            onBackToModeSelect={() => setMode('select')}
          />
        )}

        {mode === 'advanced' && (
          <OnboardingAdvanced
            initialPassphrase={initialPassphrase}
            onFinish={(res) => finishWizard({
              passphrase: res.passphrase,
              workspaceName: res.workspaceName,
              passphraseExplicitlyCleared: res.passphraseExplicitlyCleared,
              cacheQuotaBytes: res.cacheQuotaBytes,
              fullMirror: res.fullMirror,
              campusModeDefault: res.campusModeDefault,
              relayUrl: res.relayUrl,
              bandwidthCap: res.bandwidthCap,
              pauseOnBattery: res.pauseOnBattery,
              warnMetered: res.warnMetered,
            })}
            onBackToModeSelect={() => setMode('select')}
          />
        )}
      </div>
    </ModalDialog>
  );
}

