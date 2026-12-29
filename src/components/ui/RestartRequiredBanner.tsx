import React, { useEffect, useState } from 'react';
import { CircleCheck, RefreshCw, TriangleExclamationPoint } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { StatusBanner } from './StatusBanner';

export interface RestartRequiredBannerProps {
  /** Success message explaining what changed and why a restart is needed. */
  message: string;
  /** Optional custom button label; defaults to "Restart Now". */
  buttonLabel?: string;
  /** Optional extra className for the outer wrapper. */
  className?: string;
}

/**
 * Reusable post-change banner prompting the user to restart the app via the
 * unified `restart_app` Tauri command, with assertive fallback error copy if
 * automated restart fails.
 */
export const RestartRequiredBanner: React.FC<RestartRequiredBannerProps> = ({
  message,
  buttonLabel = 'Restart Now',
  className = '',
}) => {
  const [isRestarting, setIsRestarting] = useState<boolean>(false);
  const [restartError, setRestartError] = useState<string | null>(null);

  useEffect(() => {
    setRestartError(null);
    setIsRestarting(false);
  }, [message]);

  const handleRestartNow = async () => {
    setIsRestarting(true);
    setRestartError(null);
    try {
      await invoke('restart_app');
    } catch (err) {
      setIsRestarting(false);
      setRestartError(
        `Could not restart automatically (${String(err)}). Please close and reopen P2P Campus Workspace manually to apply your changes.`
      );
    }
  };

  return (
    <div className={`space-y-2 ${className}`.trim()}>
      <div className="p-3 rounded-lg bg-emerald-50 border border-emerald-200 text-emerald-800 flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-2 text-xs font-medium min-w-0 flex-1">
          <CircleCheck className="w-4 h-4 text-emerald-600 shrink-0" aria-hidden="true" />
          <StatusBanner urgency="polite" as="span">
            {message}
          </StatusBanner>
        </div>
        <button
          type="button"
          onClick={handleRestartNow}
          disabled={isRestarting}
          className="shrink-0 px-3.5 py-1.5 bg-emerald-600 hover:bg-emerald-700 disabled:opacity-50 text-white rounded-lg text-xs font-semibold flex items-center gap-1.5 shadow-2xs transition cursor-pointer"
        >
          <RefreshCw
            className={`w-3.5 h-3.5 ${isRestarting ? 'animate-spin' : ''}`}
            aria-hidden="true"
          />
          <span>{isRestarting ? 'Restarting...' : buttonLabel}</span>
        </button>
      </div>

      <StatusBanner
        urgency="assertive"
        visible={Boolean(restartError)}
        keepMounted
        className="p-2.5 rounded-lg text-xs font-medium bg-red-50 text-red-800 border border-red-200 flex items-start gap-2"
      >
        <TriangleExclamationPoint className="w-4 h-4 text-red-600 shrink-0 mt-0.5" aria-hidden="true" />
        <span>{restartError}</span>
      </StatusBanner>
    </div>
  );
};
