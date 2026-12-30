import React, { useState, useEffect, useRef, useMemo } from 'react';
import { marked } from 'marked';
import DOMPurify from 'dompurify';
import { Save, CircleCheck, LoaderCircle, TriangleExclamationPoint, RefreshCw } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { readFileBytes } from '../../utils/readFileBytes';
import { FormField, StatusBanner } from '../ui';

// SECURITY (AUDIT-49, TRACK-3): Cap Markdown preview size to prevent synchronous parsing DoS.
export const MAX_MARKDOWN_PREVIEW_CHARS = 250_000;

const BLOCKED_LINK_SCHEMES = /^\s*(?:javascript|data|file|vbscript):/i;

export function isDangerousLinkHref(href: string | null | undefined): boolean {
  if (!href) return false;
  return BLOCKED_LINK_SCHEMES.test(href) || !/^https?:/i.test(href.trim());
}

export function normalizeSafeHttpsUrl(href: string | null | undefined): string | null {
  if (!href || isDangerousLinkHref(href)) return null;
  try {
    const parsed = new URL(href.trim());
    if (parsed.protocol !== 'https:' || !parsed.hostname) return null;
    if (parsed.username || parsed.password) return null;
    return parsed.toString();
  } catch {
    return null;
  }
}

export function sanitizeMarkdownHtml(markdown: string): string {
  const truncated =
    markdown.length > MAX_MARKDOWN_PREVIEW_CHARS
      ? `${markdown.slice(0, MAX_MARKDOWN_PREVIEW_CHARS)}\n\n---\n*(Preview truncated for performance — file exceeds 250 KB)*`
      : markdown;
  const raw = marked.parse(truncated, { async: false }) as string;
  return DOMPurify.sanitize(raw, {
    ALLOWED_TAGS: [
      'b', 'i', 'em', 'strong', 'a', 'p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6',
      'ul', 'ol', 'li', 'code', 'pre', 'blockquote', 'hr', 'table', 'thead', 'tbody', 'tr', 'th', 'td', 'span', 'del',
    ],
    // AUDIT-14 & TRACK-3: Strip `class` and inline styles/event handlers; permit only `http(s):` URIs.
    ALLOWED_ATTR: ['href', 'title'],
    ALLOWED_URI_REGEXP: /^https?:/i,
    FORBID_TAGS: ['img', 'iframe', 'object', 'embed', 'form', 'script', 'style', 'input'],
    FORBID_ATTR: ['style', 'onerror', 'onload'],
  });
}

interface MarkdownEditorProps {
  hash?: string;
  fileName?: string;
  initialContent?: string;
  onSave?: (newContent: string) => void | string | Promise<string | void>;
  onClose?: () => void;
}

export const MarkdownEditor: React.FC<MarkdownEditorProps> = ({
  hash,
  fileName,
  initialContent = '# Untitled Note\n\nStart typing cooperative class notes here...',
  onSave,
  onClose,
}) => {
  const [content, setContent] = useState<string>(initialContent);
  const [saving, setSaving] = useState<boolean>(false);
  const [saved, setSaved] = useState<boolean>(true);
  const [loading, setLoading] = useState<boolean>(Boolean(hash));
  const [loadError, setLoadError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [linkNotice, setLinkNotice] = useState<string | null>(null);

  const onSaveRef = useRef(onSave);
  onSaveRef.current = onSave;
  const fileNameRef = useRef(fileName);
  fileNameRef.current = fileName;
  const hashRef = useRef(hash);
  hashRef.current = hash;
  const loadingRef = useRef<boolean>(Boolean(hash));
  const loadErrorRef = useRef<string | null>(null);
  const hasLoadedInitialRef = useRef<boolean>(!hash);
  const contentRef = useRef<string>(initialContent);
  contentRef.current = content;
  const lastSavedContentRef = useRef<string>(initialContent);
  const lastSavedHashRef = useRef<string | null>(null);
  const savedHashesRef = useRef<Set<string>>(new Set());
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const saveInFlightRef = useRef<boolean>(false);
  const pendingSaveRef = useRef<boolean>(false);
  const deferredHashRef = useRef<string | null>(null);
  const isMountedRef = useRef<boolean>(true);
  const loadRequestIdRef = useRef<number>(0);

  const loadFileByHash = useRef((targetHash: string) => {
    const requestId = ++loadRequestIdRef.current;
    loadingRef.current = true;
    loadErrorRef.current = null;
    hasLoadedInitialRef.current = false;
    setLoading(true);
    setLoadError(null);
    readFileBytes(targetHash)
      .then((bytes) => {
        if (!isMountedRef.current || loadRequestIdRef.current !== requestId) return;
        if (bytes) {
          const text = bytes.length > 0 ? new TextDecoder().decode(bytes) : '';
          contentRef.current = text;
          lastSavedContentRef.current = text;
          setContent(text);
          setSaved(true);
          setSaveError(null);
        }
        hasLoadedInitialRef.current = true;
        loadingRef.current = false;
        loadErrorRef.current = null;
        setLoading(false);
      })
      .catch((err) => {
        if (!isMountedRef.current || loadRequestIdRef.current !== requestId) return;
        console.error('Failed to load markdown file:', err);
        const errorMsg = `Could not load "${fileNameRef.current || 'this note'}": ${
          err instanceof Error ? err.message : String(err)
        }`;
        loadingRef.current = false;
        loadErrorRef.current = errorMsg;
        setLoadError(errorMsg);
        setLoading(false);
      });
  });

  useEffect(() => {
    isMountedRef.current = true;
    return () => {
      isMountedRef.current = false;
      loadRequestIdRef.current += 1;
      if (timerRef.current) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
      pendingSaveRef.current = false;
    };
  }, []);

  // Load content if hash provided, skipping reloads triggered by our own auto-saves
  useEffect(() => {
    if (!hash) {
      hasLoadedInitialRef.current = true;
      loadingRef.current = false;
      loadErrorRef.current = null;
      setLoading(false);
      setLoadError(null);
      return;
    }

    if (hash === lastSavedHashRef.current || savedHashesRef.current.has(hash)) {
      return;
    }

    if (saveInFlightRef.current) {
      // Defer deciding whether to reload until the active save settles and reports its new hash.
      deferredHashRef.current = hash;
      return;
    }

    if (timerRef.current) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    pendingSaveRef.current = false;
    lastSavedHashRef.current = null;
    savedHashesRef.current.clear();
    deferredHashRef.current = null;

    loadFileByHash.current(hash);
    return () => {
      loadRequestIdRef.current += 1;
    };
  }, [hash]);

  const flushSave = async () => {
    if (
      loadingRef.current ||
      Boolean(loadErrorRef.current) ||
      (Boolean(hashRef.current) && !hasLoadedInitialRef.current)
    ) {
      return;
    }
    if (saveInFlightRef.current) {
      pendingSaveRef.current = true;
      return;
    }

    saveInFlightRef.current = true;
    if (isMountedRef.current) {
      setSaving(true);
      setSaveError(null);
    }

    let failed = false;
    try {
      do {
        pendingSaveRef.current = false;
        const textToSave = contentRef.current;
        const saveFn = onSaveRef.current;
        const returnedHash = saveFn ? await saveFn(textToSave) : undefined;
        if (typeof returnedHash === 'string' && returnedHash.length > 0) {
          lastSavedHashRef.current = returnedHash;
          savedHashesRef.current.add(returnedHash);
        }
        lastSavedContentRef.current = textToSave;
      } while (isMountedRef.current && pendingSaveRef.current);
    } catch (err) {
      failed = true;
      pendingSaveRef.current = false;
      console.error('Failed to save note:', err);
      if (isMountedRef.current) {
        setSaved(false);
        setSaveError(
          `Failed to save changes: ${err instanceof Error ? err.message : String(err)}`
        );
      }
    } finally {
      saveInFlightRef.current = false;
      if (isMountedRef.current) {
        setSaving(false);
        if (!failed) {
          setSaveError(null);
          setSaved(contentRef.current === lastSavedContentRef.current);
        }
        const deferredHash = deferredHashRef.current;
        deferredHashRef.current = null;
        if (
          deferredHash &&
          deferredHash !== lastSavedHashRef.current &&
          !savedHashesRef.current.has(deferredHash)
        ) {
          lastSavedHashRef.current = null;
          savedHashesRef.current.clear();
          loadFileByHash.current(deferredHash);
        }
      }
    }
  };

  const handleChange = (e: React.ChangeEvent<HTMLTextAreaElement>) => {
    if (
      loadingRef.current ||
      Boolean(loadErrorRef.current) ||
      (Boolean(hashRef.current) && !hasLoadedInitialRef.current)
    ) {
      return;
    }
    const text = e.target.value;
    contentRef.current = text;
    setContent(text);
    setSaved(false);
    setSaveError(null);

    if (timerRef.current) clearTimeout(timerRef.current);
    timerRef.current = setTimeout(() => {
      timerRef.current = null;
      void flushSave();
    }, 1000);
  };

  const handleRetryLoad = () => {
    if (hash) {
      loadFileByHash.current(hash);
    }
  };

  const handleRetrySave = () => {
    if (timerRef.current) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    void flushSave();
  };

  const isPlainText = Boolean(fileName?.toLowerCase().endsWith('.txt'));
  const isEditorReadOnly = loading || Boolean(loadError);

  // SECURITY (AUDIT-49, TRACK-3): Memoize and cap Markdown preview size to prevent synchronous parsing DoS.
  const renderedHtml = useMemo(() => {
    if (isPlainText) return '';
    try {
      return sanitizeMarkdownHtml(content);
    } catch {
      return '<p>Error rendering markdown</p>';
    }
  }, [content, isPlainText]);

  // AUDIT-14, AUDIT-49, TRACK-3 & Wave 3.11:
  // Always intercept clicks, auxclick, and contextmenu so the WebView NEVER navigates off-origin.
  // On primary click, route strictly validated `https://` links to the OS browser via `open_external_url`,
  // while stripping and blocking `javascript:`, `data:`, `file:`, `vbscript:`, and insecure `http:` links.
  const handlePreviewLinkEvent = (e: React.MouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement | null;
    const anchor = target?.closest('a');
    if (!anchor) return;

    e.preventDefault();
    e.stopPropagation();

    const href = anchor.getAttribute('href');
    const safeUrl = normalizeSafeHttpsUrl(href);

    if (!safeUrl) {
      anchor.removeAttribute('href');
      if (e.type === 'click') {
        setLinkNotice('Blocked unsafe or non-HTTPS link. Only https:// links can open externally.');
      }
      return;
    }

    if (e.type === 'click') {
      setLinkNotice(null);
      void invoke('open_external_url', { url: safeUrl }).catch((err) => {
        if (isMountedRef.current) {
          setLinkNotice(
            `Could not open external link: ${err instanceof Error ? err.message : String(err)}`
          );
        }
      });
    }
  };

  return (
    <div className="flex flex-col h-full bg-white">
      {/* Top Header */}
      <div className="flex items-center justify-between px-4 py-2 border-b border-gray-200 bg-gray-50">
        <div className="flex items-center gap-2 min-w-0">
          <h2 className="text-sm font-semibold text-gray-700 truncate">
            {fileName ? `Markdown Editor — ${fileName}` : 'Markdown Editor'}
          </h2>
          <div role="status" aria-live="polite" className="flex items-center shrink-0">
            {loading ? (
              <span className="flex items-center text-xs text-gray-500 gap-1">
                <LoaderCircle className="w-3.5 h-3.5 animate-spin" aria-hidden="true" /> Loading...
              </span>
            ) : saving ? (
              <span className="flex items-center text-xs text-blue-600 gap-1">
                <Save className="w-3.5 h-3.5 animate-pulse" aria-hidden="true" /> Saving...
              </span>
            ) : saved ? (
              <span className="flex items-center text-xs text-status-success gap-1">
                <CircleCheck className="w-3.5 h-3.5" aria-hidden="true" /> Saved
              </span>
            ) : (
              <span className="text-xs text-status-warning">Unsaved changes</span>
            )}
          </div>
        </div>

        {onClose && (
          <button
            type="button"
            onClick={onClose}
            className="px-3 py-1 text-xs bg-gray-200 hover:bg-gray-300 rounded font-medium cursor-pointer"
          >
            Close
          </button>
        )}
      </div>

      {/* Explicit Load Error Banner with Retry (Wave 3.11) */}
      {loadError && (
        <StatusBanner
          urgency="assertive"
          className="px-4 py-2 bg-rose-50 border-b border-rose-200 text-rose-900 text-xs flex flex-wrap items-center justify-between gap-2"
        >
          <div className="flex items-center gap-2 min-w-0">
            <TriangleExclamationPoint className="w-4 h-4 text-rose-600 shrink-0" aria-hidden="true" />
            <span className="break-words">{loadError}</span>
          </div>
          {hash && (
            <button
              type="button"
              onClick={handleRetryLoad}
              className="inline-flex items-center gap-1 px-2.5 py-1 bg-rose-100 hover:bg-rose-200 text-rose-900 border border-rose-300 rounded text-xs font-semibold cursor-pointer shrink-0"
            >
              <RefreshCw className="w-3 h-3" aria-hidden="true" />
              Retry Load
            </button>
          )}
        </StatusBanner>
      )}

      {/* Explicit Save Error Banner with Retry (Wave 3.11) */}
      {saveError && (
        <StatusBanner
          urgency="assertive"
          className="px-4 py-2 bg-amber-50 border-b border-amber-200 text-amber-950 text-xs flex flex-wrap items-center justify-between gap-2"
        >
          <div className="flex items-center gap-2 min-w-0">
            <TriangleExclamationPoint className="w-4 h-4 text-amber-600 shrink-0" aria-hidden="true" />
            <span className="break-words">{saveError}</span>
          </div>
          <button
            type="button"
            onClick={handleRetrySave}
            disabled={saving}
            className="inline-flex items-center gap-1 px-2.5 py-1 bg-amber-100 hover:bg-amber-200 disabled:opacity-50 text-amber-950 border border-amber-300 rounded text-xs font-semibold cursor-pointer shrink-0"
          >
            <RefreshCw className="w-3 h-3" aria-hidden="true" />
            Retry Save
          </button>
        </StatusBanner>
      )}

      {/* Link safety notice */}
      {linkNotice && (
        <StatusBanner
          urgency="polite"
          className="px-4 py-1.5 bg-slate-100 border-b border-slate-200 text-slate-800 text-xs flex items-center justify-between gap-2"
        >
          <span>{linkNotice}</span>
          <button
            type="button"
            onClick={() => setLinkNotice(null)}
            className="text-xs text-slate-600 hover:text-slate-900 font-medium cursor-pointer"
          >
            Dismiss
          </button>
        </StatusBanner>
      )}

      {/* Split Pane */}
      <div className="flex-1 flex overflow-hidden">
        {/* Editor Area */}
        <FormField
          label={isPlainText ? 'Plain text note editor' : 'Markdown note editor'}
          visuallyHiddenLabel
          className="w-1/2 border-r border-gray-200 flex flex-col"
        >
          {(controlProps) => (
            <textarea
              {...controlProps}
              value={content}
              readOnly={isEditorReadOnly}
              onChange={handleChange}
              placeholder="Type markdown notes here..."
              className={`flex-1 p-4 font-mono text-sm resize-none focus-ring-inset focus:ring-2 focus:ring-inset focus:ring-blue-500 leading-relaxed ${
                isEditorReadOnly
                  ? 'bg-gray-50 text-gray-400 cursor-not-allowed'
                  : 'text-gray-800'
              }`}
            />
          )}
        </FormField>

        {/* Live Preview Area */}
        <div
          tabIndex={0}
          role="region"
          aria-label={isPlainText ? 'Plain text preview' : 'Markdown preview'}
          className="w-1/2 p-6 overflow-y-auto bg-gray-50 prose prose-sm max-w-none focus-ring-inset focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-500"
          onClick={handlePreviewLinkEvent}
          onAuxClick={handlePreviewLinkEvent}
          onContextMenu={handlePreviewLinkEvent}
        >
          {isPlainText ? (
            <pre className="whitespace-pre-wrap break-words font-mono text-sm text-gray-900 leading-relaxed bg-transparent p-0 m-0">
              {content}
            </pre>
          ) : (
            <div
              dangerouslySetInnerHTML={{ __html: renderedHtml }}
              className="text-gray-900 leading-normal"
            />
          )}
        </div>
      </div>
    </div>
  );
};
