import React from 'react';
import { CircleExclamationPoint, LoaderCircle } from 'lucide-react';
import { StatusBanner } from '../ui';
import type { AutoSaveStatus } from '../../hooks/useAutoSaveSetting';

export interface SaveStatusPillProps {
  status: AutoSaveStatus;
  error?: string | null;
  savingLabel?: string;
  savedLabel?: string;
}

/**
 * Shared inline save status indicator built on StatusBanner.
 * Keeps the live region mounted so screen readers reliably announce transitions
 * between Saving, Saved, and Error states.
 */
export const SaveStatusPill: React.FC<SaveStatusPillProps> = ({
  status,
  error,
  savingLabel = 'Saving...',
  savedLabel = 'Saved',
}) => {
  const visible = status !== 'idle';
  const isError = status === 'error';

  const pillClasses = isError
    ? 'inline-flex items-center gap-1.5 px-2.5 py-0.5 text-[11px] font-medium text-red-700 bg-red-50 border border-red-200 rounded-full'
    : status === 'saved'
      ? 'inline-flex items-center gap-1.5 px-2 py-0.5 text-[11px] font-medium text-emerald-700 bg-emerald-50 border border-emerald-200 rounded-full'
      : 'inline-flex items-center gap-1.5 px-2 py-0.5 text-[11px] font-medium text-blue-700 bg-blue-50 border border-blue-200 rounded-full';

  return (
    <StatusBanner
      as="span"
      urgency={isError ? 'assertive' : 'polite'}
      visible={visible}
      keepMounted
      className={pillClasses}
    >
      {status === 'saving' && (
        <>
          <LoaderCircle className="w-3 h-3 animate-spin shrink-0" aria-hidden="true" />
          <span>{savingLabel}</span>
        </>
      )}
      {status === 'saved' && (
        <>
          <span className="w-1.5 h-1.5 rounded-full bg-emerald-500 shrink-0" aria-hidden="true" />
          <span>{savedLabel}</span>
        </>
      )}
      {status === 'error' && (
        <>
          <CircleExclamationPoint className="w-3 h-3 text-red-600 shrink-0" aria-hidden="true" />
          <span>{error || 'Failed to save setting'}</span>
        </>
      )}
    </StatusBanner>
  );
};

/**
 * Merges multiple AutoSaveStatus states within a single setting card into one
 * card-level indicator (error > saving > saved > idle).
 */
export function combineSaveStatuses(
  items: Array<{ status: AutoSaveStatus; error: string | null }>
): { status: AutoSaveStatus; error: string | null } {
  const errItem = items.find((i) => i.status === 'error');
  if (errItem) {
    return { status: 'error', error: errItem.error };
  }
  if (items.some((i) => i.status === 'saving')) {
    return { status: 'saving', error: null };
  }
  if (items.some((i) => i.status === 'saved')) {
    return { status: 'saved', error: null };
  }
  return { status: 'idle', error: null };
}
