import { useState } from 'react';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import * as pdfjsLib from 'pdfjs-dist';
import { PdfViewer } from '../components/Viewers/PdfViewer';
import { ModalDialog } from '../components/Modals/ModalDialog';

vi.mock('pdfjs-dist', () => ({
  GlobalWorkerOptions: { workerSrc: '' },
  getDocument: vi.fn(),
}));

interface MockRenderTask {
  promise: Promise<void>;
  cancel: ReturnType<typeof vi.fn>;
}

function createMockPage(baseWidth: number, baseHeight: number, renderTaskFactory?: () => MockRenderTask) {
  const getViewport = vi.fn(({ scale }: { scale: number }) => ({
    width: baseWidth * scale,
    height: baseHeight * scale,
    scale,
  }));

  const renderFn = vi.fn(() => {
    if (renderTaskFactory) {
      return renderTaskFactory();
    }
    return {
      promise: Promise.resolve(),
      cancel: vi.fn(),
    };
  });

  return {
    getViewport,
    render: renderFn,
    getTextContent: vi.fn().mockResolvedValue({ items: [], styles: {} }),
  };
}

describe('PdfViewer Component', () => {
  const mockContext = {} as CanvasRenderingContext2D;
  let getContextSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    vi.clearAllMocks();
    getContextSpy = vi
      .spyOn(HTMLCanvasElement.prototype, 'getContext')
      .mockReturnValue(mockContext);
  });

  afterEach(() => {
    getContextSpy.mockRestore();
  });

  it('calls getDocument with hardened options (isEvalSupported: false, enableXfa: false) and destroys task on unmount', async () => {
    const page = createMockPage(600, 800);
    const mockDoc = {
      numPages: 3,
      getPage: vi.fn().mockResolvedValue(page),
    };
    const destroy = vi.fn();

    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy,
    } as any);

    const data = new Uint8Array([0x25, 0x50, 0x44, 0x46]);
    const { unmount } = render(<PdfViewer data={data} />);

    expect(pdfjsLib.getDocument).toHaveBeenCalledWith({
      data,
      isEvalSupported: false,
      enableXfa: false,
    });

    await waitFor(() => {
      expect(screen.getByText('Page 1 of 3')).toBeInTheDocument();
      expect(page.render).toHaveBeenCalledTimes(1);
    });

    unmount();
    expect(destroy).toHaveBeenCalledTimes(1);
  });

  it('shows loading state when isLoading is true, empty data error, and parse failure error', async () => {
    const { rerender } = render(<PdfViewer data={null} isLoading={true} />);
    expect(screen.getByText(/Loading PDF from the swarm/i)).toBeInTheDocument();
    expect(pdfjsLib.getDocument).not.toHaveBeenCalled();

    rerender(<PdfViewer data={new Uint8Array()} isLoading={false} />);
    expect(screen.getByText('No PDF data provided')).toBeInTheDocument();

    const consoleErrSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.reject(new Error('corrupt pdf')),
      destroy: vi.fn(),
    } as any);

    rerender(<PdfViewer data={new Uint8Array([1, 2, 3])} isLoading={false} />);
    await waitFor(() => {
      expect(screen.getByText('Failed to parse PDF document.')).toBeInTheDocument();
    });
    consoleErrSpy.mockRestore();
  });

  it('supports page navigation, zoom controls, close button, and cancels prior render tasks', async () => {
    const firstCancel = vi.fn();
    let rejectFirstRender!: (err: { name: string }) => void;
    const firstRenderPromise = new Promise<void>((_, reject) => {
      rejectFirstRender = reject;
    });

    const secondCancel = vi.fn();
    const renderTasks: MockRenderTask[] = [
      { promise: firstRenderPromise, cancel: firstCancel },
      { promise: Promise.resolve(), cancel: secondCancel },
      { promise: Promise.resolve(), cancel: vi.fn() },
    ];
    let renderIndex = 0;

    const page = createMockPage(500, 700, () => renderTasks[renderIndex++] ?? {
      promise: Promise.resolve(),
      cancel: vi.fn(),
    });
    const mockDoc = {
      numPages: 2,
      getPage: vi.fn().mockResolvedValue(page),
    };

    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: vi.fn(),
    } as any);

    const onClose = vi.fn();
    const consoleErrSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    render(<PdfViewer data={new Uint8Array([1, 2, 3])} onClose={onClose} />);

    await waitFor(() => {
      expect(screen.getByText('Page 1 of 2')).toBeInTheDocument();
      expect(page.render).toHaveBeenCalledTimes(1);
    });

    // Navigate to page 2 — should cancel the first render task
    const prevBtn = screen.getByRole('button', { name: 'Previous page' });
    const nextBtn = screen.getByRole('button', { name: 'Next page' });
    expect(prevBtn).toBeDisabled();
    expect(nextBtn).not.toBeDisabled();

    fireEvent.click(nextBtn);
    rejectFirstRender({ name: 'RenderingCancelledException' });

    await waitFor(() => {
      expect(screen.getByText('Page 2 of 2')).toBeInTheDocument();
      expect(firstCancel).toHaveBeenCalledTimes(1);
      expect(page.render).toHaveBeenCalledTimes(2);
    });
    expect(nextBtn).toBeDisabled();
    expect(consoleErrSpy).not.toHaveBeenCalled();

    // Zoom in — should cancel the second render task and update zoom percentage
    fireEvent.click(screen.getByTitle('Zoom in'));
    await waitFor(() => {
      expect(screen.getByText('140%')).toBeInTheDocument();
      expect(secondCancel).toHaveBeenCalledTimes(1);
      expect(page.render).toHaveBeenCalledTimes(3);
    });

    fireEvent.click(screen.getByTitle('Zoom out'));
    await waitFor(() => {
      expect(screen.getByText('120%')).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(onClose).toHaveBeenCalledTimes(1);

    consoleErrSpy.mockRestore();
  });

  it('enforces AUDIT-49 MAX_CANVAS_DIM (4096) clamping for oversized width/height PDFs', async () => {
    // At default scale 1.2: baseViewport is 12000 x 1200 (> MAX_CANVAS_DIM = 4096)
    const oversizedPage = createMockPage(10_000, 1_000);
    const mockDoc = {
      numPages: 1,
      getPage: vi.fn().mockResolvedValue(oversizedPage),
    };

    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: vi.fn(),
    } as any);

    const { container } = render(<PdfViewer data={new Uint8Array([1, 2, 3, 4])} />);

    await waitFor(() => {
      expect(oversizedPage.render).toHaveBeenCalledTimes(1);
    });

    const canvas = container.querySelector('canvas') as HTMLCanvasElement;
    expect(canvas).not.toBeNull();
    expect(canvas.width).toBeLessThanOrEqual(4096);
    expect(canvas.width).toBeGreaterThanOrEqual(4095);
    expect(canvas.height).toBeLessThanOrEqual(4096);
    expect(canvas.height).toBe(409);
    expect(canvas.width * canvas.height).toBeLessThanOrEqual(16_000_000);
  });

  it('enforces AUDIT-49 MAX_CANVAS_AREA (16_000_000) clamping for large square PDFs', async () => {
    // At default scale 1.2: 4096 x 4096 would be 4915.2 x 4915.2 -> dim-clamped to 4096 x 4096
    // (area 16,777,216 > 16,000,000) -> area-clamped to 4000 x 4000 (16,000,000)
    const largeSquarePage = createMockPage(4096, 4096);
    const mockDoc = {
      numPages: 1,
      getPage: vi.fn().mockResolvedValue(largeSquarePage),
    };

    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: vi.fn(),
    } as any);

    const { container } = render(<PdfViewer data={new Uint8Array([5, 6, 7, 8])} />);

    await waitFor(() => {
      expect(largeSquarePage.render).toHaveBeenCalledTimes(1);
    });

    const canvas = container.querySelector('canvas') as HTMLCanvasElement;
    expect(canvas).not.toBeNull();
    expect(canvas.width).toBeLessThanOrEqual(4096);
    expect(canvas.height).toBeLessThanOrEqual(4096);
    expect(canvas.width * canvas.height).toBeLessThanOrEqual(16_000_000);
    expect(canvas.width).toBe(4000);
    expect(canvas.height).toBe(4000);
  });

  it('renders structured error recovery card with filename, reason, and action buttons while keeping sidebar collapsed', () => {
    const onRetry = vi.fn();
    const onDownload = vi.fn();
    const onOpenExternal = vi.fn();
    const onClose = vi.fn();

    render(
      <PdfViewer
        data={null}
        fileName="CS101_Week04_Distributed_Systems.pdf"
        isLoading={false}
        loadError='Could not open "CS101_Week04_Distributed_Systems.pdf". It may not be cached and no peers are online.'
        onRetry={onRetry}
        onDownload={onDownload}
        onOpenExternal={onOpenExternal}
        onClose={onClose}
      />
    );

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent('Could not open PDF');
    expect(alert).toHaveTextContent('CS101_Week04_Distributed_Systems.pdf');
    expect(alert).toHaveTextContent('It may not be cached and no peers are online.');
    expect(screen.queryByRole('complementary', { name: 'Document navigation' })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(onRetry).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: 'Download' }));
    expect(onDownload).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: 'Open Externally' }));
    expect(onOpenExternal).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: 'Return to Explorer' }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('supports direct page-jump input, clamping, Escape revert, and keyboard shortcuts while ignoring form inputs', async () => {
    const page = createMockPage(600, 800);
    const mockDoc = {
      numPages: 5,
      getPage: vi.fn().mockResolvedValue(page),
      getOutline: vi.fn().mockResolvedValue(null),
    };
    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: vi.fn(),
    } as any);

    const onClose = vi.fn();
    render(
      <PdfViewer
        data={new Uint8Array([0x25, 0x50, 0x44, 0x46])}
        fileName="Lecture_Deck.pdf"
        onClose={onClose}
      />
    );

    await waitFor(() => {
      expect(screen.getByText('Page 1 of 5')).toBeInTheDocument();
    });

    const pageInput = screen.getByRole('textbox', { name: 'Current page' }) as HTMLInputElement;
    expect(pageInput.value).toBe('1');

    // Direct jump to page 4
    fireEvent.change(pageInput, { target: { value: '4' } });
    fireEvent.keyDown(pageInput, { key: 'Enter' });
    await waitFor(() => {
      expect(screen.getByText('Page 4 of 5')).toBeInTheDocument();
    });

    // Keystrokes inside input must NOT trigger viewer shortcuts (e.g. Escape should not close viewer)
    fireEvent.change(pageInput, { target: { value: '999' } });
    fireEvent.keyDown(pageInput, { key: 'Escape' });
    expect(onClose).not.toHaveBeenCalled();
    expect(pageInput.value).toBe('4');

    // Out-of-range clamps to totalPages
    fireEvent.change(pageInput, { target: { value: '99' } });
    fireEvent.blur(pageInput);
    await waitFor(() => {
      expect(screen.getByText('Page 5 of 5')).toBeInTheDocument();
    });

    // Keyboard shortcuts: ArrowLeft / PageUp / ArrowRight / PageDown
    fireEvent.keyDown(window, { key: 'ArrowLeft' });
    await waitFor(() => {
      expect(screen.getByText('Page 4 of 5')).toBeInTheDocument();
    });

    fireEvent.keyDown(window, { key: 'PageUp' });
    await waitFor(() => {
      expect(screen.getByText('Page 3 of 5')).toBeInTheDocument();
    });

    fireEvent.keyDown(window, { key: 'ArrowRight' });
    await waitFor(() => {
      expect(screen.getByText('Page 4 of 5')).toBeInTheDocument();
    });

    fireEvent.keyDown(window, { key: 'PageDown' });
    await waitFor(() => {
      expect(screen.getByText('Page 5 of 5')).toBeInTheDocument();
    });

    // Zoom shortcuts: +, -, 0
    fireEvent.keyDown(window, { key: '+' });
    await waitFor(() => {
      expect(screen.getByText('140%')).toBeInTheDocument();
    });
    fireEvent.keyDown(window, { key: '-' });
    await waitFor(() => {
      expect(screen.getByText('120%')).toBeInTheDocument();
    });
    fireEvent.keyDown(window, { key: '0' });
    await waitFor(() => {
      expect(screen.getByText('100%')).toBeInTheDocument();
    });

    // Sidebar toggle shortcut '['
    expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: '[' });
    expect(screen.queryByRole('complementary', { name: 'Document navigation' })).not.toBeInTheDocument();
    fireEvent.keyDown(window, { key: '[' });
    expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

    // Escape closes viewer when not in an input
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('closes sidebar by default on viewports narrower than 1024px and opens via toggle button', async () => {
    const originalWidth = window.innerWidth;
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 800 });

    const page = createMockPage(600, 800);
    const mockDoc = {
      numPages: 2,
      getPage: vi.fn().mockResolvedValue(page),
      getOutline: vi.fn().mockResolvedValue(null),
    };
    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: vi.fn(),
    } as any);

    render(<PdfViewer data={new Uint8Array([1, 2, 3])} />);
    await waitFor(() => {
      expect(screen.getByText('Page 1 of 2')).toBeInTheDocument();
    });

    expect(screen.queryByRole('complementary', { name: 'Document navigation' })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Show navigation sidebar' }));
    expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

    Object.defineProperty(window, 'innerWidth', { configurable: true, value: originalWidth });
  });

  it('lazily renders visible thumbnails below 180px wide, highlights active page, and supports outline navigation & empty state', async () => {
    const toDataURLSpy = vi
      .spyOn(HTMLCanvasElement.prototype, 'toDataURL')
      .mockReturnValue('data:image/png;base64,thumb');

    const observerCallbacks: IntersectionObserverCallback[] = [];
    const observedElements: Element[] = [];

    class MockIntersectionObserver {
      constructor(cb: IntersectionObserverCallback) {
        observerCallbacks.push(cb);
      }
      observe(el: Element) {
        observedElements.push(el);
      }
      unobserve() {}
      disconnect() {}
      takeRecords() {
        return [];
      }
    }

    const prevIO = globalThis.IntersectionObserver;
    (globalThis as any).IntersectionObserver = MockIntersectionObserver;

    try {
      const renderedThumbWidths: number[] = [];
      const page = {
        getViewport: vi.fn(({ scale }: { scale: number }) => ({
          width: 800 * scale,
          height: 600 * scale,
          scale,
        })),
        render: vi.fn(({ viewport }: { viewport: { width: number } }) => {
          if (viewport.width < 200) {
            renderedThumbWidths.push(viewport.width);
          }
          return { promise: Promise.resolve(), cancel: vi.fn() };
        }),
        getTextContent: vi.fn().mockResolvedValue({ items: [], styles: {} }),
      };

      const mockDoc = {
        numPages: 3,
        getPage: vi.fn().mockResolvedValue(page),
        getOutline: vi.fn().mockResolvedValue([
          { title: 'Chapter 1: Intro', dest: 'chap1', items: [] },
          { title: 'Chapter 2: Consensus', dest: [{ num: 2, gen: 0 }], items: [] },
        ]),
        getDestination: vi.fn().mockResolvedValue([{ num: 1, gen: 0 }]),
        getPageIndex: vi.fn().mockImplementation(async (ref: { num: number }) => ref.num),
      };

      vi.mocked(pdfjsLib.getDocument).mockReturnValue({
        promise: Promise.resolve(mockDoc),
        destroy: vi.fn(),
      } as any);

      render(<PdfViewer data={new Uint8Array([1, 2, 3])} fileName="Textbook.pdf" />);

      await waitFor(() => {
        expect(screen.getByText('Page 1 of 3')).toBeInTheDocument();
      });

      const thumb1 = screen.getByRole('button', { name: 'Page 1' });
      const thumb2 = screen.getByRole('button', { name: 'Page 2' });
      expect(thumb1).toHaveAttribute('aria-current', 'page');
      expect(thumb2).not.toHaveAttribute('aria-current');

      // Trigger intersection for thumbnail 2 only
      observerCallbacks.forEach((cb) =>
        cb(
          [{ isIntersecting: true, target: thumb2 } as unknown as IntersectionObserverEntry],
          {} as IntersectionObserver
        )
      );

      await waitFor(() => {
        expect(thumb2.querySelector('img')).toHaveAttribute('src', 'data:image/png;base64,thumb');
      });

      expect(renderedThumbWidths.length).toBeGreaterThan(0);
      for (const w of renderedThumbWidths) {
        expect(w).toBeLessThan(180);
      }

      // Clicking thumbnail 2 jumps to page 2
      fireEvent.click(thumb2);
      await waitFor(() => {
        expect(screen.getByText('Page 2 of 3')).toBeInTheDocument();
        expect(thumb2).toHaveAttribute('aria-current', 'page');
      });

      // Switch to Outline tab and click Chapter 2 bookmark (pageIndex 2 -> page 3)
      fireEvent.click(screen.getByRole('tab', { name: 'Outline' }));
      expect(await screen.findByRole('button', { name: 'Chapter 2: Consensus' })).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: 'Chapter 2: Consensus' }));

      await waitFor(() => {
        expect(screen.getByText('Page 3 of 3')).toBeInTheDocument();
      });
    } finally {
      (globalThis as any).IntersectionObserver = prevIO;
      toDataURLSpy.mockRestore();
    }
  });

  it('shows a clean empty state in the Outline tab when a PDF has no bookmarks', async () => {
    const page = createMockPage(600, 800);
    const mockDoc = {
      numPages: 2,
      getPage: vi.fn().mockResolvedValue(page),
      getOutline: vi.fn().mockResolvedValue(null),
    };
    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: vi.fn(),
    } as any);

    render(<PdfViewer data={new Uint8Array([1, 2, 3])} />);
    await waitFor(() => {
      expect(screen.getByText('Page 1 of 2')).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole('tab', { name: 'Outline' }));
    expect(await screen.findByText('No document outline')).toBeInTheDocument();
  });

  it('recalculates scale on Fit Width and Fit Page via ResizeObserver', async () => {
    const resizeCallbacks: ResizeObserverCallback[] = [];
    class MockResizeObserver {
      constructor(cb: ResizeObserverCallback) {
        resizeCallbacks.push(cb);
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    }

    const prevRO = globalThis.ResizeObserver;
    (globalThis as any).ResizeObserver = MockResizeObserver;

    try {
      const page = createMockPage(600, 800);
      const mockDoc = {
        numPages: 1,
        getPage: vi.fn().mockResolvedValue(page),
        getOutline: vi.fn().mockResolvedValue(null),
      };
      vi.mocked(pdfjsLib.getDocument).mockReturnValue({
        promise: Promise.resolve(mockDoc),
        destroy: vi.fn(),
      } as any);

      render(<PdfViewer data={new Uint8Array([1, 2, 3])} />);
      await waitFor(() => {
        expect(screen.getByText('120%')).toBeInTheDocument();
      });

      // Notify container size 948 x 648 -> available 900 x 600
      resizeCallbacks.forEach((cb) =>
        cb(
          [{ contentRect: { width: 948, height: 648 } } as unknown as ResizeObserverEntry],
          {} as ResizeObserver
        )
      );

      // Fit Width: 900 / 600 = 1.5 -> 150%
      fireEvent.click(screen.getByRole('button', { name: 'Fit Width' }));
      await waitFor(() => {
        expect(screen.getByText('150%')).toBeInTheDocument();
      });

      // Simulate sidebar collapse widening container to 1168 x 648 -> available 1120 -> 1120 / 600 = 1.87 -> 187%
      resizeCallbacks.forEach((cb) =>
        cb(
          [{ contentRect: { width: 1168, height: 648 } } as unknown as ResizeObserverEntry],
          {} as ResizeObserver
        )
      );
      await waitFor(() => {
        expect(screen.getByText('187%')).toBeInTheDocument();
      });

      // Fit Page: min(1120/600, 600/800) = 0.75 -> 75%
      fireEvent.click(screen.getByRole('button', { name: 'Fit Page' }));
      await waitFor(() => {
        expect(screen.getByText('75%')).toBeInTheDocument();
      });
    } finally {
      (globalThis as any).ResizeObserver = prevRO;
    }
  });

  it('suppresses Escape and study shortcuts while ModalDialog is open and restores them after closing', async () => {
    const user = userEvent.setup();
    const page = createMockPage(600, 800);
    const mockDoc = {
      numPages: 5,
      getPage: vi.fn().mockResolvedValue(page),
      getOutline: vi.fn().mockResolvedValue(null),
    };
    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: vi.fn(),
    } as any);

    const pdfOnClose = vi.fn();
    const modalOnClose = vi.fn();

    function PdfWithModalHarness() {
      const [modalOpen, setModalOpen] = useState(false);
      return (
        <div>
          <button type="button" onClick={() => setModalOpen(true)}>
            Open Confirm Modal
          </button>
          <PdfViewer
            data={new Uint8Array([0x25, 0x50, 0x44, 0x46])}
            fileName="Study_Notes.pdf"
            onClose={pdfOnClose}
          />
          <ModalDialog
            isOpen={modalOpen}
            onClose={() => {
              modalOnClose();
              setModalOpen(false);
            }}
            titleId="pdf-overlay-modal-title"
          >
            <div>
              <h2 id="pdf-overlay-modal-title">Confirm Action</h2>
              <button type="button" onClick={() => setModalOpen(false)}>
                Keep Reading
              </button>
            </div>
          </ModalDialog>
        </div>
      );
    }

    render(<PdfWithModalHarness />);

    await waitFor(() => {
      expect(screen.getByText('Page 1 of 5')).toBeInTheDocument();
    });
    expect(screen.getByText('120%')).toBeInTheDocument();
    expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

    // Open ModalDialog over PdfViewer
    const trigger = screen.getByRole('button', { name: 'Open Confirm Modal' });
    await user.click(trigger);
    expect(screen.getByRole('dialog', { name: 'Confirm Action' })).toBeInTheDocument();

    // Focus a button inside the modal and press PDF study shortcut keys
    const keepReadingBtn = screen.getByRole('button', { name: 'Keep Reading' });
    keepReadingBtn.focus();
    await user.keyboard('{ArrowRight}{PageDown}+=-_0[[');

    // Also verify window-targeted keydown events are ignored while dialog[open] exists
    for (const key of ['ArrowRight', 'PageDown', '+', '=', '-', '_', '0', '[']) {
      fireEvent.keyDown(window, { key });
    }

    expect(screen.getByText('Page 1 of 5')).toBeInTheDocument();
    expect(screen.getByText('120%')).toBeInTheDocument();
    expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();
    expect(pdfOnClose).not.toHaveBeenCalled();

    // Pressing Escape dismisses ONLY the modal and keeps PdfViewer open
    await user.keyboard('{Escape}');
    expect(modalOnClose).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('dialog', { name: 'Confirm Action' })).not.toBeInTheDocument();
    expect(pdfOnClose).not.toHaveBeenCalled();
    expect(trigger).toHaveFocus();
    expect(screen.getByText('Page 1 of 5')).toBeInTheDocument();
    expect(screen.getByText('120%')).toBeInTheDocument();

    // After closing the modal, study shortcuts and Escape work again on PdfViewer
    fireEvent.keyDown(window, { key: 'ArrowRight' });
    await waitFor(() => {
      expect(screen.getByText('Page 2 of 5')).toBeInTheDocument();
    });

    fireEvent.keyDown(window, { key: '+' });
    await waitFor(() => {
      expect(screen.getByText('140%')).toBeInTheDocument();
    });

    fireEvent.keyDown(window, { key: '[' });
    expect(screen.queryByRole('complementary', { name: 'Document navigation' })).not.toBeInTheDocument();

    fireEvent.keyDown(window, { key: 'Escape' });
    expect(pdfOnClose).toHaveBeenCalledTimes(1);
  });

  it('skips shortcuts when event.defaultPrevented is true, an [aria-modal="true"] overlay exists, or shortcutsDisabled is true', async () => {
    const page = createMockPage(600, 800);
    const mockDoc = {
      numPages: 4,
      getPage: vi.fn().mockResolvedValue(page),
      getOutline: vi.fn().mockResolvedValue(null),
    };
    vi.mocked(pdfjsLib.getDocument).mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: vi.fn(),
    } as any);

    const onClose = vi.fn();
    const pdfBytes = new Uint8Array([0x25, 0x50, 0x44, 0x46]);
    const { rerender } = render(
      <PdfViewer
        data={pdfBytes}
        fileName="Guarded.pdf"
        onClose={onClose}
      />
    );

    await waitFor(() => {
      expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();
    });
    expect(screen.getByText('120%')).toBeInTheDocument();
    expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

    // 1. defaultPrevented events must be skipped
    for (const key of ['Escape', 'ArrowRight', 'PageDown', '+', '-', '0', '[']) {
      const preventedEvent = new KeyboardEvent('keydown', {
        key,
        bubbles: true,
        cancelable: true,
      });
      preventedEvent.preventDefault();
      window.dispatchEvent(preventedEvent);
    }
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();
    expect(screen.getByText('120%')).toBeInTheDocument();
    expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

    // 2. [aria-modal="true"] overlay (e.g. mobile navigation drawer) suppresses shortcuts
    const drawerOverlay = document.createElement('aside');
    drawerOverlay.setAttribute('aria-modal', 'true');
    document.body.appendChild(drawerOverlay);
    try {
      for (const key of ['Escape', 'ArrowRight', 'PageDown', '+', '-', '0', '[']) {
        fireEvent.keyDown(window, { key });
      }
      expect(onClose).not.toHaveBeenCalled();
      expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();
      expect(screen.getByText('120%')).toBeInTheDocument();
      expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();
    } finally {
      drawerOverlay.remove();
    }

    // 3. shortcutsDisabled prop suspends shortcuts until re-enabled
    rerender(
      <PdfViewer
        data={pdfBytes}
        fileName="Guarded.pdf"
        shortcutsDisabled={true}
        onClose={onClose}
      />
    );
    for (const key of ['Escape', 'ArrowRight', 'PageDown', '+', '-', '0', '[']) {
      fireEvent.keyDown(window, { key });
    }
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();
    expect(screen.getByText('120%')).toBeInTheDocument();
    expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

    // Re-enabling restores shortcuts
    rerender(
      <PdfViewer
        data={pdfBytes}
        fileName="Guarded.pdf"
        shortcutsDisabled={false}
        onClose={onClose}
      />
    );
    fireEvent.keyDown(window, { key: 'PageDown' });
    await waitFor(() => {
      expect(screen.getByText('Page 2 of 4')).toBeInTheDocument();
    });
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
