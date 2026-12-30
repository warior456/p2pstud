import { render, screen, fireEvent, waitFor, within } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import App from '../App';
import { setupTauriMock, MockBlobRecord } from './test-utils/tauriMock';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

const BASE_FILES: MockBlobRecord[] = [
  {
    hash: '1111111111111111111111111111111111111111111111111111111111111111',
    name: 'lecture1.pdf',
    size_bytes: 2048,
    last_accessed_at: 1700000000,
    is_pinned: false,
    owner_node_id: null,
    is_cached: false,
    is_quarantined: false,
  },
  {
    hash: '2222222222222222222222222222222222222222222222222222222222222222',
    name: 'infected.pdf',
    size_bytes: 1024,
    last_accessed_at: 1700000001,
    is_pinned: false,
    owner_node_id: null,
    is_cached: false,
    is_quarantined: true,
    quarantine_report_count: 5,
  },
  {
    hash: '3333333333333333333333333333333333333333333333333333333333333333',
    name: 'installer.exe',
    size_bytes: 4096,
    last_accessed_at: 1700000002,
    is_pinned: false,
    owner_node_id: null,
    is_cached: false,
    is_quarantined: false,
  },
];

describe('App core workflows', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  describe('handleBatchDownload (AUDIT-50 quarantine & dangerous-extension guards)', () => {
    it('skips all-quarantined batch downloads and shows quarantine safety toast without invoking download', async () => {
      const { invokeMock } = setupTauriMock({ files: BASE_FILES });
      render(<App />);

      const quarantinedCheckbox = await screen.findByLabelText('Select infected.pdf');
      fireEvent.click(quarantinedCheckbox);

      fireEvent.click(screen.getByTitle('Download selected files'));

      await waitFor(() => {
        expect(
          screen.getByText('Skipped 1 quarantined file(s) during batch download for safety.')
        ).toBeInTheDocument();
      });

      expect(invokeMock).not.toHaveBeenCalledWith(
        'download_file_to_downloads',
        expect.anything()
      );
    });

    it('downloads only safe files in a mixed batch and reports skipped quarantined count in toast', async () => {
      let resolveDownload!: (path: string) => void;
      const downloadPromise = new Promise<string>((resolve) => {
        resolveDownload = resolve;
      });

      const { invokeMock } = setupTauriMock({
        files: BASE_FILES,
        handlers: {
          download_file_to_downloads: () => downloadPromise,
        },
      });

      render(<App />);

      fireEvent.click(await screen.findByLabelText('Select lecture1.pdf'));
      fireEvent.click(screen.getByLabelText('Select infected.pdf'));

      fireEvent.click(screen.getByTitle('Download selected files'));

      await waitFor(() => {
        expect(
          screen.getByText('Starting download of 1 file(s) (skipped 1 quarantined)...')
        ).toBeInTheDocument();
      });

      expect(screen.getByText('Downloading...')).toBeInTheDocument();
      expect(screen.queryByText('25%')).not.toBeInTheDocument();

      resolveDownload('/Users/student/Downloads/lecture1.pdf');

      await waitFor(() => {
        expect(
          screen.getByText('Saved "lecture1.pdf" to /Users/student/Downloads/lecture1.pdf')
        ).toBeInTheDocument();
      });

      const downloadCalls = invokeMock.mock.calls.filter(
        ([cmd]) => cmd === 'download_file_to_downloads'
      );
      expect(downloadCalls).toHaveLength(1);
      expect(downloadCalls[0][1]).toEqual({
        hash: BASE_FILES[0].hash,
        fileName: 'lecture1.pdf',
      });
    });

    it('cancels batch download when user rejects dangerous-extension confirmation prompt', async () => {
      const { invokeMock } = setupTauriMock({ files: BASE_FILES });

      render(<App />);

      fireEvent.click(await screen.findByLabelText('Select lecture1.pdf'));
      fireEvent.click(screen.getByLabelText('Select installer.exe'));

      fireEvent.click(screen.getByTitle('Download selected files'));

      const dialog = await screen.findByRole('alertdialog', {
        name: /Security Warning: Executable or Macro Files/i,
      });
      expect(dialog).toHaveTextContent('installer.exe');
      fireEvent.click(screen.getByRole('button', { name: /^Cancel$/i }));

      expect(invokeMock).not.toHaveBeenCalledWith(
        'download_file_to_downloads',
        expect.anything()
      );
    });
  });

  describe('Sole-seed and pending-update quit handling', () => {
    it('exits immediately without modal when no sole seeds and no update are pending (button & event)', async () => {
      const { invokeMock, emitEvent } = setupTauriMock({
        soleSeeds: [],
        settings: { update_pending: 'false' },
      });

      render(<App />);
      await screen.findByText('P2P Shared Cloud');

      // Header quit button path (handleRequestQuit)
      fireEvent.click(screen.getByTitle('Quit or Minimize P2P Workspace'));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('confirm_app_exit', { installUpdate: false });
      });
      expect(screen.queryByText('Sole Seed Shutdown Warning')).not.toBeInTheDocument();
      expect(screen.queryByText('Update Ready to Install')).not.toBeInTheDocument();

      // Backend app-quit-requested event path
      invokeMock.mockClear();
      await emitEvent('app-quit-requested');

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('confirm_app_exit', { installUpdate: false });
      });
    });

    it('opens sole-seed warning modal and supports Minimize to Tray and Quit Anyway', async () => {
      const { invokeMock } = setupTauriMock({
        soleSeeds: [
          { hash: 'aaa', name: 'rare1.pdf', size_bytes: 1000 },
          { hash: 'bbb', name: 'rare2.pdf', size_bytes: 2000 },
        ],
        settings: { update_pending: 'false' },
      });

      render(<App />);
      await screen.findByText('P2P Shared Cloud');

      fireEvent.click(screen.getByTitle('Quit or Minimize P2P Workspace'));

      expect(await screen.findByText('Sole Seed Shutdown Warning')).toBeInTheDocument();
      expect(
        screen.getByText(/ONLY active online seed for 2 course file\(s\)/i)
      ).toBeInTheDocument();

      // Minimize to Tray action
      fireEvent.click(screen.getByRole('button', { name: 'Minimize to Tray' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('hide_main_window');
      });

      // Re-open modal and confirm Quit Anyway
      fireEvent.click(screen.getByTitle('Quit or Minimize P2P Workspace'));
      expect(await screen.findByText('Sole Seed Shutdown Warning')).toBeInTheDocument();

      fireEvent.click(screen.getByRole('button', { name: 'Quit Anyway' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('confirm_app_exit', { installUpdate: false });
      });
    });

    it('opens pending update modal on app-quit-requested and handles Install & Restart vs Quit Without Installing', async () => {
      const { invokeMock, emitEvent } = setupTauriMock({
        soleSeeds: [],
        settings: { update_pending: 'true' },
      });

      render(<App />);
      await screen.findByText('P2P Shared Cloud');

      await emitEvent('app-quit-requested');

      expect(await screen.findByText('Update Ready to Install')).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: 'Install & Restart' }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('confirm_app_exit', { installUpdate: true });
      });

      // Trigger again and choose Quit Without Installing
      await emitEvent('app-quit-requested');
      expect(await screen.findByText('Update Ready to Install')).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: 'Quit Without Installing' }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('confirm_app_exit', { installUpdate: false });
      });
    });

    it('switches back to Explorer view and highlights sole-seed files when clicking Show Files from Settings', async () => {
      setupTauriMock({
        files: [BASE_FILES[0]],
        soleSeeds: [
          {
            hash: BASE_FILES[0].hash,
            name: BASE_FILES[0].name!,
            size_bytes: BASE_FILES[0].size_bytes,
          },
        ],
      });

      render(<App />);
      await screen.findByText('lecture1.pdf');

      // Navigate to Settings view so Explorer is no longer mounted
      const nav = screen.getByRole('navigation', { name: 'Workspace navigation' });
      fireEvent.click(within(nav).getByRole('button', { name: /^Settings$/i }));
      expect(await screen.findByRole('heading', { name: /Settings/i })).toBeInTheDocument();
      expect(screen.queryByText('lecture1.pdf')).not.toBeInTheDocument();

      // Click "Show Files" on SoleSeedBanner -> must switch back to Explorer and select the sole-seed file
      fireEvent.click(await screen.findByRole('button', { name: 'Show Files' }));

      const checkbox = (await screen.findByLabelText('Select lecture1.pdf')) as HTMLInputElement;
      await waitFor(() => {
        expect(checkbox.checked).toBe(true);
      });
      expect(
        screen.getByText(/Showing Sole-Seed Files across all folders/i)
      ).toBeInTheDocument();
    });
  });
});
