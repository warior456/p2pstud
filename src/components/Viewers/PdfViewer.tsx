import React, { useEffect, useRef, useState } from 'react';
import * as pdfjsLib from 'pdfjs-dist';
import 'pdfjs-dist/web/pdf_viewer.css';
import { ZoomIn, ZoomOut, ChevronLeft, ChevronRight, Loader2 } from 'lucide-react';
import { IconButton } from '../ui';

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

interface PdfViewerProps {
  data: Uint8Array | null;
  isLoading?: boolean;
  onClose?: () => void;
}

interface PageDimensions {
  width: number;
  height: number;
  scale: number;
}

export const PdfViewer: React.FC<PdfViewerProps> = ({ data, isLoading = false, onClose }) => {
  const [pdfDoc, setPdfDoc] = useState<pdfjsLib.PDFDocumentProxy | null>(null);
  const [pageNum, setPageNum] = useState<number>(1);
  const [totalPages, setTotalPages] = useState<number>(0);
  const [scale, setScale] = useState<number>(1.2);
  const [loading, setLoading] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [pageDimensions, setPageDimensions] = useState<PageDimensions | null>(null);
  const [hasTextLayer, setHasTextLayer] = useState<boolean>(false);
  const [textLayerReady, setTextLayerReady] = useState<boolean>(false);

  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const textLayerRef = useRef<HTMLDivElement | null>(null);
  const renderTaskRef = useRef<pdfjsLib.RenderTask | null>(null);
  const textLayerTaskRef = useRef<pdfjsLib.TextLayer | null>(null);

  useEffect(() => {
    const clearStaleDocument = () => {
      setPdfDoc(null);
      setPageDimensions(null);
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
  }, [data, isLoading]);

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

  const handlePrevPage = () => {
    if (pageNum > 1) setPageNum(pageNum - 1);
  };

  const handleNextPage = () => {
    if (pdfDoc && pageNum < pdfDoc.numPages) setPageNum(pageNum + 1);
  };

  const showEmptyTextFallback = !loading && !error && textLayerReady && !hasTextLayer;
  const pageWrapperStyle: React.CSSProperties | undefined = pageDimensions
    ? ({
        width: `${pageDimensions.width}px`,
        height: `${pageDimensions.height}px`,
        '--scale-factor': String(pageDimensions.scale),
      } as React.CSSProperties)
    : undefined;

  return (
    <div className="flex flex-col h-full bg-gray-100">
      {/* Top control bar */}
      <div className="flex items-center justify-between px-4 py-2 bg-white border-b border-gray-200">
        <div className="flex items-center gap-2">
          <IconButton
            label="Previous page"
            title
            onClick={handlePrevPage}
            disabled={pageNum <= 1}
            className="p-1.5 rounded hover:bg-gray-100 disabled:opacity-40"
          >
            <ChevronLeft className="w-5 h-5" />
          </IconButton>
          <span
            role="status"
            aria-live="polite"
            className="text-sm font-medium text-gray-700"
          >
            Page {pageNum} of {totalPages || 1}
          </span>
          <IconButton
            label="Next page"
            title
            onClick={handleNextPage}
            disabled={pageNum >= totalPages}
            className="p-1.5 rounded hover:bg-gray-100 disabled:opacity-40"
          >
            <ChevronRight className="w-5 h-5" />
          </IconButton>
        </div>

        <div className="flex items-center gap-2">
          <IconButton
            label="Zoom out"
            title
            onClick={() => setScale((s) => Math.max(0.5, s - 0.2))}
            className="p-1.5 rounded hover:bg-gray-100"
          >
            <ZoomOut className="w-4 h-4" />
          </IconButton>
          <span className="text-xs text-gray-500 w-12 text-center">
            {Math.round(scale * 100)}%
          </span>
          <IconButton
            label="Zoom in"
            title
            onClick={() => setScale((s) => Math.min(2.5, s + 0.2))}
            className="p-1.5 rounded hover:bg-gray-100"
          >
            <ZoomIn className="w-4 h-4" />
          </IconButton>

          {onClose && (
            <button
              type="button"
              onClick={onClose}
              className="ml-4 px-3 py-1 text-xs bg-gray-200 hover:bg-gray-300 rounded font-medium"
            >
              Close
            </button>
          )}
        </div>
      </div>

      {/* Viewer content */}
      <div
        tabIndex={0}
        role="region"
        aria-label="PDF document viewer"
        className="flex-1 overflow-auto flex items-center justify-center p-6 focus-ring-inset focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-500"
      >
        {loading && (
          <div
            role="status"
            aria-live="polite"
            className="flex flex-col items-center gap-2 text-gray-500"
          >
            <Loader2 className="w-8 h-8 animate-spin text-blue-500" aria-hidden="true" />
            <p className="text-sm">{isLoading ? 'Loading PDF from the swarm...' : 'Rendering PDF slides...'}</p>
          </div>
        )}

        {error && (
          <div
            role="alert"
            className="bg-red-50 border border-red-200 text-red-600 px-4 py-3 rounded text-sm"
          >
            {error}
          </div>
        )}

        <div
          style={pageWrapperStyle}
          className={`relative shadow-lg bg-white rounded transition-opacity ${
            loading || Boolean(error) || !pdfDoc ? 'opacity-0 pointer-events-none' : 'opacity-100'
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
  );
};

