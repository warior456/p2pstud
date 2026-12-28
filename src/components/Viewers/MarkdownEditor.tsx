import React, { useState, useEffect, useRef, useMemo } from 'react';
import { marked } from 'marked';
import DOMPurify from 'dompurify';
import { Save, CircleCheck, LoaderCircle } from 'lucide-react';
import { readFileBytes } from '../../utils/readFileBytes';
import { FormField } from '../ui';

// SECURITY (AUDIT-49, TRACK-3): Cap Markdown preview size to prevent synchronous parsing DoS.
export const MAX_MARKDOWN_PREVIEW_CHARS = 250_000;

const BLOCKED_LINK_SCHEMES = /^\s*(?:javascript|data|file|vbscript):/i;

export function isDangerousLinkHref(href: string | null | undefined): boolean {
  if (!href) return false;
  return BLOCKED_LINK_SCHEMES.test(href) || !/^https?:/i.test(href.trim());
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
  onSave?: (newContent: string) => void | Promise<void>;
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
  const [loading, setLoading] = useState<boolean>(false);

  // Load content if hash provided
  useEffect(() => {
    if (!hash) return;
    let cancelled = false;
    setLoading(true);
    readFileBytes(hash)
      .then((bytes) => {
        if (cancelled) return;
        if (bytes && bytes.length > 0) {
          const text = new TextDecoder().decode(bytes);
          setContent(text);
        }
        setLoading(false);
      })
      .catch((err) => {
        if (cancelled) return;
        console.error('Failed to load markdown file:', err);
        setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [hash]);

  // Debounced auto-save
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    return () => {
      if (timerRef.current) {
        clearTimeout(timerRef.current);
      }
    };
  }, []);

  const handleChange = (e: React.ChangeEvent<HTMLTextAreaElement>) => {
    const text = e.target.value;
    setContent(text);
    setSaved(false);

    if (timerRef.current) clearTimeout(timerRef.current);
    timerRef.current = setTimeout(async () => {
      setSaving(true);
      try {
        if (onSave) {
          await onSave(text);
        }
        setSaved(true);
      } catch (err) {
        console.error('Failed to save note:', err);
        setSaved(false);
      } finally {
        setSaving(false);
      }
    }, 1000);
  };

  const isPlainText = Boolean(fileName?.toLowerCase().endsWith('.txt'));

  // SECURITY (AUDIT-49, TRACK-3): Memoize and cap Markdown preview size to prevent synchronous parsing DoS.
  const renderedHtml = useMemo(() => {
    if (isPlainText) return '';
    try {
      return sanitizeMarkdownHtml(content);
    } catch {
      return '<p>Error rendering markdown</p>';
    }
  }, [content, isPlainText]);

  // AUDIT-14, AUDIT-49 & TRACK-3: Intercept left-click, middle-click (auxclick), and context-menu
  // on preview links so peer-shared markdown can never navigate the WebView off-origin or trigger
  // dangerous URI schemes (javascript:, data:, file:, vbscript:).
  const handlePreviewLinkEvent = (e: React.MouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement | null;
    const anchor = target?.closest('a');
    if (anchor) {
      e.preventDefault();
      e.stopPropagation();
      const href = anchor.getAttribute('href');
      if (isDangerousLinkHref(href)) {
        anchor.removeAttribute('href');
      }
    }
  };

  return (
    <div className="flex flex-col h-full bg-white">
      {/* Top Header */}
      <div className="flex items-center justify-between px-4 py-2 border-b border-gray-200 bg-gray-50">
        <div className="flex items-center gap-2">
          <h2 className="text-sm font-semibold text-gray-700">Markdown Editor</h2>
          <div role="status" aria-live="polite" className="flex items-center">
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
            className="px-3 py-1 text-xs bg-gray-200 hover:bg-gray-300 rounded font-medium"
          >
            Close
          </button>
        )}
      </div>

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
              onChange={handleChange}
              placeholder="Type markdown notes here..."
              className="flex-1 p-4 font-mono text-sm resize-none focus-ring-inset focus:ring-2 focus:ring-inset focus:ring-blue-500 leading-relaxed text-gray-800"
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

