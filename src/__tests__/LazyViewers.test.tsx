import React, { lazy, Suspense } from 'react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, waitFor, act } from '@testing-library/react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { ViewerErrorBoundary } from '../components/Viewers/ViewerErrorBoundary';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

let resolvePdfModule: (() => void) | null = null;
let resolveMarkdownModule: (() => void) | null = null;
let pdfModuleLoaded = false;
let markdownModuleLoaded = false;

vi.mock('../components/Viewers/PdfViewer', async () => {
  if (resolvePdfModule !== null) {
    await new Promise<void>((resolve) => {
      const prev = resolvePdfModule;
      resolvePdfModule = () => {
        prev?.();
        resolve();
      };
    });
  }
  pdfModuleLoaded = true;
  return {
    PdfViewer: ({
      fileName,
      isLoading,
      loadError,
      onRetry,
      onDownload,
      onOpenExternal,
      onClose,
    }: {
      data: Uint8Array | null;
      fileName?: string;
      isLoading?: boolean;
      loadError?: string | null;
      onRetry?: () => void;
      onDownload?: () => void;
      onOpenExternal?: () => void;
      onClose?: () => void;
    }) => (
      <div
        data-testid="mock-pdf-viewer"
        data-loading={String(Boolean(isLoading))}
        data-filename={fileName ?? ''}
        data-load-error={loadError ?? ''}
      >
        <span>PDF Viewer Ready</span>
        {fileName && <span>PDF File: {fileName}</span>}
        {loadError && <span>PDF Error: {loadError}</span>}
        {onRetry && (
          <button type="button" onClick={onRetry}>
            Retry PDF
          </button>
        )}
        {onDownload && (
          <button type="button" onClick={onDownload}>
            Download PDF
          </button>
        )}
        {onOpenExternal && (
          <button type="button" onClick={onOpenExternal}>
            Open External PDF
          </button>
        )}
        {onClose && (
          <button type="button" onClick={onClose}>
            Close PDF
          </button>
        )}
      </div>
    ),
  };
});

vi.mock('../components/Viewers/MarkdownEditor', async () => {
  if (resolveMarkdownModule !== null) {
    await new Promise<void>((resolve) => {
      const prev = resolveMarkdownModule;
      resolveMarkdownModule = () => {
        prev?.();
        resolve();
      };
    });
  }
  markdownModuleLoaded = true;
  return {
    MarkdownEditor: ({ fileName, onClose }: { fileName?: string; onClose?: () => void }) => (
      <div data-testid="mock-markdown-editor">
        <span>Markdown Editor: {fileName}</span>
        {onClose && (
          <button type="button" onClick={onClose}>
            Close Markdown
          </button>
        )}
      </div>
    ),
  };
});

function createDefaultInvokeMock(blobs: Array<Record<string, unknown>> = []) {
  return async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case 'get_setting':
        if (args?.key === 'onboarding_complete') return 'true';
        if (args?.key === 'update_pending') return 'false';
        return null;
      case 'check_app_update':
        return {
          current_version: '0.1.64',
          version: '0.1.64',
          notes: '',
          download_size_bytes: 0,
          is_pending: false,
          update_available: false,
        };
      case 'get_storage_stats':
        return {
          used_bytes: 1024,
          quota_bytes: 1024 * 1024 * 1024,
          pinned_bytes: 512,
          peer_count: 2,
          full_mirror: false,
          upload_bytes_per_sec: 0,
          download_bytes_per_sec: 0,
          is_online: true,
          relay_connected: true,
        };
      case 'get_node_id':
        return 'a'.repeat(64);
      case 'get_node_ticket':
        return 'node-ticket-abc';
      case 'get_node_addr':
        return '127.0.0.1:4433';
      case 'get_rendezvous_topic':
        return 'p2pstud-open-swarm';
      case 'list_peers':
        return [{ node_id: 'b'.repeat(64), relay_url: 'https://relay.example/' }];
      case 'get_connection_status':
        return {
          is_online: true,
          peer_count: 2,
          relay_connected: true,
          relay_url: 'https://relay.example/',
        };
      case 'get_network_profile':
        return {
          profile: 'trusted',
          ssid: 'HomeWiFi',
          lecture_throttle_active: false,
          override_active: 'auto',
          background_cap_bps: 0,
          is_known_network: true,
        };
      case 'list_ssid_rules':
      case 'list_network_databases':
      case 'get_sole_seed_files':
      case 'list_custom_folders':
        return [];
      case 'get_app_settings':
        return {
          relay_url: 'https://relay.example/',
          cache_limit_bytes: 1024 * 1024 * 1024,
          full_mirror: false,
          network_secret: '',
        };
      case 'list_files':
        return blobs;
      case 'read_file_bytes':
        return [37, 80, 68, 70, 45, 49, 46, 52]; // "%PDF-1.4"
      default:
        return null;
    }
  };
}

describe('ViewerErrorBoundary', () => {
  let consoleErrorSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
  });

  afterEach(() => {
    consoleErrorSpy.mockRestore();
  });

  it('catches chunk load failures, allows retry recovery, and supports Return to Explorer', async () => {
    let shouldFail = true;
    const onClose = vi.fn();

    function createLazyComponent() {
      return lazy(() => {
        if (shouldFail) {
          return Promise.reject(new Error('Failed to fetch dynamically imported module'));
        }
        return Promise.resolve({
          default: () => <div data-testid="recovered-viewer">Loaded OK</div>,
        });
      });
    }

    function Harness() {
      const [attempt, setAttempt] = React.useState(0);
      const LazyComp = React.useMemo(() => createLazyComponent(), [attempt]);
      return (
        <ViewerErrorBoundary
          viewerName="PDF viewer"
          resetKey={attempt}
          onRetry={() => {
            shouldFail = false;
            setAttempt((a) => a + 1);
          }}
          onClose={onClose}
        >
          <Suspense fallback={<div>Loading...</div>}>
            <LazyComp />
          </Suspense>
        </ViewerErrorBoundary>
      );
    }

    render(<Harness />);

    expect(await screen.findByRole('alert')).toBeInTheDocument();
    expect(screen.getByText('Could not load PDF viewer')).toBeInTheDocument();
    expect(screen.getByText('Failed to fetch dynamically imported module')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /Return to Explorer/i }));
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: /Retry/i }));
    expect(await screen.findByTestId('recovered-viewer')).toBeInTheDocument();
  });
});

describe('Lazy-loaded viewers in App', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resolvePdfModule = null;
    resolveMarkdownModule = null;
    pdfModuleLoaded = false;
    markdownModuleLoaded = false;
    vi.mocked(listen).mockResolvedValue(() => {});
  });

  it('does not load PdfViewer or MarkdownEditor chunks on initial explorer mount', async () => {
    vi.mocked(invoke).mockImplementation(createDefaultInvokeMock() as any);
    const { default: App } = await import('../App');

    render(<App />);
    await waitFor(() => {
      expect(screen.getAllByText('Default Network (Open Swarm)').length).toBeGreaterThan(0);
    });

    expect(pdfModuleLoaded).toBe(false);
    expect(markdownModuleLoaded).toBe(false);
  });

  it('shows Suspense fallback while PdfViewer loads, then renders PdfViewer, and cleans up on rapid switch back to explorer', async () => {
    vi.resetModules();
    vi.mocked(listen).mockResolvedValue(() => {});
    vi.mocked(invoke).mockImplementation(
      createDefaultInvokeMock([
        {
          hash: 'pdfhash123',
          name: 'lecture1.pdf',
          size_bytes: 2048,
          last_accessed_at: Math.floor(Date.now() / 1000),
          is_pinned: false,
          owner_node_id: 'a'.repeat(64),
          is_cached: true,
        },
        {
          hash: 'mdhash456',
          name: 'notes.md',
          size_bytes: 512,
          last_accessed_at: Math.floor(Date.now() / 1000),
          is_pinned: false,
          owner_node_id: 'a'.repeat(64),
          is_cached: true,
        },
      ]) as any
    );

    // Pause both dynamic imports until we explicitly release them
    resolvePdfModule = () => {};
    resolveMarkdownModule = () => {};

    const { default: App } = await import('../App');
    render(<App />);

    const pdfEntry = await screen.findByText('lecture1.pdf');
    fireEvent.click(pdfEntry);

    // Suspense fallback should be visible while PdfViewer chunk is pending
    expect(await screen.findByText('Loading PDF viewer...')).toBeInTheDocument();

    // Switch rapidly back to explorer before the chunk resolves
    const nav = screen.getByRole('navigation', { name: 'Workspace navigation' });
    fireEvent.click(nav.querySelector('button[title*="Active workspace"]')!);

    // Explorer is back; resolve the pending PDF chunk and verify no stale viewer appears
    await act(async () => {
      resolvePdfModule?.();
      resolvePdfModule = null;
      await Promise.resolve();
    });

    expect(screen.queryByTestId('mock-pdf-viewer')).not.toBeInTheDocument();
    expect(await screen.findByText('notes.md')).toBeInTheDocument();

    // Open Markdown note, observe Suspense fallback, then resolve chunk and verify it renders
    fireEvent.click(screen.getByText('notes.md'));
    expect(await screen.findByText('Loading Markdown editor...')).toBeInTheDocument();

    await act(async () => {
      resolveMarkdownModule?.();
      resolveMarkdownModule = null;
      await Promise.resolve();
    });

    expect(await screen.findByTestId('mock-markdown-editor')).toBeInTheDocument();
    expect(screen.getByText('Markdown Editor: notes.md')).toBeInTheDocument();
  });

  it('passes fileName, loadError, onRetry, onDownload, and onOpenExternal to LazyPdfViewer on peer read failure', async () => {
    vi.resetModules();
    vi.mocked(listen).mockResolvedValue(() => {});

    let readAttempts = 0;
    const baseInvoke = createDefaultInvokeMock([
      {
        hash: 'pdfhash999',
        name: 'CS101_Week04.pdf',
        size_bytes: 4096,
        last_accessed_at: Math.floor(Date.now() / 1000),
        is_pinned: false,
        owner_node_id: 'a'.repeat(64),
        is_cached: false,
      },
    ]);

    const consoleErrorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    vi.mocked(invoke).mockImplementation((async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'read_file_bytes') {
        readAttempts += 1;
        if (readAttempts === 1) {
          throw new Error('No peers online');
        }
        return [37, 80, 68, 70, 45, 49, 46, 52];
      }
      if (cmd === 'pick_file_save_dialog') {
        return '/tmp/CS101_Week04.pdf';
      }
      if (cmd === 'export_file' || cmd === 'open_file_with_default_app') {
        return '/tmp/CS101_Week04.pdf';
      }
      return baseInvoke(cmd, args);
    }) as any);

    const { default: App } = await import('../App');
    render(<App />);

    const pdfEntry = await screen.findByText('CS101_Week04.pdf');
    fireEvent.click(pdfEntry);

    const viewer = await screen.findByTestId('mock-pdf-viewer');
    await waitFor(() => {
      expect(viewer).toHaveAttribute('data-filename', 'CS101_Week04.pdf');
      expect(viewer.getAttribute('data-load-error')).toContain('Could not open "CS101_Week04.pdf"');
    });

    fireEvent.click(screen.getByRole('button', { name: 'Download PDF' }));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith('pick_file_save_dialog', { defaultName: 'CS101_Week04.pdf' });
      expect(invoke).toHaveBeenCalledWith('export_file', {
        hash: 'pdfhash999',
        destPath: '/tmp/CS101_Week04.pdf',
      });
    });

    fireEvent.click(screen.getByRole('button', { name: 'Open External PDF' }));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith('open_file_with_default_app', {
        hash: 'pdfhash999',
        fileName: 'CS101_Week04.pdf',
      });
    });

    fireEvent.click(screen.getByRole('button', { name: 'Retry PDF' }));
    await waitFor(() => {
      expect(readAttempts).toBe(2);
      expect(viewer).toHaveAttribute('data-load-error', '');
    });

    consoleErrorSpy.mockRestore();
  });
});
