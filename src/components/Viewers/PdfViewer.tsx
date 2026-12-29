import React, { useCallback, useEffect, useRef, useState } from 'react';
import * as pdfjsLib from 'pdfjs-dist';
import 'pdfjs-dist/web/pdf_viewer.css';
import {
  TriangleExclamationPoint,
  ChevronLeft,
  ChevronRight,
  Download,
  ExternalLink,
  LoaderCircle,
  PanelLeft,
  RefreshCw,
  ZoomIn,
  ZoomOut,
} from 'lucide-react';
import { IconButton } from '../ui';
import { PdfStudySidebar } from './PdfStudySidebar';

// Configure pdfjs worker
pdfjsLib.GlobalWorkerOptions.workerSrc = new URL(
  'pdfjs-dist/build/pdf.worker.min.mjs',
  import.meta.url
).href;

// SECURITY (AUDIT-49, TRACK-3): Cap PDF canvas dimensions and total pixel count (<= 16M px)
// to prevent OOM crashes from crafted PDFs with enormous or malformed /MediaBox values.
export const MAX_PDF_CANVAS_DIM = 4096;
export const MAX_PDF_CANVAS_AREA = 16_000_000;

export function computeClampedPdfScale(
  baseWidth: number,
  baseHeight: number,
  requestedScale: number
): { scale: number; width: number; height: number } | null {
  if (
    !Number.isFinite(baseWidth) ||
    !Number.isFinite(baseHeight) ||
    !Number.isFinite(requestedScale) ||
    baseWidth <= 0 ||
    baseHeight <= 0 ||
    requestedScale <= 0
  ) {
    return null;
  }

  let effectiveScale = requestedScale;
  let width = baseWidth;
  let height = baseHeight;

  if (width > MAX_PDF_CANVAS_DIM || height > MAX_PDF_CANVAS_DIM) {
    const dimFactor = Math.min(MAX_PDF_CANVAS_DIM / width, MAX_PDF_CANVAS_DIM / height);
    effectiveScale *= dimFactor;
    width *= dimFactor;
    height *= dimFactor;
  }

  const area = width * height;
  if (area > MAX_PDF_CANVAS_AREA) {
    const areaFactor = Math.sqrt(MAX_PDF_CANVAS_AREA / area);
    effectiveScale *= areaFactor;
    width *= areaFactor;
    height *= areaFactor;
  }

  return {
    scale: effectiveScale,
    width: Math.max(1, Math.min(MAX_PDF_CANVAS_DIM, Math.floor(width))),
    height: Math.max(1, Math.min(MAX_PDF_CANVAS_DIM, Math.floor(height))),
  };
}

export type PdfZoomMode = 'custom' | 'fit-width' | 'fit-page';

export interface PdfViewerProps {
  data: Uint8Array | null;
  fileName?: string;
  isLoading?: boolean;
  loadError?: string | null;
  shortcutsDisabled?: boolean;
  onRetry?: () => void;
  onDownload?: () => void;
  onOpenExternal?: () => void;
  onClose?: () => void;
}

interface PageDimensions {
  width: number;
  height: number;
  scale: number;
}

interface Size {
  width: number;
  height: number;
}

const MIN_SCALE = 0.5;
const MAX_SCALE = 2.5;
const SCALE_STEP = 0.2;
const VIEWER_PADDING_PX = 48;

function clampScale(value: number): number {
  const rounded = Math.round(value * 100) / 100;
  return Math.min(MAX_SCALE, Math.max(MIN_SCALE, rounded));
}

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return (
    tag === 'INPUT' ||
    tag === 'TEXTAREA' ||
    tag === 'SELECT' ||
    target.isContentEditable
  );
}

function hasActiveModalOverlay(): boolean {
  if (typeof document === 'undefined') return false;
  return Boolean(document.querySelector('dialog[open], [aria-modal="true"]'));
}

export const PdfViewer: React.FC<PdfViewerProps> = ({
  data,
  fileName,
  isLoading = false,
  loadError = null,
  shortcutsDisabled = false,
  onRetry,
  onDownload,
  onOpenExternal,
  onClose,
}) => {
  const [pdfDoc, setPdfDoc] = useState<pdfjsLib.PDFDocumentProxy | null>(null);
  const [pageNum, setPageNum] = useState<number>(1);
  const [pageInput, setPageInput] = useState<string>('1');
  const [totalPages, setTotalPages] = useState<number>(0);
  const [scale, setScale] = useState<number>(1.2);
  const [zoomMode, setZoomMode] = useState<PdfZoomMode>('custom');
  const [sidebarOpen, setSidebarOpen] = useState<boolean>(() =>
    typeof window !== 'undefined' ? window.innerWidth >= 1024 : true
  );
  const [loading, setLoading] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [pageDimensions, setPageDimensions] = useState<PageDimensions | null>(null);
  const [naturalPageSize, setNaturalPageSize] = useState<Size | null>(null);
  const [containerSize, setContainerSize] = useState<Size | null>(null);
  const [hasTextLayer, setHasTextLayer] = useState<boolean>(false);
  const [textLayerReady, setTextLayerReady] = useState<boolean>(false);

  const viewerContainerRef = useRef<HTMLDivElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const textLayerRef = useRef<HTMLDivElement | null>(null);
  const renderTaskRef = useRef<pdfjsLib.RenderTask | null>(null);
  const textLayerTaskRef = useRef<pdfjsLib.TextLayer | null>(null);

  useEffect(() => {
    setPageInput(String(pageNum));
  }, [pageNum]);

  useEffect(() => {
    const clearStaleDocument = () => {
      setPdfDoc(null);
      setPageNum(1);
      setTotalPages(0);
      setPageDimensions(null);
      setNaturalPageSize(null);
      setHasTextLayer(false);
      setTextLayerReady(false);
      textLayerRef.current?.replaceChildren();
    };

    if (isLoading) {
      setLoading(true);
      setError(null);
      clearStaleDocument();
      return;
    }

    if (loadError) {
      setLoading(false);
      setError(loadError);
      clearStaleDocument();
      return;
    }

    if (!data || data.length === 0) {
      setLoading(false);
      setError('No PDF data provided');
      clearStaleDocument();
      return;
    }

    setLoading(true);
    setError(null);
    clearStaleDocument();

    let cancelled = false;

    const loadingTask = pdfjsLib.getDocument({
      data,
      isEvalSupported: false,
      enableXfa: false,
    });
    loadingTask.promise
      .then((doc) => {
        if (cancelled) return;
        setPdfDoc(doc);
        setTotalPages(doc.numPages);
        setPageNum(1);
        setLoading(false);
      })
      .catch((err) => {
        if (cancelled) return;
        console.error('Error loading PDF:', err);
        clearStaleDocument();
        setError('Failed to parse PDF document.');
        setLoading(false);
      });

    return () => {
      cancelled = true;
      loadingTask.destroy();
    };
  }, [data, isLoading, loadError]);

  // Observe main reading pane size for Fit Width / Fit Page zoom modes
  useEffect(() => {
    const el = viewerContainerRef.current;
    if (!el) return;

    const updateSize = (width: number, height: number) => {
      if (width <= 0 && height <= 0) return;
      setContainerSize((prev) =>
        prev && prev.width === width && prev.height === height ? prev : { width, height }
      );
    };

    updateSize(el.clientWidth, el.clientHeight);

    if (typeof ResizeObserver === 'undefined') {
      return;
    }

    const observer = new ResizeObserver((entries) => {
      for (const entry of entries) {
        const { width, height } = entry.contentRect;
        updateSize(width, height);
      }
    });
    observer.observe(el);

    return () => {
      observer.disconnect();
    };
  }, []);

  // Re-measure container synchronously after sidebar toggles
  useEffect(() => {
    const el = viewerContainerRef.current;
    if (!el) return;
    if (el.clientWidth > 0 || el.clientHeight > 0) {
      setContainerSize((prev) =>
        prev && prev.width === el.clientWidth && prev.height === el.clientHeight
          ? prev
          : { width: el.clientWidth, height: el.clientHeight }
      );
    }
  }, [sidebarOpen]);

  // Recalculate scale when Fit Width or Fit Page is active
  useEffect(() => {
    if (zoomMode === 'custom' || !naturalPageSize || !containerSize) return;

    const availableWidth = Math.max(200, containerSize.width - VIEWER_PADDING_PX);
    const availableHeight = Math.max(200, containerSize.height - VIEWER_PADDING_PX);

    let nextScale: number;
    if (zoomMode === 'fit-width') {
      nextScale = clampScale(availableWidth / naturalPageSize.width);
    } else {
      const widthScale = availableWidth / naturalPageSize.width;
      const heightScale = availableHeight / naturalPageSize.height;
      nextScale = clampScale(Math.min(widthScale, heightScale));
    }

    setScale((prev) => (Math.abs(prev - nextScale) >= 0.01 ? nextScale : prev));
  }, [zoomMode, naturalPageSize, containerSize]);

  useEffect(() => {
    if (!pdfDoc || !canvasRef.current) return;

    let cancelled = false;

    if (renderTaskRef.current) {
      renderTaskRef.current.cancel();
      renderTaskRef.current = null;
    }
    if (textLayerTaskRef.current) {
      textLayerTaskRef.current.cancel();
      textLayerTaskRef.current = null;
    }
    if (textLayerRef.current) {
      textLayerRef.current.replaceChildren();
    }
    setHasTextLayer(false);
    setTextLayerReady(false);

    pdfDoc
      .getPage(pageNum)
      .then(async (page) => {
        if (cancelled) return;
        const canvas = canvasRef.current;
        if (!canvas) return;
        const context = canvas.getContext('2d');
        if (!context) return;

        const naturalViewport = page.getViewport({ scale: 1 });
        if (
          Number.isFinite(naturalViewport.width) &&
          Number.isFinite(naturalViewport.height) &&
          naturalViewport.width > 0 &&
          naturalViewport.height > 0
        ) {
          setNaturalPageSize((prev) =>
            prev &&
            prev.width === naturalViewport.width &&
            prev.height === naturalViewport.height
              ? prev
              : { width: naturalViewport.width, height: naturalViewport.height }
          );
        }

        // SECURITY (AUDIT-49, TRACK-3): Clamp PDF canvas dimensions and total pixel area so a crafted
        // PDF with an enormous or non-finite /MediaBox cannot trigger multi-GB canvas OOM crashes.
        const baseViewport = page.getViewport({ scale });
        const clamped = computeClampedPdfScale(baseViewport.width, baseViewport.height, scale);
        if (!clamped) {
          setError('PDF page has invalid dimensions.');
          return;
        }
        const viewport =
          clamped.scale === scale ? baseViewport : page.getViewport({ scale: clamped.scale });
        const clampedWidth = clamped.width;
        const clampedHeight = clamped.height;
        canvas.height = clampedHeight;
        canvas.width = clampedWidth;
        setPageDimensions({
          width: clampedWidth,
          height: clampedHeight,
          scale: viewport.scale,
        });

        const renderContext = {
          canvasContext: context,
          viewport,
          canvas,
        };

        const renderTask = page.render(renderContext);
        renderTaskRef.current = renderTask;

        const renderPromise = renderTask.promise.catch((err) => {
          if (err?.name !== 'RenderingCancelledException') {
            console.error('Render page error:', err);
          }
        });

        const textLayerContainer = textLayerRef.current;
        if (textLayerContainer) {
          try {
            const textContent = await page.getTextContent();
            if (cancelled) return;

            textLayerContainer.replaceChildren();
            const hasSelectableText = textContent.items.some(
              (item) => 'str' in item && item.str.trim().length > 0
            );

            if (hasSelectableText) {
              const textLayer = new pdfjsLib.TextLayer({
                textContentSource: textContent,
                container: textLayerContainer,
                viewport,
              });
              textLayerTaskRef.current = textLayer;
              await textLayer.render();
              if (cancelled) return;
              setHasTextLayer(true);
            } else {
              setHasTextLayer(false);
            }
            setTextLayerReady(true);
          } catch (err: any) {
            if (
              !cancelled &&
              err?.name !== 'AbortException' &&
              err?.name !== 'RenderingCancelledException'
            ) {
              console.error('Render text layer error:', err);
              setHasTextLayer(false);
              setTextLayerReady(true);
            }
          }
        }

        await renderPromise;
      })
      .catch((err) => {
        if (!cancelled) {
          console.error('Error getting PDF page:', err);
        }
      });

    return () => {
      cancelled = true;
      if (renderTaskRef.current) {
        renderTaskRef.current.cancel();
        renderTaskRef.current = null;
      }
      if (textLayerTaskRef.current) {
        textLayerTaskRef.current.cancel();
        textLayerTaskRef.current = null;
      }
    };
  }, [pdfDoc, pageNum, scale]);

  const handleSelectPage = useCallback(
    (targetPage: number) => {
      if (totalPages <= 0) return;
      const clamped = Math.max(1, Math.min(totalPages, targetPage));
      setPageNum(clamped);
    },
    [totalPages]
  );

  const handlePrevPage = useCallback(() => {
    setPageNum((prev) => (prev > 1 ? prev - 1 : prev));
  }, []);

  const handleNextPage = useCallback(() => {
    setPageNum((prev) => (totalPages > 0 && prev < totalPages ? prev + 1 : prev));
  }, [totalPages]);

  const handleZoomOut = useCallback(() => {
    setZoomMode('custom');
    setScale((s) => clampScale(s - SCALE_STEP));
  }, []);

  const handleZoomIn = useCallback(() => {
    setZoomMode('custom');
    setScale((s) => clampScale(s + SCALE_STEP));
  }, []);

  const handleZoomReset = useCallback(() => {
    setZoomMode('custom');
    setScale(1.0);
  }, []);

  const commitPageInput = useCallback(() => {
    const parsed = Number.parseInt(pageInput.trim(), 10);
    if (!Number.isFinite(parsed) || totalPages <= 0) {
      setPageInput(String(pageNum));
      return;
    }
    const clamped = Math.max(1, Math.min(totalPages, parsed));
    setPageNum(clamped);
    setPageInput(String(clamped));
  }, [pageInput, pageNum, totalPages]);

  // Keyboard shortcuts for study navigation
  useEffect(() => {
    if (shortcutsDisabled) return;

    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented) return;
      if (hasActiveModalOverlay()) return;
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      if (isEditableTarget(e.target)) return;

      const inTablist =
        e.target instanceof HTMLElement && Boolean(e.target.closest('[role="tablist"]'));

      if (e.key === 'Escape') {
        if (onClose) {
          e.preventDefault();
          onClose();
        }
        return;
      }

      if (e.key === '[') {
        e.preventDefault();
        setSidebarOpen((prev) => !prev);
        return;
      }

      if (e.key === 'PageUp' || (e.key === 'ArrowLeft' && !inTablist)) {
        e.preventDefault();
        handlePrevPage();
        return;
      }

      if (e.key === 'PageDown' || (e.key === 'ArrowRight' && !inTablist)) {
        e.preventDefault();
        handleNextPage();
        return;
      }

      if (e.key === '+' || e.key === '=') {
        e.preventDefault();
        handleZoomIn();
        return;
      }

      if (e.key === '-' || e.key === '_') {
        e.preventDefault();
        handleZoomOut();
        return;
      }

      if (e.key === '0') {
        e.preventDefault();
        handleZoomReset();
      }
    };

    window.addEventListener('keydown', handleKeyDown);
    return () => {
      window.removeEventListener('keydown', handleKeyDown);
    };
  }, [
    handleNextPage,
    handlePrevPage,
    handleZoomIn,
    handleZoomOut,
    handleZoomReset,
    onClose,
    shortcutsDisabled,
  ]);

  const activeError = !loading ? loadError || error : null;
  const showSidebar = sidebarOpen && Boolean(pdfDoc) && !activeError && !loading;
  const showEmptyTextFallback = !loading && !activeError && textLayerReady && !hasTextLayer;
  const displayFileName = fileName || 'PDF Document';

  const pageWrapperStyle: React.CSSProperties | undefined = pageDimensions
    ? ({
        width: `${pageDimensions.width}px`,
        height: `${pageDimensions.height}px`,
        '--scale-factor': String(pageDimensions.scale),
      } as React.CSSProperties)
    : undefined;

  return (
    <div className="flex flex-col h-full bg-gray-100 min-h-0">
      {/* Top study toolbar */}
      <header className="h-12 shrink-0 flex items-center justify-between gap-2 px-3 bg-white border-b border-gray-200">
        {/* Left zone: sidebar toggle + truncated filename */}
        <div className="flex items-center gap-2 min-w-0">
          <IconButton
            label={sidebarOpen ? 'Hide navigation sidebar' : 'Show navigation sidebar'}
            title
            disabled={!pdfDoc || loading || Boolean(activeError)}
            aria-pressed={sidebarOpen}
            aria-expanded={showSidebar}
            onClick={() => setSidebarOpen((prev) => !prev)}
            className={`p-1.5 rounded-lg transition-colors cursor-pointer disabled:opacity-40 ${
              showSidebar
                ? 'bg-blue-50 text-status-info'
                : 'text-fg-muted hover:bg-gray-100 hover:text-gray-900'
            }`}
          >
            <PanelLeft className="w-4 h-4" />
          </IconButton>
          <h1
            className="text-sm font-semibold text-gray-900 truncate max-w-[160px] sm:max-w-[260px]"
            title={displayFileName}
          >
            {displayFileName}
          </h1>
        </div>

        {/* Center zone: page navigation + editable jump input */}
        <div className="flex items-center gap-1.5 shrink-0">
          <IconButton
            label="Previous page"
            title
            onClick={handlePrevPage}
            disabled={!pdfDoc || pageNum <= 1}
            className="p-1.5 rounded-lg text-fg-muted hover:bg-gray-100 hover:text-gray-900 disabled:opacity-40 cursor-pointer"
          >
            <ChevronLeft className="w-4 h-4" />
          </IconButton>
          <div className="flex items-center gap-1.5 text-xs font-medium text-fg-muted">
            <input
              type="text"
              inputMode="numeric"
              aria-label="Current page"
              value={pageInput}
              disabled={!pdfDoc}
              onChange={(e) => setPageInput(e.target.value)}
              onBlur={commitPageInput}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  commitPageInput();
                  e.currentTarget.blur();
                } else if (e.key === 'Escape') {
                  e.stopPropagation();
                  setPageInput(String(pageNum));
                  e.currentTarget.blur();
                }
              }}
              className="w-11 h-7 text-center bg-white border border-gray-300 rounded-md text-xs font-medium text-gray-900 px-1 tabular-nums disabled:opacity-50"
            />
            <span className="select-none whitespace-nowrap">of {totalPages || 1}</span>
            <span role="status" aria-live="polite" className="sr-only">
              Page {pageNum} of {totalPages || 1}
            </span>
          </div>
          <IconButton
            label="Next page"
            title
            onClick={handleNextPage}
            disabled={!pdfDoc || pageNum >= totalPages}
            className="p-1.5 rounded-lg text-fg-muted hover:bg-gray-100 hover:text-gray-900 disabled:opacity-40 cursor-pointer"
          >
            <ChevronRight className="w-4 h-4" />
          </IconButton>
        </div>

        {/* Right zone: fit modes, zoom, export actions, close */}
        <div className="flex items-center gap-1.5 shrink-0">
          <div
            role="group"
            aria-label="Fit mode"
            className="hidden md:flex items-center bg-gray-100 p-0.5 rounded-lg border border-gray-200"
          >
            <button
              type="button"
              aria-pressed={zoomMode === 'fit-width'}
              disabled={!pdfDoc}
              onClick={() =>
                setZoomMode((prev) => (prev === 'fit-width' ? 'custom' : 'fit-width'))
              }
              className={`px-2 py-1 rounded-md text-xs font-medium transition-colors disabled:opacity-50 cursor-pointer ${
                zoomMode === 'fit-width'
                  ? 'bg-white text-status-info shadow-2xs'
                  : 'text-fg-muted hover:text-gray-900'
              }`}
            >
              Fit Width
            </button>
            <button
              type="button"
              aria-pressed={zoomMode === 'fit-page'}
              disabled={!pdfDoc}
              onClick={() =>
                setZoomMode((prev) => (prev === 'fit-page' ? 'custom' : 'fit-page'))
              }
              className={`px-2 py-1 rounded-md text-xs font-medium transition-colors disabled:opacity-50 cursor-pointer ${
                zoomMode === 'fit-page'
                  ? 'bg-white text-status-info shadow-2xs'
                  : 'text-fg-muted hover:text-gray-900'
              }`}
            >
              Fit Page
            </button>
          </div>

          <div className="hidden md:block h-4 w-px bg-gray-200 mx-0.5" aria-hidden="true" />

          <div className="flex items-center gap-1">
            <IconButton
              label="Zoom out"
              title
              onClick={handleZoomOut}
              className="p-1.5 rounded-lg text-fg-muted hover:bg-gray-100 hover:text-gray-900 cursor-pointer"
            >
              <ZoomOut className="w-4 h-4" />
            </IconButton>
            <span className="text-xs font-medium text-fg-muted w-11 text-center select-none tabular-nums">
              {Math.round(scale * 100)}%
            </span>
            <IconButton
              label="Zoom in"
              title
              onClick={handleZoomIn}
              className="p-1.5 rounded-lg text-fg-muted hover:bg-gray-100 hover:text-gray-900 cursor-pointer"
            >
              <ZoomIn className="w-4 h-4" />
            </IconButton>
          </div>

          {(onDownload || onOpenExternal || onClose) && (
            <div className="h-4 w-px bg-gray-200 mx-0.5" aria-hidden="true" />
          )}

          {onDownload && (
            <IconButton
              label="Download PDF"
              title
              onClick={onDownload}
              className="p-1.5 rounded-lg text-fg-muted hover:bg-gray-100 hover:text-gray-900 cursor-pointer"
            >
              <Download className="w-4 h-4" />
            </IconButton>
          )}

          {onOpenExternal && (
            <IconButton
              label="Open externally"
              title
              onClick={onOpenExternal}
              className="p-1.5 rounded-lg text-fg-muted hover:bg-gray-100 hover:text-gray-900 cursor-pointer"
            >
              <ExternalLink className="w-4 h-4" />
            </IconButton>
          )}

          {onClose && (
            <button
              type="button"
              onClick={onClose}
              className="ml-0.5 px-3 py-1 text-xs font-medium text-gray-800 bg-gray-100 hover:bg-gray-200 border border-gray-200 rounded-lg transition-colors cursor-pointer"
            >
              Close
            </button>
          )}
        </div>
      </header>

      {/* Two-pane workspace body */}
      <div className="flex flex-1 min-h-0">
        {showSidebar && pdfDoc && (
          <PdfStudySidebar
            pdfDoc={pdfDoc}
            totalPages={totalPages}
            currentPage={pageNum}
            onSelectPage={handleSelectPage}
          />
        )}

        {/* Main reading pane */}
        <div
          ref={viewerContainerRef}
          tabIndex={0}
          role="region"
          aria-label="PDF document viewer"
          className="flex-1 overflow-auto flex flex-col items-center p-6 focus-ring-inset focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-500"
        >
          {loading && (
            <div
              role="status"
              aria-live="polite"
              className="my-auto flex flex-col items-center gap-2 text-fg-muted"
            >
              <LoaderCircle className="w-8 h-8 animate-spin text-blue-600" aria-hidden="true" />
              <p className="text-sm">
                {isLoading ? 'Loading PDF from the swarm...' : 'Rendering PDF slides...'}
              </p>
            </div>
          )}

          {activeError && (
            <div role="alert" className="my-auto w-full flex items-center justify-center">
              <div className="max-w-md w-full bg-white border border-red-200 rounded-xl shadow-sm p-6 text-center space-y-4">
                <div className="mx-auto w-10 h-10 rounded-full bg-red-50 flex items-center justify-center">
                  <TriangleExclamationPoint className="w-5 h-5 text-red-600" aria-hidden="true" />
                </div>
                <div className="space-y-1.5">
                  <h2 className="text-sm font-semibold text-gray-900">
                    Could not open PDF
                  </h2>
                  {fileName && (
                    <p
                      className="text-xs font-medium text-fg-subtle truncate"
                      title={fileName}
                    >
                      {fileName}
                    </p>
                  )}
                  <p className="text-xs text-fg-muted">{activeError}</p>
                </div>
                <div className="flex flex-wrap items-center justify-center gap-2">
                  {onRetry && (
                    <button
                      type="button"
                      onClick={onRetry}
                      className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-white bg-blue-600 hover:bg-blue-700 rounded-lg transition-colors cursor-pointer"
                    >
                      <RefreshCw className="w-3.5 h-3.5" aria-hidden="true" />
                      Retry
                    </button>
                  )}
                  {onDownload && (
                    <button
                      type="button"
                      onClick={onDownload}
                      className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-gray-800 bg-gray-100 hover:bg-gray-200 border border-gray-200 rounded-lg transition-colors cursor-pointer"
                    >
                      <Download className="w-3.5 h-3.5" aria-hidden="true" />
                      Download
                    </button>
                  )}
                  {onOpenExternal && (
                    <button
                      type="button"
                      onClick={onOpenExternal}
                      className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-gray-800 bg-gray-100 hover:bg-gray-200 border border-gray-200 rounded-lg transition-colors cursor-pointer"
                    >
                      <ExternalLink className="w-3.5 h-3.5" aria-hidden="true" />
                      Open Externally
                    </button>
                  )}
                  {onClose && (
                    <button
                      type="button"
                      onClick={onClose}
                      className="px-3 py-1.5 text-xs font-medium text-gray-700 bg-gray-100 hover:bg-gray-200 rounded-lg transition-colors cursor-pointer"
                    >
                      Return to Explorer
                    </button>
                  )}
                </div>
              </div>
            </div>
          )}

          <div
            style={pageWrapperStyle}
            className={`relative shadow-lg bg-white rounded border border-gray-200 transition-opacity shrink-0 ${
              loading || Boolean(activeError) || !pdfDoc
                ? 'opacity-0 pointer-events-none h-0 overflow-hidden border-0 shadow-none'
                : 'opacity-100'
            }`}
          >
            <canvas
              ref={canvasRef}
              aria-hidden={hasTextLayer ? 'true' : undefined}
              role={showEmptyTextFallback ? 'img' : undefined}
              aria-label={
                showEmptyTextFallback
                  ? `Page ${pageNum} of ${totalPages || 1}: No selectable text available on this page.`
                  : undefined
              }
              className="block rounded"
            />
            <div ref={textLayerRef} className="textLayer select-text" />
            {showEmptyTextFallback && (
              <span role="status" aria-live="polite" className="sr-only">
                Page {pageNum} of {totalPages || 1}: No selectable text available on this page.
              </span>
            )}
          </div>
        </div>
      </div>
    </div>
  );
};

