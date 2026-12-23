import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, waitFor, fireEvent, act } from '@testing-library/react';
import { MarkdownEditor } from '../components/Viewers/MarkdownEditor';

const {
  mockGetDocument,
  mockTextLayerRender,
  mockTextLayerCancel,
  mockTextLayerInstances,
} = vi.hoisted(() => {
  const renderFn = vi.fn();
  const cancelFn = vi.fn();
  const instances: Array<{
    textContentSource: any;
    container: HTMLElement;
    viewport: any;
    render: ReturnType<typeof vi.fn>;
    cancel: ReturnType<typeof vi.fn>;
  }> = [];

  return {
    mockGetDocument: vi.fn(),
    mockTextLayerRender: renderFn,
    mockTextLayerCancel: cancelFn,
    mockTextLayerInstances: instances,
  };
});

vi.mock('pdfjs-dist', () => {
  class MockTextLayer {
    textContentSource: any;
    container: HTMLElement;
    viewport: any;
    render = mockTextLayerRender;
    cancel = mockTextLayerCancel;

    constructor({
      textContentSource,
      container,
      viewport,
    }: {
      textContentSource: any;
      container: HTMLElement;
      viewport: any;
    }) {
      this.textContentSource = textContentSource;
      this.container = container;
      this.viewport = viewport;
      mockTextLayerInstances.push(this);
    }
  }

  return {
    GlobalWorkerOptions: { workerSrc: '' },
    getDocument: mockGetDocument,
    TextLayer: MockTextLayer,
  };
});

vi.mock('pdfjs-dist/web/pdf_viewer.css', () => ({}));

import { PdfViewer } from '../components/Viewers/PdfViewer';

function createMockPdfDoc({
  numPages = 2,
  textItems = [{ str: 'Lecture 1: Distributed Systems' }],
  pageWidth = 600,
  pageHeight = 800,
  onPageRenderCancel,
}: {
  numPages?: number;
  textItems?: Array<{ str: string }>;
  pageWidth?: number;
  pageHeight?: number;
  onPageRenderCancel?: ReturnType<typeof vi.fn>;
} = {}) {
  const renderCancel = onPageRenderCancel ?? vi.fn();
  const mockPage = {
    getViewport: vi.fn(({ scale }: { scale: number }) => ({
      width: pageWidth * scale,
      height: pageHeight * scale,
      scale,
    })),
    render: vi.fn(() => ({
      promise: Promise.resolve(),
      cancel: renderCancel,
    })),
    getTextContent: vi.fn(() =>
      Promise.resolve({
        items: textItems,
        styles: {},
      })
    ),
  };

  const doc = {
    numPages,
    getPage: vi.fn(() => Promise.resolve(mockPage)),
  };

  return {
    doc,
    mockPage,
    renderCancel,
    loadingTask: {
      promise: Promise.resolve(doc),
      destroy: vi.fn(),
    },
  };
}

describe('PdfViewer Accessibility', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockTextLayerInstances.length = 0;
    mockTextLayerRender.mockImplementation(function (this: any) {
      const items = this?.textContentSource?.items ?? [];
      for (const item of items) {
        if (item.str) {
          const span = document.createElement('span');
          span.textContent = item.str;
          this.container.appendChild(span);
        }
      }
      return Promise.resolve();
    });

    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(
      {} as unknown as CanvasRenderingContext2D
    );
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('renders PDF text layer, sets --scale-factor, and hides canvas with aria-hidden="true"', async () => {
    const { loadingTask, mockPage } = createMockPdfDoc({
      numPages: 3,
      textItems: [{ str: 'Algorithms Midterm Review' }],
    });
    mockGetDocument.mockReturnValue(loadingTask);

    const { container } = render(<PdfViewer data={new Uint8Array([37, 80, 68, 70])} />);

    await waitFor(() => {
      expect(screen.getByText('Algorithms Midterm Review')).toBeInTheDocument();
      const canvas = container.querySelector('canvas');
      expect(canvas).not.toBeNull();
      expect(canvas).toHaveAttribute('aria-hidden', 'true');
    });

    expect(mockPage.getTextContent).toHaveBeenCalledTimes(1);
    expect(mockTextLayerInstances).toHaveLength(1);
    expect(mockTextLayerRender).toHaveBeenCalledTimes(1);

    const canvas = container.querySelector('canvas');
    expect(canvas).not.toBeNull();

    const textLayer = container.querySelector('.textLayer');
    expect(textLayer).not.toBeNull();
    expect(textLayer?.textContent).toContain('Algorithms Midterm Review');

    const pageWrapper = canvas!.parentElement as HTMLElement;
    expect(pageWrapper.className).toContain('relative');
    expect(pageWrapper.style.getPropertyValue('--scale-factor')).toBe('1.2');
    expect(pageWrapper.style.width).toBe('720px');
    expect(pageWrapper.style.height).toBe('960px');
  });

  it('exposes a polite fallback label when a scanned PDF page has no selectable text', async () => {
    const { loadingTask } = createMockPdfDoc({
      numPages: 2,
      textItems: [],
    });
    mockGetDocument.mockReturnValue(loadingTask);

    const { container } = render(<PdfViewer data={new Uint8Array([37, 80, 68, 70])} />);

    await waitFor(() => {
      expect(
        screen.getByText(/Page 1 of 2: No selectable text available on this page\./i)
      ).toBeInTheDocument();
    });

    const fallback = screen.getByText(/Page 1 of 2: No selectable text available on this page\./i);
    expect(fallback).toHaveAttribute('role', 'status');
    expect(fallback).toHaveAttribute('aria-live', 'polite');

    const canvas = container.querySelector('canvas');
    expect(canvas).not.toHaveAttribute('aria-hidden', 'true');
    expect(canvas).toHaveAttribute('role', 'img');
  });

  it('cancels active renderTask and TextLayer on page navigation and unmount', async () => {
    const renderCancel = vi.fn();
    const { loadingTask } = createMockPdfDoc({
      numPages: 3,
      textItems: [{ str: 'Slide Text' }],
      onPageRenderCancel: renderCancel,
    });
    mockGetDocument.mockReturnValue(loadingTask);

    const { container, unmount } = render(<PdfViewer data={new Uint8Array([37, 80, 68, 70])} />);

    await waitFor(() => {
      expect(screen.getByText('Slide Text')).toBeInTheDocument();
      expect(container.querySelector('canvas')).toHaveAttribute('aria-hidden', 'true');
    });

    const nextBtn = screen.getByRole('button', { name: 'Next page' });
    fireEvent.click(nextBtn);

    await waitFor(() => {
      expect(screen.getByText('Page 2 of 3')).toBeInTheDocument();
      expect(container.querySelector('canvas')).toHaveAttribute('aria-hidden', 'true');
    });

    expect(renderCancel).toHaveBeenCalled();
    expect(mockTextLayerCancel).toHaveBeenCalled();

    const cancelCountBeforeUnmount = mockTextLayerCancel.mock.calls.length;
    unmount();
    expect(mockTextLayerCancel.mock.calls.length).toBeGreaterThan(cancelCountBeforeUnmount);
  });

  it('labels all toolbar buttons, hides decorative icons, and exposes focusable scroll region and live regions', async () => {
    const { loadingTask } = createMockPdfDoc({ numPages: 4 });
    mockGetDocument.mockReturnValue(loadingTask);

    render(<PdfViewer data={new Uint8Array([37, 80, 68, 70])} />);

    const prevBtn = screen.getByRole('button', { name: 'Previous page' });
    const nextBtn = screen.getByRole('button', { name: 'Next page' });
    const zoomOutBtn = screen.getByRole('button', { name: 'Zoom out' });
    const zoomInBtn = screen.getByRole('button', { name: 'Zoom in' });

    expect(prevBtn).toHaveAttribute('title', 'Previous page');
    expect(nextBtn).toHaveAttribute('title', 'Next page');
    expect(zoomOutBtn).toHaveAttribute('title', 'Zoom out');
    expect(zoomInBtn).toHaveAttribute('title', 'Zoom in');

    for (const btn of [prevBtn, nextBtn, zoomOutBtn, zoomInBtn]) {
      const icon = btn.querySelector('svg');
      expect(icon).not.toBeNull();
      expect(icon).toHaveAttribute('aria-hidden', 'true');
    }

    const viewerRegion = screen.getByRole('region', { name: 'PDF document viewer' });
    expect(viewerRegion).toHaveAttribute('tabindex', '0');
    viewerRegion.focus();
    expect(viewerRegion).toHaveFocus();

    await waitFor(() => {
      const pageStatus = screen.getByText('Page 1 of 4');
      expect(pageStatus).toHaveAttribute('role', 'status');
      expect(pageStatus).toHaveAttribute('aria-live', 'polite');
    });
  });

  it('exposes polite status for loading state and alert role for error state', () => {
    const { rerender } = render(<PdfViewer data={null} isLoading={true} />);

    const loadingText = screen.getByText('Loading PDF from the swarm...');
    const loadingStatus = loadingText.closest('[role="status"]');
    expect(loadingStatus).not.toBeNull();
    expect(loadingStatus).toHaveAttribute('aria-live', 'polite');

    rerender(<PdfViewer data={null} isLoading={false} />);

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent('No PDF data provided');
  });
});

describe('MarkdownEditor Accessibility', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('renders a semantic h2 heading, labeled textarea with visible focus ring, and focusable preview region', () => {
    render(<MarkdownEditor initialContent="# Class Notes\n\nHello world" />);

    const heading = screen.getByRole('heading', { level: 2, name: 'Markdown Editor' });
    expect(heading).toBeInTheDocument();

    const textarea = screen.getByRole('textbox', { name: 'Markdown note editor' });
    expect(textarea.tagName).toBe('TEXTAREA');
    expect(textarea.className).toContain('focus:ring-2');
    expect(textarea.className).toContain('focus:ring-inset');
    expect(textarea.className).not.toContain('focus:ring-0');

    const preview = screen.getByRole('region', { name: 'Markdown preview' });
    expect(preview).toHaveAttribute('tabindex', '0');
    expect(preview.className).toContain('focus-visible:ring-2');
    preview.focus();
    expect(preview).toHaveFocus();
  });

  it('uses plain text labels when editing a .txt file', () => {
    render(<MarkdownEditor fileName="readme.txt" initialContent="Plain notes" />);

    expect(screen.getByRole('textbox', { name: 'Plain text note editor' })).toBeInTheDocument();
    expect(screen.getByRole('region', { name: 'Plain text preview' })).toHaveAttribute('tabindex', '0');
  });

  it('keeps a persistent role="status" aria-live="polite" region across save state changes', async () => {
    vi.useFakeTimers();
    const onSave = vi.fn().mockResolvedValue(undefined);

    render(<MarkdownEditor initialContent="Initial" onSave={onSave} />);

    const statusRegion = screen.getByRole('status');
    expect(statusRegion).toHaveAttribute('aria-live', 'polite');
    expect(statusRegion).toHaveTextContent('Saved');

    const textarea = screen.getByRole('textbox', { name: 'Markdown note editor' });
    fireEvent.change(textarea, { target: { value: 'Updated content' } });

    expect(screen.getByRole('status')).toBe(statusRegion);
    expect(statusRegion).toHaveTextContent('Unsaved changes');

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });

    expect(onSave).toHaveBeenCalledWith('Updated content');
    expect(screen.getByRole('status')).toBe(statusRegion);
    expect(statusRegion).toHaveTextContent('Saved');
  });
});
