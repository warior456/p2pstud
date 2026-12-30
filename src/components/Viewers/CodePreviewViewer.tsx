import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Copy,
  Check,
  Download,
  LoaderCircle,
  TriangleExclamationPoint,
  RefreshCw,
  Table,
  Code,
} from 'lucide-react';
import { readFileBytes } from '../../utils/readFileBytes';
import { StatusBanner } from '../ui';

export const MAX_CODE_PREVIEW_CHARS = 250_000;
export const MAX_CSV_PREVIEW_ROWS = 500;
export const MAX_CSV_PREVIEW_COLS = 100;

export interface ParsedCsvPreview {
  rows: string[][];
  rowsTruncated: boolean;
  colsTruncated: boolean;
}

export function parseCsvRows(text: string): ParsedCsvPreview {
  const rows: string[][] = [];
  let row: string[] = [];
  let cell = '';
  let inQuotes = false;
  let rowColTruncated = false;
  let colsTruncated = false;
  let rowsTruncated = false;

  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (inQuotes) {
      if (ch === '"') {
        if (text[i + 1] === '"') {
          if (!rowColTruncated) cell += '"';
          i += 1;
        } else {
          inQuotes = false;
        }
      } else if (!rowColTruncated) {
        cell += ch;
      }
    } else if (ch === '"') {
      inQuotes = true;
    } else if (ch === ',') {
      if (!rowColTruncated) {
        row.push(cell);
        if (row.length >= MAX_CSV_PREVIEW_COLS) {
          colsTruncated = true;
          rowColTruncated = true;
        }
      }
      cell = '';
    } else if (ch === '\n' || ch === '\r') {
      if (ch === '\r' && text[i + 1] === '\n') {
        i += 1;
      }
      if (!rowColTruncated) {
        row.push(cell);
      }
      rows.push(row);
      row = [];
      cell = '';
      rowColTruncated = false;
      if (rows.length >= MAX_CSV_PREVIEW_ROWS + 1) {
        rowsTruncated = i + 1 < text.length;
        break;
      }
    } else if (!rowColTruncated) {
      cell += ch;
    }
  }

  if ((cell.length > 0 || row.length > 0) && rows.length < MAX_CSV_PREVIEW_ROWS + 1) {
    if (!rowColTruncated) {
      row.push(cell);
    }
    rows.push(row);
  }
  return { rows, rowsTruncated, colsTruncated };
}

export interface CodePreviewViewerProps {
  hash: string;
  fileName: string;
  onDownload?: () => void;
  onClose: () => void;
}

export const CodePreviewViewer: React.FC<CodePreviewViewerProps> = ({
  hash,
  fileName,
  onDownload,
  onClose,
}) => {
  const [rawText, setRawText] = useState<string>('');
  const [truncated, setTruncated] = useState<boolean>(false);
  const [loading, setLoading] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState<boolean>(false);
  const [reloadNonce, setReloadNonce] = useState<number>(0);
  const requestIdRef = useRef<number>(0);

  const lowerName = fileName.toLowerCase();
  const isCsv = lowerName.endsWith('.csv');
  const isJson = lowerName.endsWith('.json');
  const [viewMode, setViewMode] = useState<'formatted' | 'raw'>('formatted');

  useEffect(() => {
    setViewMode('formatted');
  }, [hash, fileName]);

  useEffect(() => {
    const reqId = ++requestIdRef.current;
    setLoading(true);
    setError(null);

    readFileBytes(hash)
      .then((bytes) => {
        if (requestIdRef.current !== reqId) return;
        const maxBytes = MAX_CODE_PREVIEW_CHARS * 4;
        const byteTruncated = Boolean(bytes && bytes.byteLength > maxBytes);
        const bytesToDecode =
          bytes && bytes.length > 0
            ? byteTruncated
              ? bytes.subarray(0, maxBytes)
              : bytes
            : null;
        const decoded = bytesToDecode ? new TextDecoder().decode(bytesToDecode) : '';
        const charTruncated = decoded.length > MAX_CODE_PREVIEW_CHARS;
        if (charTruncated) {
          setRawText(decoded.slice(0, MAX_CODE_PREVIEW_CHARS));
        } else {
          setRawText(decoded);
        }
        setTruncated(byteTruncated || charTruncated);
        setLoading(false);
      })
      .catch((err) => {
        if (requestIdRef.current !== reqId) return;
        setError(
          `Could not load "${fileName}": ${
            err instanceof Error ? err.message : String(err)
          }`
        );
        setLoading(false);
      });

    return () => {
      requestIdRef.current += 1;
    };
  }, [hash, fileName, reloadNonce]);

  const formattedJson = useMemo(() => {
    if (!isJson || viewMode !== 'formatted' || !rawText.trim()) return null;
    try {
      return JSON.stringify(JSON.parse(rawText), null, 2);
    } catch {
      return null;
    }
  }, [isJson, viewMode, rawText]);

  const csvPreview = useMemo(() => {
    if (!isCsv || viewMode !== 'formatted' || !rawText.trim()) return null;
    const parsed = parseCsvRows(rawText);
    return parsed.rows.length > 0 ? parsed : null;
  }, [isCsv, viewMode, rawText]);

  const csvRows = csvPreview?.rows ?? null;
  const isCsvTruncated = Boolean(csvPreview && (csvPreview.colsTruncated || csvPreview.rowsTruncated));

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(formattedJson ?? rawText);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch {
      // Clipboard may be unavailable
    }
  };

  return (
    <div className="flex flex-col h-full bg-white">
      <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2 border-b border-gray-200 bg-gray-50">
        <div className="flex items-center gap-2 min-w-0">
          <Code className="w-4 h-4 text-blue-600 shrink-0" aria-hidden="true" />
          <h2 className="text-sm font-semibold text-gray-800 truncate">{fileName}</h2>
          {(truncated || isCsvTruncated) && (
            <span className="text-[10px] font-medium px-2 py-0.5 rounded bg-amber-100 text-amber-800 shrink-0">
              {truncated
                ? 'Truncated at 250 KB'
                : csvPreview?.colsTruncated
                  ? `Preview capped at ${MAX_CSV_PREVIEW_COLS} columns`
                  : `Preview capped at ${MAX_CSV_PREVIEW_ROWS} rows`}
            </span>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          {(isCsv || isJson) && (
            <button
              type="button"
              onClick={() => setViewMode((m) => (m === 'formatted' ? 'raw' : 'formatted'))}
              className="px-2.5 py-1 text-xs bg-white border border-gray-200 hover:bg-gray-100 rounded font-medium inline-flex items-center gap-1 cursor-pointer"
            >
              {viewMode === 'formatted' ? (
                <>
                  <Code className="w-3.5 h-3.5" />
                  Raw
                </>
              ) : (
                <>
                  <Table className="w-3.5 h-3.5" />
                  {isCsv ? 'Table' : 'Formatted'}
                </>
              )}
            </button>
          )}
          <button
            type="button"
            onClick={handleCopy}
            disabled={loading || Boolean(error)}
            className="px-2.5 py-1 text-xs bg-white border border-gray-200 hover:bg-gray-100 disabled:opacity-50 rounded font-medium inline-flex items-center gap-1 cursor-pointer"
          >
            {copied ? (
              <>
                <Check className="w-3.5 h-3.5 text-emerald-600" />
                Copied
              </>
            ) : (
              <>
                <Copy className="w-3.5 h-3.5" />
                Copy
              </>
            )}
          </button>
          {onDownload && (
            <button
              type="button"
              onClick={onDownload}
              className="px-2.5 py-1 text-xs bg-blue-600 hover:bg-blue-700 text-white rounded font-medium inline-flex items-center gap-1 cursor-pointer"
            >
              <Download className="w-3.5 h-3.5" />
              Save As
            </button>
          )}
          <button
            type="button"
            onClick={onClose}
            className="px-3 py-1 text-xs bg-gray-200 hover:bg-gray-300 rounded font-medium cursor-pointer"
          >
            Close
          </button>
        </div>
      </div>

      <div className="flex-1 overflow-auto p-4 bg-slate-50">
        {loading ? (
          <div role="status" aria-live="polite" className="h-full flex flex-col items-center justify-center gap-2 text-gray-500">
            <LoaderCircle className="w-7 h-7 animate-spin text-blue-500" aria-hidden="true" />
            <span className="text-xs">Loading file preview...</span>
          </div>
        ) : error ? (
          <div className="h-full flex items-center justify-center">
            <StatusBanner
              urgency="assertive"
              className="max-w-md bg-rose-50 border border-rose-200 rounded-xl p-5 text-center space-y-3"
            >
              <TriangleExclamationPoint className="w-7 h-7 text-rose-600 mx-auto" aria-hidden="true" />
              <p className="text-xs text-rose-900">{error}</p>
              <button
                type="button"
                onClick={() => setReloadNonce((n) => n + 1)}
                className="inline-flex items-center gap-1.5 px-3 py-1.5 bg-rose-600 hover:bg-rose-700 text-white rounded-lg text-xs font-semibold cursor-pointer"
              >
                <RefreshCw className="w-3.5 h-3.5" />
                Retry
              </button>
            </StatusBanner>
          </div>
        ) : csvRows && csvRows.length > 0 ? (
          <div className="overflow-auto bg-white border border-slate-200 rounded-lg shadow-2xs">
            <table className="min-w-full divide-y divide-slate-200 text-xs">
              <thead className="bg-slate-100 sticky top-0">
                <tr>
                  {csvRows[0].map((header, idx) => (
                    <th
                      key={idx}
                      scope="col"
                      className="px-3 py-2 text-left font-semibold text-slate-700 border-r border-slate-200 last:border-r-0 whitespace-nowrap"
                    >
                      {header}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody className="divide-y divide-slate-100">
                {csvRows.slice(1).map((r, rowIdx) => (
                  <tr key={rowIdx} className="hover:bg-slate-50">
                    {csvRows[0].map((_, colIdx) => (
                      <td
                        key={colIdx}
                        className="px-3 py-1.5 text-slate-800 border-r border-slate-100 last:border-r-0 font-mono whitespace-pre-wrap"
                      >
                        {r[colIdx] ?? ''}
                      </td>
                    ))}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          <pre
            tabIndex={0}
            aria-label={`${fileName} source preview`}
            className="p-4 bg-white border border-slate-200 rounded-lg font-mono text-xs text-slate-800 leading-relaxed whitespace-pre-wrap break-words overflow-x-auto"
          >
            {formattedJson ?? rawText}
          </pre>
        )}
      </div>
    </div>
  );
};
