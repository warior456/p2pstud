import React, { useEffect, useRef, useState } from 'react';
import {
  ZoomIn,
  ZoomOut,
  RotateCcw,
  Download,
  ExternalLink,
  LoaderCircle,
  TriangleExclamationPoint,
  RefreshCw,
} from 'lucide-react';
import { readFileBytes } from '../../utils/readFileBytes';
import { StatusBanner } from '../ui';

const IMAGE_MIME_BY_EXT: Record<string, string> = {
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.gif': 'image/gif',
  '.webp': 'image/webp',
  '.bmp': 'image/bmp',
};

function getImageMime(fileName: string): string {
  const lower = fileName.toLowerCase();
  for (const [ext, mime] of Object.entries(IMAGE_MIME_BY_EXT)) {
    if (lower.endsWith(ext)) return mime;
  }
  return 'application/octet-stream';
}

export interface ImageViewerProps {
  hash: string;
  fileName: string;
  onDownload?: () => void;
  onOpenExternal?: () => void;
  onClose: () => void;
}

export const ImageViewer: React.FC<ImageViewerProps> = ({
  hash,
  fileName,
  onDownload,
  onOpenExternal,
  onClose,
}) => {
  const [objectUrl, setObjectUrl] = useState<string | null>(null);
  const [loading, setLoading] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [zoom, setZoom] = useState<number>(1);
  const [reloadNonce, setReloadNonce] = useState<number>(0);
  const requestIdRef = useRef<number>(0);

  useEffect(() => {
    const reqId = ++requestIdRef.current;
    let createdUrl: string | null = null;
    setLoading(true);
    setError(null);
    setObjectUrl(null);
    setZoom(1);

    readFileBytes(hash)
      .then((bytes) => {
        if (requestIdRef.current !== reqId) return;
        if (!bytes || bytes.length === 0) {
          setError(`"${fileName}" is empty or could not be read.`);
          setLoading(false);
          return;
        }
        const blob = new Blob([bytes as BlobPart], { type: getImageMime(fileName) });
        createdUrl = URL.createObjectURL(blob);
        setObjectUrl(createdUrl);
        setLoading(false);
      })
      .catch((err) => {
        if (requestIdRef.current !== reqId) return;
        setError(
          `Could not load image "${fileName}": ${
            err instanceof Error ? err.message : String(err)
          }`
        );
        setLoading(false);
      });

    return () => {
      requestIdRef.current += 1;
      if (createdUrl) {
        URL.revokeObjectURL(createdUrl);
      }
    };
  }, [hash, fileName, reloadNonce]);

  return (
    <div className="flex flex-col h-full bg-slate-900 text-slate-100">
      <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2 bg-slate-800 border-b border-slate-700">
        <div className="min-w-0">
          <h2 className="text-sm font-semibold text-white truncate">{fileName}</h2>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            onClick={() => setZoom((z) => Math.max(0.25, Number((z - 0.25).toFixed(2))))}
            aria-label="Zoom out"
            className="p-1.5 rounded hover:bg-slate-700 text-slate-200 cursor-pointer"
          >
            <ZoomOut className="w-4 h-4" />
          </button>
          <span className="text-xs font-mono text-slate-300 w-12 text-center">
            {Math.round(zoom * 100)}%
          </span>
          <button
            type="button"
            onClick={() => setZoom((z) => Math.min(4, Number((z + 0.25).toFixed(2))))}
            aria-label="Zoom in"
            className="p-1.5 rounded hover:bg-slate-700 text-slate-200 cursor-pointer"
          >
            <ZoomIn className="w-4 h-4" />
          </button>
          <button
            type="button"
            onClick={() => setZoom(1)}
            aria-label="Reset zoom"
            className="p-1.5 rounded hover:bg-slate-700 text-slate-200 cursor-pointer"
          >
            <RotateCcw className="w-4 h-4" />
          </button>
          {onDownload && (
            <button
              type="button"
              onClick={onDownload}
              className="px-2.5 py-1 text-xs bg-slate-700 hover:bg-slate-600 rounded font-medium inline-flex items-center gap-1 cursor-pointer"
            >
              <Download className="w-3.5 h-3.5" />
              Save As
            </button>
          )}
          {onOpenExternal && (
            <button
              type="button"
              onClick={onOpenExternal}
              className="px-2.5 py-1 text-xs bg-indigo-600 hover:bg-indigo-500 rounded font-medium inline-flex items-center gap-1 cursor-pointer"
            >
              <ExternalLink className="w-3.5 h-3.5" />
              Open with System App
            </button>
          )}
          <button
            type="button"
            onClick={onClose}
            className="px-3 py-1 text-xs bg-slate-700 hover:bg-slate-600 rounded font-medium cursor-pointer"
          >
            Close
          </button>
        </div>
      </div>

      <div className="flex-1 overflow-auto flex items-center justify-center p-6">
        {loading ? (
          <div role="status" aria-live="polite" className="flex flex-col items-center gap-2 text-slate-300">
            <LoaderCircle className="w-8 h-8 animate-spin text-blue-400" aria-hidden="true" />
            <span className="text-xs">Loading image preview...</span>
          </div>
        ) : error ? (
          <StatusBanner
            urgency="assertive"
            className="max-w-md bg-rose-950/80 border border-rose-700 rounded-xl p-5 text-center space-y-3"
          >
            <TriangleExclamationPoint className="w-7 h-7 text-rose-400 mx-auto" aria-hidden="true" />
            <p className="text-xs text-rose-100">{error}</p>
            <button
              type="button"
              onClick={() => setReloadNonce((n) => n + 1)}
              className="inline-flex items-center gap-1.5 px-3 py-1.5 bg-rose-600 hover:bg-rose-500 text-white rounded-lg text-xs font-semibold cursor-pointer"
            >
              <RefreshCw className="w-3.5 h-3.5" />
              Retry
            </button>
          </StatusBanner>
        ) : objectUrl ? (
          <img
            src={objectUrl}
            alt={fileName}
            onError={() =>
              setError(
                `Could not decode image "${fileName}". The file may be corrupted or not a valid image.`
              )
            }
            style={{ transform: `scale(${zoom})`, transformOrigin: 'center center' }}
            className="max-w-full max-h-full object-contain rounded shadow-lg transition-transform"
          />
        ) : null}
      </div>
    </div>
  );
};
