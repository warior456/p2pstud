import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import * as pdfjsLib from 'pdfjs-dist';
import { PdfViewer } from '../components/Viewers/PdfViewer';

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
    const buttons = screen.getAllByRole('button');
    const prevBtn = buttons[0];
    const nextBtn = buttons[1];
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
});
