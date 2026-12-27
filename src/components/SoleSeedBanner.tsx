import React from 'react';
import { Zap, X } from 'lucide-react';
import { SoleSeedFile } from '../types';
import { useSoleSeedFiles } from '../hooks/useSoleSeedFiles';
import { StatusBanner } from './ui';

interface SoleSeedBannerProps {
  onShowSoleSeeds?: () => void;
  /** Optional controlled sole-seed files list (when managed by BannerRail). */
  soleSeedFiles?: SoleSeedFile[];
  /** Optional controlled dismiss handler (when managed by BannerRail). */
  onDismiss?: () => void;
  /** Optional trailing actions (e.g. BannerRail overflow switcher pill). */
  extraActions?: React.ReactNode;
}

export function SoleSeedBanner({
  onShowSoleSeeds,
  soleSeedFiles: controlledFiles,
  onDismiss,
  extraActions,
}: SoleSeedBannerProps) {
  const isControlled = controlledFiles !== undefined;
  const internal = useSoleSeedFiles(!isControlled);
  const soleSeedFiles = isControlled ? controlledFiles : internal.soleSeedFiles;
  const isDismissed = isControlled ? false : internal.isDismissed;
  const handleDismiss = onDismiss ?? internal.dismiss;

  if (isDismissed || soleSeedFiles.length === 0) {
    return null;
  }

  const count = soleSeedFiles.length;

  return (
    <StatusBanner
      urgency="polite"
      className="bg-amber-50 border-b border-amber-200 px-4 py-2 flex flex-wrap items-center justify-between gap-2 text-xs text-amber-900 shadow-2xs"
    >
      <div className="flex items-center gap-2 min-w-0">
        <Zap className="w-4 h-4 text-amber-600 shrink-0" aria-hidden="true" />
        <span className="font-semibold text-amber-900">
          ⚡ You are the only online copy of {count} course {count === 1 ? 'file' : 'files'}. Keep the app running to protect them.
        </span>
      </div>
      <div className="flex items-center gap-2 shrink-0">
        {onShowSoleSeeds && (
          <button
            type="button"
            onClick={onShowSoleSeeds}
            className="px-2.5 py-1 bg-amber-100 hover:bg-amber-200 text-amber-900 border border-amber-300 rounded font-medium text-xs transition cursor-pointer select-none"
          >
            Show Files
          </button>
        )}
        {extraActions}
        <button
          type="button"
          onClick={handleDismiss}
          className="p-1 hover:bg-amber-200/70 text-amber-800 rounded transition cursor-pointer select-none"
          title="Dismiss alert for this session"
          aria-label="Dismiss sole-seed alert"
        >
          <X className="w-4 h-4" aria-hidden="true" />
        </button>
      </div>
    </StatusBanner>
  );
}
