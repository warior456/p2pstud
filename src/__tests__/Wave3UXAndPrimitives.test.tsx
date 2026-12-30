import { render, screen, fireEvent, waitFor, within, act } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import App from '../App';
import { MarkdownEditor } from '../components/Viewers/MarkdownEditor';
import { SoftwareUpdatesCard } from '../components/Settings/BackupSettings';
import { setupTauriMock, type MockBlobRecord } from './test-utils/tauriMock';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

const invokeMock = vi.mocked(invoke);

const WAVE3_FILES: MockBlobRecord[] = [
  {
    hash: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
    name: 'diagram.png',
    size_bytes: 1024,
    last_accessed_at: 1700000000,
    is_pinned: true,
    owner_node_id: 'node-self-1234',
    is_cached: true,
    is_quarantined: false,
  },
  {
    hash: 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
    name: 'scores.csv',
    size_bytes: 512,
    last_accessed_at: 1700000001,
    is_pinned: true,
    owner_node_id: 'node-self-1234',
    is_cached: true,
    is_quarantined: false,
  },
  {
    hash: 'cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
    name: 'syllabus.docx',
    size_bytes: 4096,
    last_accessed_at: 1700000002,
    is_pinned: false,
    owner_node_id: 'node-self-1234',
    is_cached: true,
    is_quarantined: false,
  },
  {
    hash: 'dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd',
    name: 'CourseA/sole_note.pdf',
    size_bytes: 2048,
    last_accessed_at: 1700000003,
    is_pinned: true,
    owner_node_id: 'node-self-1234',
    is_cached: true,
    is_quarantined: false,
  },
  {
    hash: 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee',
    name: 'CourseB/scheduled_delete.pdf',
    size_bytes: 3072,
    last_accessed_at: 1700000004,
    is_pinned: false,
    owner_node_id: 'node-other-9999',
    is_cached: false,
    is_quarantined: false,
    deletion_scheduled_at: Math.floor(Date.now() / 1000) + 86400,
    delete_votes: ['peer-1', 'peer-2', 'peer-3'],
    keep_votes: [],
  },
];

describe('Wave 3 UX & Primitives Regression Suite', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  describe('3.6 Update flows preserve sole-seed warnings and surface errors', () => {
    it('shows sole-seed warning inside quit modal when update-and-restart detects sole-seed files', async () => {
      const { invokeMock: mock, emitEvent } = setupTauriMock({
        files: WAVE3_FILES,
        soleSeeds: [
          {
            hash: WAVE3_FILES[3].hash,
            name: 'CourseA/sole_note.pdf',
            size_bytes: 2048,
          },
        ],
        handlers: {
          download_app_update: () => undefined,
          install_app_update: () => undefined,
        },
      });

      render(<App />);
      await screen.findByText('diagram.png');

      await act(async () => {
        emitEvent('update-available', {
          update_available: true,
          current_version: '0.3.2',
          version: '0.4.0',
          notes: 'Wave 3 improvements',
          download_size_bytes: 1024 * 1024,
          is_pending: false,
        });
      });

      const updateNowBtn = await screen.findByRole('button', { name: /Update & Restart Now/i });
      fireEvent.click(updateNowBtn);

      const quitDialog = await screen.findByRole('alertdialog');
      expect(quitDialog).toHaveTextContent(/Update Ready to Install/i);
      expect(quitDialog).toHaveTextContent(/ONLY active online seed for 1 course file\(s\)/i);
      expect(mock).not.toHaveBeenCalledWith('install_app_update', expect.anything());
    });

    it('SoftwareUpdatesCard prompts before restarting when sole-seed files exist', async () => {
      setupTauriMock({
        soleSeeds: [
          {
            hash: 'sole-1',
            name: 'unique_exam.pdf',
            size_bytes: 1024,
          },
        ],
        updateInfo: {
          update_available: true,
          current_version: '0.3.2',
          version: '0.4.0',
          notes: 'Ready to install',
          download_size_bytes: 1024 * 1024,
          is_pending: true,
        },
        handlers: {
          install_app_update: () => undefined,
        },
      });

      render(<SoftwareUpdatesCard />);

      const installBtn = await screen.findByRole('button', { name: /Restart & Install Now/i });
      fireEvent.click(installBtn);

      const dialog = await screen.findByRole('alertdialog', { name: /Sole-Seed Warning Before Restart/i });
      expect(dialog).toHaveTextContent(/ONLY active online seed/i);
      expect(invokeMock).not.toHaveBeenCalledWith('install_app_update', expect.anything());

      fireEvent.click(within(dialog).getByRole('button', { name: /Cancel/i }));
      await waitFor(() => {
        expect(screen.queryByRole('alertdialog')).not.toBeInTheDocument();
      });
      expect(invokeMock).not.toHaveBeenCalledWith('install_app_update', expect.anything());
    });
  });

  describe('3.7 Inline study file viewers and MotW-safe Office opener', () => {
    it('opens ImageViewer for .png, CodePreviewViewer for .csv, and OfficeDocumentPreview for .docx', async () => {
      const csvBytes = Array.from(new TextEncoder().encode('Student,Score\nAlice,18\nBob,19'));
      const pngBytes = [137, 80, 78, 71, 13, 10, 26, 10];
      const createObjectURLSpy = vi.fn(() => 'blob:mock-image-url');
      const revokeObjectURLSpy = vi.fn();
      Object.defineProperty(URL, 'createObjectURL', {
        writable: true,
        configurable: true,
        value: createObjectURLSpy,
      });
      Object.defineProperty(URL, 'revokeObjectURL', {
        writable: true,
        configurable: true,
        value: revokeObjectURLSpy,
      });

      const { invokeMock: mock } = setupTauriMock({
        files: WAVE3_FILES,
        handlers: {
          read_file_bytes: (args) => {
            if (args?.hash === WAVE3_FILES[0].hash) return pngBytes;
            if (args?.hash === WAVE3_FILES[1].hash) return csvBytes;
            return [];
          },
          open_file_with_default_app: () => undefined,
        },
      });

      render(<App />);

      // 1. Open .png -> ImageViewer
      fireEvent.click(await screen.findByText('diagram.png'));
      const img = await screen.findByRole('img', { name: 'diagram.png' });
      expect(img).toHaveAttribute('src', 'blob:mock-image-url');
      fireEvent.click(screen.getByRole('button', { name: /^Close$/i }));

      // 2. Open .csv -> CodePreviewViewer with table rendering and Raw toggle
      fireEvent.click(await screen.findByText('scores.csv'));
      expect(await screen.findByText('Alice')).toBeInTheDocument();
      expect(screen.getByText('18')).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: /^Raw$/i }));
      expect(screen.getByText(/Student,Score/)).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: /^Close$/i }));

      // 3. Open .docx -> OfficeDocumentPreview with one-click MotW-safe opener
      fireEvent.click(await screen.findByText('syllabus.docx'));
      const openExternalBtn = await screen.findByRole('button', { name: /Open with System App/i });
      fireEvent.click(openExternalBtn);

      await waitFor(() => {
        expect(mock).toHaveBeenCalledWith('open_file_with_default_app', {
          hash: WAVE3_FILES[2].hash,
          fileName: 'syllabus.docx',
        });
      });
    });
  });

  describe('3.8 Explorer batch actions scope to visible rows and offset overlays', () => {
    it('excludes filtered-out selected rows from batch download and shifts OverlayStack upward', async () => {
      const { invokeMock: mock } = setupTauriMock({
        files: WAVE3_FILES,
        handlers: {
          download_file_to_downloads: () => 'C:\\Downloads\\ok',
        },
      });

      render(<App />);

      const pngBox = await screen.findByLabelText('Select diagram.png');
      const csvBox = await screen.findByLabelText('Select scores.csv');
      fireEvent.click(pngBox);
      fireEvent.click(csvBox);

      // OverlayStack should shift upward while batch bar is active
      expect(screen.getByTestId('overlay-stack').className).toContain('bottom-24');

      // Filter down so only diagram.png is visible
      const searchInput = screen.getByPlaceholderText(/Search/i);
      fireEvent.change(searchInput, { target: { value: 'diagram' } });

      await waitFor(() => {
        expect(screen.queryByText('scores.csv')).not.toBeInTheDocument();
      });

      // Batch count must show 1 visible file, not 2
      expect(screen.getByText('1 selected')).toBeInTheDocument();

      fireEvent.click(screen.getByTitle('Download selected files'));

      await waitFor(() => {
        expect(mock).toHaveBeenCalledWith('download_file_to_downloads', {
          hash: WAVE3_FILES[0].hash,
          fileName: 'diagram.png',
        });
      });
      expect(mock).not.toHaveBeenCalledWith('download_file_to_downloads', {
        hash: WAVE3_FILES[1].hash,
        fileName: 'scores.csv',
      });
    });
  });

  describe('3.10 Upload retry preserves original target folder prefix', () => {
    it('retries a failed upload into its original folder even after navigating elsewhere', async () => {
      let attempt = 0;
      const { invokeMock: mock } = setupTauriMock({
        files: WAVE3_FILES,
        handlers: {
          upload_file_bytes: (args) => {
            attempt += 1;
            if (attempt === 1) {
              throw new Error('Temporary disk busy');
            }
            return {
              hash: 'ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff',
              name: String(args?.name ?? 'notes.txt'),
              size_bytes: 5,
            };
          },
        },
      });

      const { container } = render(<App />);

      // Navigate into CourseA before uploading
      fireEvent.click(await screen.findByText('CourseA'));
      await screen.findByText('sole_note.pdf');

      const fileInput = container.querySelector('input[type="file"]:not([accept])') as HTMLInputElement;
      const file = new File(['hello'], 'notes.txt', { type: 'text/plain' });
      fireEvent.change(fileInput, { target: { files: [file] } });

      // Wait for first upload attempt to fail
      const retryBtn = await screen.findByRole('button', { name: 'Retry CourseA/notes.txt' });
      const firstUploadCalls = mock.mock.calls.filter(([cmd]) => cmd === 'upload_file_bytes');
      expect(firstUploadCalls).toHaveLength(1);
      expect((firstUploadCalls[0][2] as { headers?: Record<string, string> })?.headers?.['x-file-name']).toBe(
        encodeURIComponent('CourseA/notes.txt')
      );

      // Navigate back to root BEFORE clicking Retry
      fireEvent.click(screen.getByRole('button', { name: /^Back$/i }));
      await screen.findByText('diagram.png');

      // Click Retry -> must still upload to CourseA/notes.txt, NOT root notes.txt
      fireEvent.click(retryBtn);

      await waitFor(() => {
        const uploadCalls = mock.mock.calls.filter(([cmd]) => cmd === 'upload_file_bytes');
        expect(uploadCalls).toHaveLength(2);
        expect(
          (uploadCalls[1][2] as { headers?: Record<string, string> })?.headers?.['x-file-name']
        ).toBe(encodeURIComponent('CourseA/notes.txt'));
      });
    });
  });

  describe('3.11 Markdown editor error recovery and safe https:// link handling', () => {
    it('shows Retry Load and Retry Save banners on error and opens only https:// links externally', async () => {
      let loadAttempts = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'read_file_bytes') {
          loadAttempts += 1;
          if (loadAttempts === 1) {
            throw new Error('Peer offline');
          }
          return Array.from(
            new TextEncoder().encode(
              '[KU Leuven](https://kuleuven.be/study) [Insecure](http://example.com) [Bad](javascript:alert(1))'
            )
          );
        }
        if (cmd === 'open_external_url') {
          return undefined;
        }
        return undefined;
      });

      const onSave = vi
        .fn()
        .mockRejectedValueOnce(new Error('Disk full'))
        .mockResolvedValueOnce('newhash123');

      render(
        <MarkdownEditor
          hash="md-hash-1"
          fileName="notes.md"
          onSave={onSave}
        />
      );

      // 1. Load error banner + Retry Load
      expect(await screen.findByText(/Could not load "notes\.md": Peer offline/i)).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: /Retry Load/i }));

      // 2. Preview renders safe https link and routes click to open_external_url
      const safeLink = await screen.findByRole('link', { name: 'KU Leuven' });
      fireEvent.click(safeLink);
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('open_external_url', {
          url: 'https://kuleuven.be/study',
        });
      });

      // 3. Insecure http:// link is blocked and never invokes open_external_url
      invokeMock.mockClear();
      const insecureLink = screen.getByRole('link', { name: 'Insecure' });
      fireEvent.click(insecureLink);
      expect(invokeMock).not.toHaveBeenCalledWith('open_external_url', expect.anything());
      expect(
        await screen.findByText(/Blocked unsafe or non-HTTPS link/i)
      ).toBeInTheDocument();

      // 4. Save error banner + Retry Save
      const editor = screen.getByRole('textbox', { name: /Markdown note editor/i });
      fireEvent.change(editor, { target: { value: '# Updated note' } });

      expect(
        await screen.findByText(/Failed to save changes: Disk full/i, {}, { timeout: 3000 })
      ).toBeInTheDocument();

      fireEvent.click(screen.getByRole('button', { name: /Retry Save/i }));
      await waitFor(() => {
        expect(onSave).toHaveBeenCalledTimes(2);
      });
      await waitFor(() => {
        expect(screen.queryByText(/Failed to save changes/i)).not.toBeInTheDocument();
      });
    });
  });

  describe('3.12 Alert banner shortcuts open accurate views', () => {
    it('SoleSeedBanner clears search/filters and reveals subfolder sole-seed files', async () => {
      setupTauriMock({
        files: WAVE3_FILES.filter((f) => !f.deletion_scheduled_at),
        soleSeeds: [
          {
            hash: WAVE3_FILES[3].hash,
            name: 'CourseA/sole_note.pdf',
            size_bytes: 2048,
          },
        ],
      });

      render(<App />);
      await screen.findByText('diagram.png');

      // Type a search query that hides everything first
      const searchInput = screen.getByPlaceholderText(/Search/i);
      fireEvent.change(searchInput, { target: { value: 'zzzz-no-match' } });

      const viewSoleBtn = await screen.findByRole('button', { name: /Show Files/i });
      fireEvent.click(viewSoleBtn);

      // Should clear search and reveal the subfolder sole-seed file immediately
      expect(await screen.findByText(/Showing Sole-Seed Files across all folders/i)).toBeInTheDocument();
      expect(await screen.findByText('CourseA/sole_note.pdf')).toBeInTheDocument();
      expect(screen.queryByText('diagram.png')).not.toBeInTheDocument();

      // Clear chip restores normal view
      fireEvent.click(screen.getByRole('button', { name: /Show All Files/i }));
      expect(await screen.findByText('diagram.png')).toBeInTheDocument();
    });

    it('Pending Community Deletion banner Review Files shortcut surfaces subfolder scheduled deletions', async () => {
      setupTauriMock({
        files: WAVE3_FILES,
        soleSeeds: [],
      });

      render(<App />);
      await screen.findByText('diagram.png');

      // Pending deletion file lives inside CourseB/, yet root banner detects it and offers Review Files
      const reviewBtn = await screen.findByRole('button', { name: /Review Files/i });
      fireEvent.click(reviewBtn);

      expect(
        await screen.findByText(/Reviewing Pending Community Deletion Files/i)
      ).toBeInTheDocument();
      expect(await screen.findByText('CourseB/scheduled_delete.pdf')).toBeInTheDocument();
      expect(screen.queryByText('diagram.png')).not.toBeInTheDocument();
    });
  });
});
