import React, { useCallback, useEffect, useRef, useState } from 'react';
import type * as pdfjsLib from 'pdfjs-dist';
import { BookOpen, FileText } from 'lucide-react';
import { Tabs, type TabItem } from '../ui';
import { computeClampedPdfScale } from './PdfViewer';

export type SidebarTabId = 'thumbnails' | 'outline';

export const MAX_THUMBNAIL_WIDTH = 160;
const MAX_OUTLINE_DEPTH = 16;
const MAX_OUTLINE_ITEMS = 1000;

interface OutlineEntry {
  id: string;
  title: string;
  dest: string | unknown[] | null;
  depth: number;
}

interface RawOutlineNode {
  title?: string;
  dest?: string | unknown[] | null;
  items?: RawOutlineNode[];
}

function flattenOutline(
  nodes: RawOutlineNode[],
  depth = 0,
  prefix = 'outline',
  result: OutlineEntry[] = []
): OutlineEntry[] {
  if (depth > MAX_OUTLINE_DEPTH || result.length >= MAX_OUTLINE_ITEMS) {
    return result;
  }
  for (let index = 0; index < nodes.length; index++) {
    if (result.length >= MAX_OUTLINE_ITEMS) break;
    const node = nodes[index];
    const id = `${prefix}-${index}`;
    const title = (node.title ?? '').trim() || 'Untitled section';
    result.push({
      id,
      title,
      dest: node.dest ?? null,
      depth: Math.min(depth, 5),
    });
    if (
      depth < MAX_OUTLINE_DEPTH &&
      result.length < MAX_OUTLINE_ITEMS &&
      Array.isArray(node.items) &&
      node.items.length > 0
    ) {
      flattenOutline(node.items, depth + 1, id, result);
    }
  }
  return result;
}

const SIDEBAR_TABS: readonly TabItem<SidebarTabId>[] = [
  { id: 'thumbnails', label: 'Thumbnails' },
  { id: 'outline', label: 'Outline' },
];

export interface PdfStudySidebarProps {
  pdfDoc: pdfjsLib.PDFDocumentProxy;
  totalPages: number;
  currentPage: number;
  onSelectPage: (page: number) => void;
}

export const PdfStudySidebar: React.FC<PdfStudySidebarProps> = ({
  pdfDoc,
  totalPages,
  currentPage,
  onSelectPage,
}) => {
  const [activeTab, setActiveTab] = useState<SidebarTabId>('thumbnails');
  const [thumbnails, setThumbnails] = useState<Record<number, string>>({});
  const [outlineItems, setOutlineItems] = useState<OutlineEntry[]>([]);
  const [outlineLoaded, setOutlineLoaded] = useState<boolean>(false);

  const listRef = useRef<HTMLDivElement | null>(null);
  const itemRefs = useRef<Map<number, HTMLButtonElement>>(new Map());
  const visiblePagesRef = useRef<Set<number>>(new Set());
  const renderedPagesRef = useRef<Set<number>>(new Set());
  const queueRunningRef = useRef<boolean>(false);
  const activeRenderTaskRef = useRef<pdfjsLib.RenderTask | null>(null);
  const sessionIdRef = useRef<number>(0);
  const offscreenCanvasRef = useRef<HTMLCanvasElement | null>(null);

  const cancelThumbnailWork = useCallback(() => {
    sessionIdRef.current += 1;
    queueRunningRef.current = false;
    if (activeRenderTaskRef.current) {
      activeRenderTaskRef.current.cancel();
      activeRenderTaskRef.current = null;
    }
  }, []);

  const processThumbnailQueue = useCallback(async () => {
    if (queueRunningRef.current || activeTab !== 'thumbnails') {
      return;
    }

    const nextPage = Array.from(visiblePagesRef.current)
      .filter((page) => !renderedPagesRef.current.has(page))
      .sort((a, b) => a - b)[0];

    if (nextPage === undefined) {
      return;
    }

    const sessionId = sessionIdRef.current;
    queueRunningRef.current = true;
    try {
      const page = await pdfDoc.getPage(nextPage);
      if (sessionIdRef.current !== sessionId) return;

      const baseViewport = page.getViewport({ scale: 1 });
      if (!Number.isFinite(baseViewport.width) || baseViewport.width <= 0) {
        renderedPagesRef.current.add(nextPage);
        return;
      }

      const targetScale = Math.min(MAX_THUMBNAIL_WIDTH / baseViewport.width, 0.5);
      const scaledViewport = page.getViewport({ scale: targetScale });
      const clamped = computeClampedPdfScale(
        scaledViewport.width,
        scaledViewport.height,
        targetScale
      );
      if (!clamped) {
        renderedPagesRef.current.add(nextPage);
        return;
      }

      const thumbWidth = Math.min(MAX_THUMBNAIL_WIDTH, clamped.width);
      const scaleAdjust = thumbWidth / clamped.width;
      const finalScale = clamped.scale * scaleAdjust;
      const viewport = page.getViewport({ scale: finalScale });

      if (!offscreenCanvasRef.current) {
        offscreenCanvasRef.current = document.createElement('canvas');
      }
      const canvas = offscreenCanvasRef.current;
      const context = canvas.getContext('2d');
      if (!context) {
        renderedPagesRef.current.add(nextPage);
        return;
      }

      canvas.width = Math.max(1, Math.min(MAX_THUMBNAIL_WIDTH, Math.floor(viewport.width)));
      canvas.height = Math.max(1, Math.floor(viewport.height));

      const renderTask = page.render({
        canvasContext: context,
        viewport,
      });
      activeRenderTaskRef.current = renderTask;

      await renderTask.promise;
      if (sessionIdRef.current !== sessionId) return;
      activeRenderTaskRef.current = null;

      renderedPagesRef.current.add(nextPage);
      let dataUrl = '';
      try {
        dataUrl = canvas.toDataURL('image/png');
      } catch {
        dataUrl = '';
      }

      if (dataUrl && sessionIdRef.current === sessionId) {
        setThumbnails((prev) => (prev[nextPage] === dataUrl ? prev : { ...prev, [nextPage]: dataUrl }));
      }
    } catch (err: any) {
      if (sessionIdRef.current === sessionId) {
        activeRenderTaskRef.current = null;
        if (err?.name !== 'RenderingCancelledException' && err?.name !== 'AbortException') {
          renderedPagesRef.current.add(nextPage);
        }
      }
    } finally {
      if (sessionIdRef.current === sessionId) {
        queueRunningRef.current = false;
        if (activeTab === 'thumbnails') {
          const hasMore = Array.from(visiblePagesRef.current).some(
            (p) => !renderedPagesRef.current.has(p)
          );
          if (hasMore) {
            void processThumbnailQueue();
          }
        }
      }
    }
  }, [activeTab, pdfDoc]);

  // Reset thumbnail cache when document changes
  useEffect(() => {
    cancelThumbnailWork();
    visiblePagesRef.current.clear();
    renderedPagesRef.current.clear();
    setThumbnails({});

    return () => {
      cancelThumbnailWork();
    };
  }, [pdfDoc, cancelThumbnailWork]);

  // Observe visible thumbnails lazily via IntersectionObserver
  useEffect(() => {
    if (activeTab !== 'thumbnails') {
      cancelThumbnailWork();
      return;
    }

    if (typeof IntersectionObserver === 'undefined') {
      return () => {
        cancelThumbnailWork();
      };
    }

    const observer = new IntersectionObserver(
      (entries) => {
        let added = false;
        for (const entry of entries) {
          const pageAttr = (entry.target as HTMLElement).dataset.pageNumber;
          const page = pageAttr ? Number.parseInt(pageAttr, 10) : NaN;
          if (!Number.isFinite(page)) continue;

          if (entry.isIntersecting) {
            visiblePagesRef.current.add(page);
            if (!renderedPagesRef.current.has(page)) {
              added = true;
            }
          } else {
            visiblePagesRef.current.delete(page);
          }
        }
        if (added) {
          void processThumbnailQueue();
        }
      },
      {
        root: listRef.current,
        rootMargin: '120px 0px',
        threshold: 0.01,
      }
    );

    itemRefs.current.forEach((el) => {
      observer.observe(el);
    });

    return () => {
      observer.disconnect();
      cancelThumbnailWork();
    };
  }, [activeTab, pdfDoc, totalPages, processThumbnailQueue, cancelThumbnailWork]);

  // Load document outline bookmarks when document changes
  useEffect(() => {
    let active = true;
    setOutlineItems([]);
    setOutlineLoaded(false);

    if (typeof pdfDoc.getOutline !== 'function') {
      setOutlineLoaded(true);
      return;
    }

    pdfDoc
      .getOutline()
      .then((rawOutline) => {
        if (!active) return;
        if (Array.isArray(rawOutline) && rawOutline.length > 0) {
          setOutlineItems(flattenOutline(rawOutline as RawOutlineNode[]));
        } else {
          setOutlineItems([]);
        }
        setOutlineLoaded(true);
      })
      .catch(() => {
        if (!active) return;
        setOutlineItems([]);
        setOutlineLoaded(true);
      });

    return () => {
      active = false;
    };
  }, [pdfDoc]);

  const handleOutlineClick = useCallback(
    async (entry: OutlineEntry) => {
      if (!entry.dest) return;
      try {
        let resolvedDest: unknown[] | null = null;
        if (typeof entry.dest === 'string') {
          if (typeof pdfDoc.getDestination === 'function') {
            resolvedDest = (await pdfDoc.getDestination(entry.dest)) as unknown[] | null;
          }
        } else if (Array.isArray(entry.dest)) {
          resolvedDest = entry.dest;
        }

        if (!resolvedDest || resolvedDest.length === 0) return;

        const targetRef = resolvedDest[0];
        let pageIndex: number | null = null;
        if (typeof targetRef === 'number') {
          pageIndex = targetRef;
        } else if (targetRef && typeof pdfDoc.getPageIndex === 'function') {
          pageIndex = await pdfDoc.getPageIndex(targetRef as any);
        }

        if (pageIndex !== null && Number.isFinite(pageIndex)) {
          const targetPage = Math.max(1, Math.min(totalPages, pageIndex + 1));
          onSelectPage(targetPage);
        }
      } catch (err) {
        console.warn('Could not resolve PDF outline destination:', err);
      }
    },
    [pdfDoc, totalPages, onSelectPage]
  );

  const pages = Array.from({ length: totalPages }, (_, index) => index + 1);

  return (
    <aside
      aria-label="Document navigation"
      className="w-[220px] shrink-0 bg-white border-r border-gray-200 flex flex-col min-h-0"
    >
      <Tabs<SidebarTabId>
        tabs={SIDEBAR_TABS}
        activeTab={activeTab}
        onChange={setActiveTab}
        ariaLabel="PDF navigation views"
        className="flex flex-col flex-1 min-h-0"
        listClassName="flex border-b border-gray-200 px-2 pt-1 shrink-0"
        tabClassName={(isActive) =>
          `flex-1 py-2 text-center text-xs font-medium border-b-2 transition-colors cursor-pointer ${
            isActive
              ? 'text-status-info border-blue-600'
              : 'text-fg-muted hover:text-gray-900 border-transparent'
          }`
        }
        panelClassName="flex-1 min-h-0 flex flex-col"
      >
        {activeTab === 'thumbnails' ? (
          <div
            ref={listRef}
            className="flex-1 overflow-y-auto p-3 space-y-3"
          >
            {pages.map((page) => {
              const isActive = page === currentPage;
              const thumbSrc = thumbnails[page];

              return (
                <button
                  key={page}
                  ref={(el) => {
                    if (el) {
                      itemRefs.current.set(page, el);
                    } else {
                      itemRefs.current.delete(page);
                    }
                  }}
                  type="button"
                  data-page-number={page}
                  aria-label={`Page ${page}`}
                  aria-current={isActive ? 'page' : undefined}
                  onClick={() => onSelectPage(page)}
                  className="group w-full flex flex-col items-center gap-1.5 rounded-lg p-1 text-left transition-colors cursor-pointer"
                >
                  <div
                    className={`w-full aspect-[4/3] rounded-lg overflow-hidden flex items-center justify-center transition-colors shadow-2xs ${
                      isActive
                        ? 'bg-blue-50/40 border-2 border-blue-600'
                        : 'bg-gray-50 border border-gray-200 group-hover:border-gray-400'
                    }`}
                  >
                    {thumbSrc ? (
                      <img
                        src={thumbSrc}
                        alt=""
                        className="max-w-full max-h-full object-contain bg-white"
                      />
                    ) : (
                      <div
                        aria-hidden="true"
                        className="w-full h-full p-2.5 flex flex-col justify-between bg-white"
                      >
                        <div className="space-y-1.5">
                          <div className="h-2 w-2/3 rounded bg-gray-200" />
                          <div className="h-1.5 w-full rounded bg-gray-100" />
                          <div className="h-1.5 w-5/6 rounded bg-gray-100" />
                        </div>
                        <div className="flex items-center justify-end text-gray-300">
                          <FileText className="w-3.5 h-3.5" />
                        </div>
                      </div>
                    )}
                  </div>
                  <span
                    className={`text-[11px] leading-tight tabular-nums ${
                      isActive ? 'text-status-info font-semibold' : 'text-fg-muted font-medium'
                    }`}
                  >
                    {page}
                  </span>
                </button>
              );
            })}
          </div>
        ) : (
          <div className="flex-1 overflow-y-auto p-3">
            {outlineItems.length > 0 ? (
              <ul className="space-y-1">
                {outlineItems.map((entry) => (
                  <li key={entry.id}>
                    <button
                      type="button"
                      onClick={() => void handleOutlineClick(entry)}
                      disabled={!entry.dest}
                      style={{ paddingLeft: `${8 + entry.depth * 12}px` }}
                      className="w-full text-left pr-2 py-1.5 rounded-md text-xs font-medium text-fg-subtle hover:bg-gray-100 hover:text-gray-900 disabled:opacity-60 disabled:cursor-default transition-colors truncate cursor-pointer"
                      title={entry.title}
                    >
                      {entry.title}
                    </button>
                  </li>
                ))}
              </ul>
            ) : outlineLoaded ? (
              <div className="h-full flex flex-col items-center justify-center text-center px-3 py-8 gap-2">
                <div className="w-9 h-9 rounded-full bg-gray-100 flex items-center justify-center text-fg-icon">
                  <BookOpen className="w-4 h-4" aria-hidden="true" />
                </div>
                <p className="text-xs font-semibold text-gray-900">No document outline</p>
                <p className="text-xs text-fg-muted">
                  This PDF does not include table-of-contents bookmarks.
                </p>
              </div>
            ) : (
              <p className="text-xs text-fg-muted px-2 py-4">Loading outline...</p>
            )}
          </div>
        )}
      </Tabs>
    </aside>
  );
};
