import React from 'react';
import { FileText, ExternalLink, Download, ShieldCheck } from 'lucide-react';
import type { FileEntry } from '../../types';
import { formatBytes } from '../../utils/formatters';

export interface OfficeDocumentPreviewProps {
  file: FileEntry;
  onOpenExternal: () => void;
  onSaveAs: () => void;
  onClose: () => void;
}

export const OfficeDocumentPreview: React.FC<OfficeDocumentPreviewProps> = ({
  file,
  onOpenExternal,
  onSaveAs,
  onClose,
}) => {
  return (
    <div className="flex flex-col h-full bg-slate-50">
      <div className="flex items-center justify-between px-4 py-2 border-b border-gray-200 bg-white">
        <h2 className="text-sm font-semibold text-gray-800 truncate">{file.name}</h2>
        <button
          type="button"
          onClick={onClose}
          className="px-3 py-1 text-xs bg-gray-200 hover:bg-gray-300 rounded font-medium cursor-pointer"
        >
          Close
        </button>
      </div>

      <div className="flex-1 flex items-center justify-center p-6">
        <div className="max-w-md w-full bg-white border border-slate-200 rounded-2xl shadow-sm p-6 text-center space-y-4">
          <div className="w-14 h-14 rounded-2xl bg-indigo-50 text-indigo-600 border border-indigo-200 flex items-center justify-center mx-auto">
            <FileText className="w-7 h-7" aria-hidden="true" />
          </div>

          <div className="space-y-1">
            <h3 className="text-sm font-bold text-slate-900 break-words">{file.name}</h3>
            <p className="text-xs text-slate-500">
              Office document · {formatBytes(file.size_bytes)}
            </p>
          </div>

          <div className="p-3 rounded-lg bg-emerald-50/70 border border-emerald-200 text-left flex items-start gap-2 text-[11px] text-emerald-900">
            <ShieldCheck className="w-4 h-4 text-emerald-600 shrink-0 mt-0.5" aria-hidden="true" />
            <span>
              Opens safely in your system Office app with Windows Mark-of-the-Web (Protected View) and binary masquerade verification applied automatically.
            </span>
          </div>

          <div className="flex flex-wrap items-center justify-center gap-2.5 pt-1">
            <button
              type="button"
              onClick={onOpenExternal}
              className="px-4 py-2 bg-indigo-600 hover:bg-indigo-700 text-white rounded-lg text-xs font-semibold inline-flex items-center gap-1.5 shadow-xs cursor-pointer"
            >
              <ExternalLink className="w-3.5 h-3.5" />
              Open with System App
            </button>
            <button
              type="button"
              onClick={onSaveAs}
              className="px-3.5 py-2 bg-slate-100 hover:bg-slate-200 text-slate-700 rounded-lg text-xs font-semibold inline-flex items-center gap-1.5 cursor-pointer"
            >
              <Download className="w-3.5 h-3.5" />
              Save As...
            </button>
          </div>
        </div>
      </div>
    </div>
  );
};
