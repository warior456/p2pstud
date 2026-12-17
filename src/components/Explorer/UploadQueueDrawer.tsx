import React, { useId, useState } from 'react';
import { UploadCloud, CheckCircle2, AlertCircle, Loader2, X } from 'lucide-react';
import { UploadItem } from '../../types';
import { formatBytes } from '../../utils/formatters';
import { DisclosureHeader } from '../ui/DisclosureHeader';
import { IconButton, ProgressBar, StatusBanner } from '../ui';

interface UploadQueueDrawerProps {
  queue: UploadItem[];
  onDismiss: (id: string) => void;
  onClearAll: () => void;
}

export const UploadQueueDrawer: React.FC<UploadQueueDrawerProps> = ({
  queue,
  onDismiss,
  onClearAll,
}) => {
  const [isCollapsed, setIsCollapsed] = useState(false);
  const drawerBodyId = useId();

  if (queue.length === 0) return null;

  const activeCount = queue.filter((item) => item.status === 'reading' || item.status === 'uploading').length;
  const errorCount = queue.filter((item) => item.status === 'error').length;
  const completedCount = queue.filter((item) => item.status === 'completed').length;

  return (
    <StatusBanner
      urgency="polite"
      atomic={false}
      className="fixed bottom-10 right-6 z-50 w-96 max-w-[calc(100vw-2rem)] bg-white rounded-xl shadow-2xl border border-gray-200 overflow-hidden transition-all duration-200 animate-in slide-in-from-bottom-4"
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
            onClick={onClearAll}
            className="p-1 text-gray-400 hover:text-white rounded hover:bg-gray-800 transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400 focus-visible:ring-offset-1 focus-visible:ring-offset-gray-900"
          >
            <X className="w-4 h-4" />
          </IconButton>
        }
      >
        <span className="relative shrink-0">
          <UploadCloud className="w-5 h-5 text-blue-400" />
          {activeCount > 0 && (
            <span className="absolute -top-1 -right-1 flex h-2.5 w-2.5">
              <span className="animate-ping motion-reduce:animate-none absolute inline-flex h-full w-full rounded-full bg-blue-400 opacity-75"></span>
              <span className="relative inline-flex rounded-full h-2.5 w-2.5 bg-blue-500"></span>
            </span>
          )}
        </span>
        <span className="min-w-0 block">
          <span className="block text-xs font-semibold truncate">
            {activeCount > 0
              ? `Uploading ${activeCount} ${activeCount === 1 ? 'file' : 'files'}...`
              : errorCount > 0
              ? `Upload completed with ${errorCount} errors`
              : `${completedCount} ${completedCount === 1 ? 'upload' : 'uploads'} completed`}
          </span>
          <span className="block text-[10px] text-gray-400 truncate">
            {activeCount > 0 ? 'Broadcasting directly to campus swarm' : 'All files ready in shared workspace'}
          </span>
        </span>
      </DisclosureHeader>

      {/* Drawer Body */}
      {!isCollapsed && (
        <div
          id={drawerBodyId}
          className="max-h-64 overflow-y-auto divide-y divide-gray-100 bg-gray-50/60 p-2"
        >
          {queue.map((item) => (
            <div
              key={item.id}
              className="p-2.5 bg-white rounded-lg shadow-xs mb-1.5 border border-gray-100 flex flex-col gap-1.5 transition-all"
            >
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2 overflow-hidden">
                  {item.status === 'reading' || item.status === 'uploading' ? (
                    <Loader2 className="w-4 h-4 text-blue-600 animate-spin shrink-0" />
                  ) : item.status === 'completed' ? (
                    <CheckCircle2 className="w-4 h-4 text-emerald-600 shrink-0" />
                  ) : (
                    <AlertCircle className="w-4 h-4 text-red-500 shrink-0" />
                  )}
                  <span className="text-xs font-medium text-gray-800 truncate" title={item.name}>
                    {item.name}
                  </span>
                </div>

                <div className="flex items-center gap-2 shrink-0">
                  <span className="text-[10px] text-fg-muted font-mono">
                    {formatBytes(item.size_bytes)}
                  </span>
                  <IconButton
                    label={`Dismiss ${item.name}`}
                    title="Dismiss"
                    onClick={() => onDismiss(item.id)}
                    className="text-fg-icon hover:text-gray-600 rounded transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                  >
                    <X className="w-3.5 h-3.5" />
                  </IconButton>
                </div>
              </div>

              {/* Progress bar */}
              <ProgressBar
                value={item.status === 'completed' ? 100 : item.progress}
                label={`Upload progress for ${item.name}`}
                fillWidthPercent={item.status === 'error' || item.status === 'completed' ? 100 : undefined}
                className="w-full bg-gray-100 h-1.5 rounded-full overflow-hidden"
                indicatorClassName={`h-full transition-all duration-300 ${
                  item.status === 'completed'
                    ? 'bg-emerald-500 w-full'
                    : item.status === 'error'
                    ? 'bg-red-500 w-full'
                    : 'bg-blue-600'
                }`}
              />

              {/* Status footer message */}
              <div className="flex items-center justify-between text-[10px]">
                <span
                  className={
                    item.status === 'completed'
                      ? 'text-emerald-600 font-medium'
                      : item.status === 'error'
                      ? 'text-red-500 font-medium truncate max-w-[200px]'
                      : 'text-fg-muted'
                  }
                >
                  {item.status === 'reading'
                    ? 'Reading file into memory...'
                    : item.status === 'uploading'
                    ? 'Importing into Iroh & syncing swarm...'
                    : item.status === 'completed'
                    ? 'Uploaded successfully'
                    : item.error || 'Upload failed'}
                </span>
                <span className="text-fg-muted font-mono">{item.progress}%</span>
              </div>
            </div>
          ))}
        </div>
      )}
    </StatusBanner>
  );
};

