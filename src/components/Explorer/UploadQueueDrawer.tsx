import React, { useId, useState } from 'react';
import { CloudUpload, CircleCheck, CircleExclamationPoint, LoaderCircle, X } from 'lucide-react';
import { UploadItem, isActiveUploadStage } from '../../types';
import { formatBytes } from '../../utils/formatters';
import { DisclosureHeader } from '../ui/DisclosureHeader';
import { IconButton, ProgressBar, StatusBanner } from '../ui';
import { useDialog } from '../Modals/DialogProvider';

interface UploadQueueDrawerProps {
  queue: UploadItem[];
  onDismiss: (id: string) => void;
  onRetry?: (id: string) => void;
  onClearAll: () => void;
  /** When true, renders in normal flow inside OverlayStack instead of fixed bottom-right positioning. */
  embedded?: boolean;
}

const getStageLabel = (item: UploadItem): string => {
  switch (item.status) {
    case 'preparing':
      return 'Preparing file';
    case 'uploading':
      return 'Uploading to swarm';
    case 'completed':
      return 'Uploaded';
    case 'error':
      return item.error || 'Upload failed';
  }
};

export const UploadQueueDrawer: React.FC<UploadQueueDrawerProps> = ({
  queue,
  onDismiss,
  onRetry,
  onClearAll,
  embedded = false,
}) => {
  const [isCollapsed, setIsCollapsed] = useState(false);
  const drawerBodyId = useId();
  const { confirm, dialogHost } = useDialog();

  if (queue.length === 0) return null;

  const activeCount = queue.filter((item) => isActiveUploadStage(item.status)).length;
  const errorCount = queue.filter((item) => item.status === 'error').length;
  const completedCount = queue.filter((item) => item.status === 'completed').length;

  const handleDismissItem = async (item: UploadItem) => {
    if (isActiveUploadStage(item.status)) {
      const accepted = await confirm({
        title: 'Dismiss Active Upload?',
        message: `"${item.name}" is still uploading in the background. Dismissing it only hides its progress entry from the queue.\n\nHide this active upload?`,
        confirmLabel: 'Hide Upload',
        cancelLabel: 'Keep Visible',
        variant: 'warning',
      });
      if (!accepted) return;
    }
    onDismiss(item.id);
  };

  const handleClearAll = async () => {
    if (activeCount > 0) {
      const accepted = await confirm({
        title: 'Dismiss Upload Queue?',
        message: `${activeCount} upload(s) are still in progress. Finished and failed entries can be cleared, while active transfers remain running in the background.\n\nClear finished entries and hide active transfers?`,
        confirmLabel: 'Dismiss Queue',
        cancelLabel: 'Keep Visible',
        variant: 'warning',
      });
      if (!accepted) return;
    }
    onClearAll();
  };

  const headerTitle =
    activeCount > 0 && errorCount > 0
      ? `Uploading ${activeCount} ${activeCount === 1 ? 'file' : 'files'} · ${errorCount} failed`
      : activeCount > 0
      ? `Uploading ${activeCount} ${activeCount === 1 ? 'file' : 'files'}...`
      : errorCount > 0
      ? completedCount > 0
        ? `${completedCount} uploaded · ${errorCount} failed`
        : `${errorCount} ${errorCount === 1 ? 'upload' : 'uploads'} failed`
      : `${completedCount} ${completedCount === 1 ? 'upload' : 'uploads'} completed`;

  const headerSubtitle =
    activeCount > 0
      ? 'Broadcasting directly to campus swarm'
      : errorCount > 0
      ? completedCount > 0
        ? 'Some uploads failed — retry or dismiss below'
        : 'Review error details to retry or dismiss'
      : 'All files ready in shared workspace';

  return (
    <StatusBanner
      urgency="polite"
      atomic={false}
      className={`${
        embedded
          ? 'w-full'
          : 'fixed bottom-10 right-6 z-50 w-96 max-w-[calc(100vw-2rem)]'
      } bg-white rounded-xl shadow-2xl border border-gray-200 overflow-hidden transition-all duration-200 animate-in slide-in-from-bottom-4`}
    >
      {/* Drawer Header */}
      <DisclosureHeader
        isExpanded={!isCollapsed}
        controlsId={drawerBodyId}
        onToggle={() => setIsCollapsed((prev) => !prev)}
        toggleTitle={isCollapsed ? 'Expand upload queue' : 'Collapse upload queue'}
        actions={
          <IconButton
            label="Dismiss all uploads"
            title="Dismiss all"
            onClick={() => void handleClearAll()}
            className="p-1 text-gray-400 hover:text-white rounded hover:bg-gray-800 transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400 focus-visible:ring-offset-1 focus-visible:ring-offset-gray-900"
          >
            <X className="w-4 h-4" />
          </IconButton>
        }
      >
        <span className="relative shrink-0">
          <CloudUpload className="w-5 h-5 text-blue-400" />
          {activeCount > 0 && (
            <span className="absolute -top-1 -right-1 flex h-2.5 w-2.5">
              <span className="animate-ping motion-reduce:animate-none absolute inline-flex h-full w-full rounded-full bg-blue-400 opacity-75"></span>
              <span className="relative inline-flex rounded-full h-2.5 w-2.5 bg-blue-500"></span>
            </span>
          )}
        </span>
        <span className="min-w-0 block">
          <span className="block text-xs font-semibold truncate">{headerTitle}</span>
          <span className="block text-[10px] text-gray-400 truncate">
            {headerSubtitle}
          </span>
        </span>
      </DisclosureHeader>

      {/* Drawer Body */}
      {!isCollapsed && (
        <div
          id={drawerBodyId}
          className="max-h-72 overflow-y-auto space-y-2 bg-gray-50/60 p-2.5"
        >
          {queue.map((item) => {
            const isActive = isActiveUploadStage(item.status);
            const isError = item.status === 'error';
            const stageLabel = getStageLabel(item);

            return (
              <div
                key={item.id}
                className={`p-3 bg-white rounded-lg shadow-xs border flex flex-col gap-1.5 transition-all ${
                  isError ? 'border-red-200/90' : 'border-gray-200/90'
                }`}
              >
                <div className="flex items-center justify-between gap-2">
                  <div className="flex items-center gap-2 min-w-0">
                    {isActive ? (
                      <LoaderCircle className="w-4 h-4 text-blue-600 animate-spin motion-reduce:animate-none shrink-0" />
                    ) : item.status === 'completed' ? (
                      <CircleCheck className="w-4 h-4 text-emerald-600 shrink-0" />
                    ) : (
                      <CircleExclamationPoint className="w-4 h-4 text-red-500 shrink-0" />
                    )}
                    <span className="text-xs font-semibold text-gray-800 truncate" title={item.name}>
                      {item.name}
                    </span>
                  </div>

                  <div className="flex items-center gap-2 shrink-0">
                    <span className="text-[11px] text-fg-muted font-mono">
                      {formatBytes(item.size_bytes)}
                    </span>
                    {!isError && (
                      <IconButton
                        label={`Dismiss ${item.name}`}
                        title="Dismiss"
                        onClick={() => void handleDismissItem(item)}
                        className="text-fg-icon hover:text-gray-600 rounded transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                      >
                        <X className="w-3.5 h-3.5" />
                      </IconButton>
                    )}
                  </div>
                </div>

                {/* Progress bar */}
                <ProgressBar
                  indeterminate={isActive}
                  value={isActive ? undefined : isError ? 0 : 100}
                  valueText={stageLabel}
                  label={`Upload progress for ${item.name}`}
                  fillWidthPercent={isActive ? undefined : 100}
                  className={`w-full h-1.5 rounded-full overflow-hidden ${
                    item.status === 'completed'
                      ? 'bg-emerald-100'
                      : isError
                      ? 'bg-red-100'
                      : 'bg-blue-100'
                  }`}
                  indicatorClassName={`h-full rounded-full ${
                    item.status === 'completed'
                      ? 'bg-emerald-500 transition-all duration-300'
                      : isError
                      ? 'bg-red-500 transition-all duration-300'
                      : 'bg-blue-600'
                  }`}
                />

                {/* Status footer message */}
                {isError ? (
                  <div className="flex items-start justify-between gap-2 pt-0.5">
                    <p
                      title={stageLabel}
                      className="text-[11px] text-red-600 font-medium leading-snug break-words whitespace-normal min-w-0 flex-1"
                    >
                      {stageLabel}
                    </p>
                    <div className="flex items-center gap-1 shrink-0 pt-0.5">
                      {onRetry && (
                        <button
                          type="button"
                          onClick={() => onRetry(item.id)}
                          aria-label={`Retry ${item.name}`}
                          title={`Retry ${item.name}`}
                          className="px-2 py-0.5 rounded border border-slate-300 hover:bg-slate-50 text-[11px] font-medium text-slate-700 transition-colors cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                        >
                          Retry
                        </button>
                      )}
                      <IconButton
                        label={`Dismiss ${item.name}`}
                        title="Dismiss"
                        onClick={() => onDismiss(item.id)}
                        className="p-0.5 text-fg-icon hover:text-gray-600 hover:bg-slate-100 rounded transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                      >
                        <X className="w-3.5 h-3.5" />
                      </IconButton>
                    </div>
                  </div>
                ) : (
                  <div className="flex items-center justify-between text-[11px]">
                    <span
                      className={
                        item.status === 'completed'
                          ? 'text-emerald-600 font-medium'
                          : 'text-fg-muted'
                      }
                    >
                      {stageLabel}
                    </span>
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
      {dialogHost}
    </StatusBanner>
  );
};

