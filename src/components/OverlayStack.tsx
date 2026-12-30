import React from 'react';
import { Sparkles, RefreshCw, X } from 'lucide-react';
import { UploadItem, UpdateInfo, UpdateDownloadProgress } from '../types';
import type { ToastItem, ToastPauseReason, ToastVariant } from '../hooks/useToastQueue';
import { IconButton, ProgressBar, StatusBanner } from './ui';
import { UploadQueueDrawer } from './Explorer/UploadQueueDrawer';

interface OverlayStackProps {
  visibleToasts: ToastItem[];
  queuedToastCount: number;
  onDismissToast: (id: string) => void;
  onPauseToast: (id: string, reason: ToastPauseReason) => void;
  onResumeToast: (id: string, reason: ToastPauseReason) => void;
  availableUpdate: UpdateInfo | null;
  downloadProgress: UpdateDownloadProgress | null;
  isUpdatingNow: boolean;
  onUpdateAndRestartNow: () => void;
  onApplyUpdateOnRestart: () => void;
  onDismissUpdateToast: () => void;
  uploadQueue: UploadItem[];
  onDismissUpload: (id: string) => void;
  onRetryUpload?: (id: string) => void;
  onClearUploadQueue: () => void;
  /** Shifts overlay stack upward so it never obscures the docked Explorer batch actions bar. */
  bottomOffsetForBatchBar?: boolean;
}

const TOAST_VARIANT_STYLES: Record<
  ToastVariant,
  { container: string; closeBtn: string }
> = {
  info: {
    container: 'bg-blue-600 text-white border border-blue-500/40',
    closeBtn: 'text-blue-100 hover:text-white focus-visible:ring-white',
  },
  success: {
    container: 'bg-emerald-700 text-white border border-emerald-600/40',
    closeBtn: 'text-emerald-100 hover:text-white focus-visible:ring-white',
  },
  warning: {
    container: 'bg-amber-600 text-white border border-amber-500/40',
    closeBtn: 'text-amber-100 hover:text-white focus-visible:ring-white',
  },
  error: {
    container: 'bg-rose-700 text-white border border-rose-600/40',
    closeBtn: 'text-rose-100 hover:text-white focus-visible:ring-white',
  },
};

export const OverlayStack: React.FC<OverlayStackProps> = ({
  visibleToasts,
  queuedToastCount,
  onDismissToast,
  onPauseToast,
  onResumeToast,
  availableUpdate,
  downloadProgress,
  isUpdatingNow,
  onUpdateAndRestartNow,
  onApplyUpdateOnRestart,
  onDismissUpdateToast,
  uploadQueue,
  onDismissUpload,
  onRetryUpload,
  onClearUploadQueue,
  bottomOffsetForBatchBar = false,
}) => {
  const hasVisibleContent =
    visibleToasts.length > 0 || Boolean(availableUpdate) || uploadQueue.length > 0;

  return (
    <div
      data-testid="overlay-stack"
      className={`fixed ${
        bottomOffsetForBatchBar ? 'bottom-24 md:bottom-16 z-30' : 'bottom-12 md:bottom-4 z-40'
      } right-4 sm:right-6 md:absolute flex flex-col items-end gap-3 w-80 sm:w-96 max-w-[calc(100vw-2rem)] pointer-events-none ${
        hasVisibleContent ? '' : 'sr-only'
      }`}
    >
      {/* 1. Transient Toast Stack (up to 2 visible, FIFO queued) */}
      {visibleToasts.length > 0 && (
        <div
          data-testid="toast-stack"
          className="w-full flex flex-col gap-2 pointer-events-auto"
        >
          {visibleToasts.map((toast) => {
            const styles = TOAST_VARIANT_STYLES[toast.variant];
            return (
              <StatusBanner
                key={toast.id}
                urgency={toast.urgency}
                onMouseEnter={() => onPauseToast(toast.id, 'hover')}
                onMouseLeave={() => onResumeToast(toast.id, 'hover')}
                onFocus={() => onPauseToast(toast.id, 'focus')}
                onBlur={(e) => {
                  if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                    onResumeToast(toast.id, 'focus');
                  }
                }}
                className={`w-full px-3.5 py-2.5 rounded-lg shadow-lg flex items-start justify-between gap-2 text-xs font-medium transition-all ${styles.container}`}
              >
                <span className="min-w-0 flex-1 whitespace-pre-line break-words leading-snug">
                  {toast.message}
                </span>
                <IconButton
                  label="Dismiss notification"
                  title="Dismiss"
                  onClick={() => onDismissToast(toast.id)}
                  className={`shrink-0 rounded transition-colors select-none focus-visible:outline-none focus-visible:ring-2 ${styles.closeBtn}`}
                >
                  <X className="w-4 h-4" aria-hidden="true" />
                </IconButton>
              </StatusBanner>
            );
          })}
          {queuedToastCount > 0 && (
            <div className="self-end px-2 py-0.5 rounded-full bg-slate-900/80 text-white text-[10px] font-medium shadow">
              +{queuedToastCount} more {queuedToastCount === 1 ? 'notification' : 'notifications'} queued
            </div>
          )}
        </div>
      )}

      {/* 2. Non-intrusive Update Available Card (R23.3) */}
      <StatusBanner
        urgency="polite"
        atomic={false}
        visible={Boolean(availableUpdate)}
        keepMounted
        className="w-full pointer-events-auto bg-slate-900 text-white p-3.5 rounded-xl shadow-2xl border border-slate-700 animate-in fade-in slide-in-from-bottom-4"
      >
        {availableUpdate && (
          <div className="flex items-start gap-3">
            <Sparkles className="w-5 h-5 text-blue-400 shrink-0 mt-0.5" aria-hidden="true" />
            <div className="flex-1 min-w-0">
              <div className="font-semibold text-xs text-white">
                Update Available: v{availableUpdate.version}
              </div>
              <p className="text-[11px] text-slate-300 mt-1 line-clamp-2">
                {availableUpdate.notes}
              </p>
              {downloadProgress && (
                <div className="mt-2.5 p-2 bg-slate-800/80 rounded-lg space-y-1">
                  <div className="flex justify-between text-[10px] text-blue-300 font-mono">
                    <span>
                      Downloading: {(downloadProgress.downloaded_bytes / (1024 * 1024)).toFixed(1)}
                      {downloadProgress.total_bytes > 0
                        ? ` / ${(downloadProgress.total_bytes / (1024 * 1024)).toFixed(1)}`
                        : ''}{' '}
                      MB
                    </span>
                    <span>{downloadProgress.percentage.toFixed(0)}%</span>
                  </div>
                  <ProgressBar
                    value={downloadProgress.percentage}
                    label={`Update download progress for v${availableUpdate.version}`}
                    className="w-full bg-slate-700 rounded-full h-1.5 overflow-hidden"
                    indicatorClassName="bg-blue-400 h-1.5 rounded-full transition-all duration-150"
                  />
                </div>
              )}
              <div className="flex flex-wrap items-center gap-2 mt-3">
                <button
                  type="button"
                  onClick={onUpdateAndRestartNow}
                  disabled={isUpdatingNow}
                  className="px-3 py-1 bg-blue-600 hover:bg-blue-500 text-white rounded text-xs font-semibold cursor-pointer shadow-xs disabled:opacity-50 flex items-center gap-1.5"
                >
                  {isUpdatingNow && (
                    <RefreshCw className="w-3.5 h-3.5 animate-spin motion-reduce:animate-none" />
                  )}
                  <span>
                    {isUpdatingNow ? 'Downloading & Restarting...' : 'Update & Restart Now'}
                  </span>
                </button>
                <button
                  type="button"
                  onClick={onApplyUpdateOnRestart}
                  disabled={isUpdatingNow}
                  className="px-2.5 py-1 bg-slate-800 hover:bg-slate-700 text-slate-200 border border-slate-600 rounded text-xs font-medium cursor-pointer disabled:opacity-50"
                >
                  On Next Restart
                </button>
                <button
                  type="button"
                  onClick={onDismissUpdateToast}
                  disabled={isUpdatingNow}
                  className="px-2 py-1 text-slate-400 hover:text-white text-xs cursor-pointer disabled:opacity-50"
                >
                  Later
                </button>
              </div>
            </div>
            <IconButton
              label="Dismiss update notification"
              title="Dismiss"
              onClick={onDismissUpdateToast}
              className="text-slate-400 hover:text-white rounded cursor-pointer"
            >
              <X className="w-4 h-4" aria-hidden="true" />
            </IconButton>
          </div>
        )}
      </StatusBanner>

      {/* 3. Upload Queue Drawer */}
      {uploadQueue.length > 0 && (
        <div className="w-full pointer-events-auto">
          <UploadQueueDrawer
            embedded
            queue={uploadQueue}
            onDismiss={onDismissUpload}
            onRetry={onRetryUpload}
            onClearAll={onClearUploadQueue}
          />
        </div>
      )}
    </div>
  );
};
