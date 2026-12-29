import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import App from '../App';
import { FileTree } from '../components/Explorer/FileTree';
import { setupTauriMock, MockBlobRecord } from './test-utils/tauriMock';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

function isRawBinaryPayload(value: unknown): value is ArrayBuffer | Uint8Array {
  return (
    ArrayBuffer.isView(value) ||
    Object.prototype.toString.call(value) === '[object ArrayBuffer]'
  );
}

function toUint8Array(value: unknown): Uint8Array {
  if (value instanceof Uint8Array) return value;
  if (ArrayBuffer.isView(value)) {
    return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  }
  return new Uint8Array(value as ArrayBuffer);
}

function expectNoBinaryArrayFromExpansion(spy: { mock: { calls: unknown[][] } }) {
  const binaryCalls = spy.mock.calls.filter(
    ([arg]) => ArrayBuffer.isView(arg) || Object.prototype.toString.call(arg) === '[object ArrayBuffer]'
  );
  expect(binaryCalls).toHaveLength(0);
}

function createFileWithBytes(name: string, content: string, type = 'application/octet-stream'): File {
  const file = new File([content], name, { type });
  const encoded = new TextEncoder().encode(content);
  Object.defineProperty(file, 'arrayBuffer', {
    value: async () =>
      encoded.buffer.slice(encoded.byteOffset, encoded.byteOffset + encoded.byteLength),
  });
  return file;
}

const FOLDER_FILES: MockBlobRecord[] = [
  {
    hash: '1'.repeat(64),
    name: 'CS101/lecture1.pdf',
    size_bytes: 2048,
    last_accessed_at: 1700000000,
    is_pinned: false,
    owner_node_id: 'a'.repeat(64),
    is_cached: true,
    is_quarantined: false,
  },
];

describe('App upload, drag-and-drop, and ZIP archive workflows', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  describe('handleTriggerUpload and handleUploadSelectedFiles', () => {
    it('uploads files selected from native pick_files_dialog via upload_file_path', async () => {
      const { invokeMock } = setupTauriMock({
        handlers: {
          pick_files_dialog: () => [
            { path: '/tmp/syllabus.pdf', name: 'syllabus.pdf', size_bytes: 4096 },
          ],
          upload_file_path: () => 'hash-syllabus',
        },
      });

      render(<App />);
      await screen.findByText('P2P Shared Cloud');

      fireEvent.click(screen.getAllByRole('button', { name: /Upload File/i })[0]);

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('upload_file_path', {
          filePath: '/tmp/syllabus.pdf',
          targetName: 'syllabus.pdf',
        });
      });

      expect(invokeMock).toHaveBeenCalledWith('pick_files_dialog');
    });

    it('falls back to clicking the hidden file input when pick_files_dialog fails', async () => {
      const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
      setupTauriMock({
        handlers: {
          pick_files_dialog: () => Promise.reject(new Error('Dialog unavailable')),
        },
      });

      const { container } = render(<App />);
      await screen.findByText('P2P Shared Cloud');

      const fileInputs = container.querySelectorAll('input[type="file"]');
      const fileInput = fileInputs[0] as HTMLInputElement;
      const clickSpy = vi.spyOn(fileInput, 'click').mockImplementation(() => {});

      fireEvent.click(screen.getAllByRole('button', { name: /Upload File/i })[0]);

      await waitFor(() => {
        expect(clickSpy).toHaveBeenCalledTimes(1);
      });
      expect(warnSpy).toHaveBeenCalled();
    });

    it('intercepts .zip files from pick_files_dialog into ZipImportModal without immediate upload', async () => {
      const { invokeMock } = setupTauriMock({
        handlers: {
          pick_files_dialog: () => [
            { path: '/tmp/course-pack.zip', name: 'course-pack.zip', size_bytes: 10240 },
          ],
        },
      });

      render(<App />);
      await screen.findByText('P2P Shared Cloud');

      fireEvent.click(screen.getAllByRole('button', { name: /Upload File/i })[0]);

      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();
      expect(screen.getAllByText('course-pack.zip').length).toBeGreaterThanOrEqual(1);
      expect(invokeMock).not.toHaveBeenCalledWith('upload_file_path', expect.anything());
      expect(invokeMock).not.toHaveBeenCalledWith('import_zip_file', expect.anything());
    });
  });

  describe('handleUploadFiles and FileTree drag-and-drop dispatch', () => {
    it('FileTree dispatches dropped files to onUploadFiles and ignores empty drops', () => {
      const onUploadFiles = vi.fn();
      const droppedFile = createFileWithBytes('dropped.pdf', 'pdf-bytes', 'application/pdf');

      render(
        <FileTree
          files={[]}
          onSelectFile={vi.fn()}
          onNavigateFolder={vi.fn()}
          onPin={vi.fn()}
          onUnpin={vi.fn()}
          onDownload={vi.fn()}
          onPreview={vi.fn()}
          onUploadFiles={onUploadFiles}
        />
      );

      const dropTarget = screen.getByText('Shared Workspace is Empty');
      fireEvent.dragOver(dropTarget);
      fireEvent.drop(dropTarget, {
        dataTransfer: { files: [droppedFile] },
      });

      expect(onUploadFiles).toHaveBeenCalledTimes(1);
      expect(onUploadFiles).toHaveBeenCalledWith([droppedFile]);

      fireEvent.drop(dropTarget, {
        dataTransfer: { files: [] },
      });
      expect(onUploadFiles).toHaveBeenCalledTimes(1);
    });

    it('uploads byte-based files dropped onto FileTree via raw binary upload_file_bytes without Array.from', async () => {
      const { invokeMock } = setupTauriMock({
        handlers: {
          upload_file_bytes: () => 'hash-bytes',
        },
      });

      render(<App />);
      const dropTarget = await screen.findByText('Shared Workspace is Empty');
      const file = createFileWithBytes('summary.md', '# Hello', 'text/markdown');
      const arrayFromSpy = vi.spyOn(Array, 'from');

      fireEvent.drop(dropTarget, {
        dataTransfer: { files: [file] },
      });

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith(
          'upload_file_bytes',
          expect.anything(),
          { headers: { 'x-file-name': encodeURIComponent('summary.md') } }
        );
      });

      const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'upload_file_bytes');
      expect(call).toBeDefined();
      expect(isRawBinaryPayload(call![1])).toBe(true);
      expect(Array.isArray(call![1])).toBe(false);
      expect(new TextDecoder().decode(toUint8Array(call![1]))).toBe('# Hello');
      expectNoBinaryArrayFromExpansion(arrayFromSpy);
      arrayFromSpy.mockRestore();
    });

    it('uploads files from fallback input via raw binary upload_file_bytes even if a JS path property exists (AUDIT-09)', async () => {
      const { invokeMock } = setupTauriMock({
        handlers: {
          upload_file_bytes: () => 'hash-bytes-safe',
        },
      });

      const { container } = render(<App />);
      await screen.findByText('P2P Shared Cloud');

      const file = createFileWithBytes('slides.pdf', 'pdf-data', 'application/pdf');
      Object.defineProperty(file, 'path', { value: '/home/student/slides.pdf' });
      const arrayFromSpy = vi.spyOn(Array, 'from');

      const fileInput = container.querySelectorAll('input[type="file"]')[0] as HTMLInputElement;
      fireEvent.change(fileInput, { target: { files: [file] } });

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith(
          'upload_file_bytes',
          expect.anything(),
          { headers: { 'x-file-name': encodeURIComponent('slides.pdf') } }
        );
      });
      const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'upload_file_bytes');
      expect(isRawBinaryPayload(call![1])).toBe(true);
      expect(Array.isArray(call![1])).toBe(false);
      expect(new TextDecoder().decode(toUint8Array(call![1]))).toBe('pdf-data');
      expect(invokeMock).not.toHaveBeenCalledWith('upload_file_path', expect.anything());
      expectNoBinaryArrayFromExpansion(arrayFromSpy);
      arrayFromSpy.mockRestore();
    });

    it('handles native Tauri drag-enter, drag-leave, file-drop, rejected folders, and suppresses duplicate HTML5 drop', async () => {
      const { invokeMock, emitEvent } = setupTauriMock({
        handlers: {
          upload_file_path: () => 'hash-native-drop',
          import_zip_file: () => ({
            files_imported: 2,
            total_bytes: 2048,
            errors: [],
          }),
        },
      });

      const { container } = render(<App />);
      const dropTarget = await screen.findByText('Shared Workspace is Empty');

      // Native drag-enter highlights FileTree drop container
      await emitEvent('native-drag-enter');
      expect(container.querySelector('.border-dashed.border-blue-400')).toBeInTheDocument();

      // Native drag-leave removes highlight
      await emitEvent('native-drag-leave');
      expect(container.querySelector('.border-dashed.border-blue-400')).not.toBeInTheDocument();

      // Native file-drop routes regular file via upload_file_path, ZIP via modal, and shows toast for rejected folder
      const arrayFromSpy = vi.spyOn(Array, 'from');
      await emitEvent('native-drag-enter');
      await emitEvent('native-file-drop', {
        files: [
          { path: '/tmp/notes.pdf', name: 'notes.pdf', size_bytes: 5120 },
          { path: '/tmp/archive.zip', name: 'archive.zip', size_bytes: 10240 },
        ],
        rejected: ['"LectureFolder" is a folder (compress as a .zip archive or drop individual files instead)'],
      });

      expect(container.querySelector('.border-dashed.border-blue-400')).not.toBeInTheDocument();

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('upload_file_path', {
          filePath: '/tmp/notes.pdf',
          targetName: 'notes.pdf',
        });
      });

      // Rejected folder surfaces clear error toast
      expect(
        await screen.findByText(/Cannot upload dropped item: "LectureFolder" is a folder/i)
      ).toBeInTheDocument();

      // Dropped ZIP opens ZipImportModal and unpacks via import_zip_file (not import_zip_bytes)
      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();
      fireEvent.click(
        screen.getByRole('button', { name: /Unpack & Import All Files into Folder/i })
      );
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('import_zip_file', {
          filePath: '/tmp/archive.zip',
          targetFolder: null,
        });
      });

      // Duplicate HTML5 drop immediately after native drop is ignored
      const dupFile = createFileWithBytes('notes.pdf', 'dup-bytes', 'application/pdf');
      fireEvent.drop(dropTarget, { dataTransfer: { files: [dupFile] } });
      expect(invokeMock).not.toHaveBeenCalledWith('upload_file_bytes', expect.anything(), expect.anything());
      expect(invokeMock).not.toHaveBeenCalledWith('import_zip_bytes', expect.anything(), expect.anything());
      expectNoBinaryArrayFromExpansion(arrayFromSpy);
      arrayFromSpy.mockRestore();
    });

    it('disables native drop on backend and ignores drops while a modal or Settings view is open', async () => {
      const { invokeMock, emitEvent } = setupTauriMock({
        handlers: {
          pick_zip_dialog: () => ({
            path: '/tmp/lectures.zip',
            name: 'lectures.zip',
            size_bytes: 1024,
          }),
          upload_file_path: () => 'hash-should-not-upload',
        },
      });

      const { container } = render(<App />);
      await screen.findByText('Shared Workspace is Empty');

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('set_native_drop_enabled', { enabled: true });
      });

      // Open ZipImportModal -> native drop must be disabled on backend and ignored on frontend
      fireEvent.click(screen.getByRole('button', { name: /Import ZIP/i }));
      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('set_native_drop_enabled', { enabled: false });
      });

      await emitEvent('native-drag-enter');
      expect(container.querySelector('.border-dashed.border-blue-400')).not.toBeInTheDocument();

      await emitEvent('native-file-drop', {
        files: [{ path: '/tmp/behind-modal.pdf', name: 'behind-modal.pdf', size_bytes: 512 }],
        rejected: [],
      });
      expect(invokeMock).not.toHaveBeenCalledWith('upload_file_path', expect.anything());
    });

    it('keeps native drop disabled while onboardingComplete is unresolved, while importing ZIP, and while switching workspaces', async () => {
      let resolveOnboarding!: (val: string | null) => void;
      const onboardingPromise = new Promise<string | null>((resolve) => {
        resolveOnboarding = resolve;
      });
      let resolveImportZip!: (res: { files_imported: number; total_bytes: number; errors: string[] }) => void;
      const importZipPromise = new Promise<{ files_imported: number; total_bytes: number; errors: string[] }>((resolve) => {
        resolveImportZip = resolve;
      });
      let resolveSwitchDb!: () => void;
      const switchDbPromise = new Promise<void>((resolve) => {
        resolveSwitchDb = resolve;
      });

      const { invokeMock, emitEvent } = setupTauriMock({
        handlers: {
          get_setting: (args) => {
            if (args?.key === 'onboarding_complete') return onboardingPromise;
            if (args?.key === 'update_pending') return 'false';
            return null;
          },
          pick_zip_dialog: () => ({
            path: '/tmp/pack.zip',
            name: 'pack.zip',
            size_bytes: 1024,
          }),
          import_zip_file: () => importZipPromise,
          list_network_databases: () => [
            {
              network_secret: null,
              display_name: 'Default Network (Open Swarm)',
              db_file: 'p2pstud.db',
              file_count: 0,
              seedable_file_count: 0,
              is_active: true,
              is_syncing: true,
            },
            {
              network_secret: 'cohort-a-secret',
              display_name: 'Cohort A',
              db_file: 'cohort.db',
              file_count: 3,
              seedable_file_count: 1,
              is_active: false,
              is_syncing: false,
            },
          ],
          switch_network_database: () => switchDbPromise,
          upload_file_path: () => 'hash-should-not-upload',
        },
      });

      render(<App />);
      await screen.findByText('Default Network (Open Swarm) is Empty');

      // While onboarding_complete has not resolved yet (null), native drop MUST NOT be enabled
      const enabledCallsWhileUnresolved = invokeMock.mock.calls.filter(
        ([cmd, arg]) => cmd === 'set_native_drop_enabled' && (arg as { enabled?: boolean })?.enabled === true
      );
      expect(enabledCallsWhileUnresolved).toHaveLength(0);

      await emitEvent('native-file-drop', {
        files: [{ path: '/tmp/early.pdf', name: 'early.pdf', size_bytes: 128 }],
        rejected: [],
      });
      expect(invokeMock).not.toHaveBeenCalledWith('upload_file_path', expect.anything());

      // Once onboarding_complete resolves to 'true', native drop is enabled
      resolveOnboarding('true');
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('set_native_drop_enabled', { enabled: true });
      });

      // Start ZIP import -> native drop stays disabled while importingZip is true (even after modal closes)
      invokeMock.mockClear();
      fireEvent.click(screen.getByRole('button', { name: /Import ZIP/i }));
      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();
      fireEvent.click(
        screen.getByRole('button', { name: /Unpack & Import All Files into Folder/i })
      );

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('import_zip_file', expect.anything());
      });
      // Modal closed, importingZip is true -> must NOT re-enable native drop yet
      const enabledDuringZip = invokeMock.mock.calls.filter(
        ([cmd, arg]) => cmd === 'set_native_drop_enabled' && (arg as { enabled?: boolean })?.enabled === true
      );
      expect(enabledDuringZip).toHaveLength(0);

      resolveImportZip({ files_imported: 1, total_bytes: 512, errors: [] });
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('set_native_drop_enabled', { enabled: true });
      });

      // Start workspace switch -> native drop disables while switchingWorkspaceDb !== null
      invokeMock.mockClear();
      const workspaceBtn = await screen.findByRole('button', { name: /Cohort A/i });
      fireEvent.click(workspaceBtn);

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('switch_network_database', {
          secret: 'cohort-a-secret',
        });
        expect(invokeMock).toHaveBeenCalledWith('set_native_drop_enabled', { enabled: false });
      });

      resolveSwitchDb();
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('set_native_drop_enabled', { enabled: true });
      });
    });

    it('cleans up import-progress listener immediately if App unmounts before listen resolves', async () => {
      const unlistenImportProgress = vi.fn();
      let resolveImportListen!: (unlisten: () => void) => void;
      const importListenPromise = new Promise<() => void>((resolve) => {
        resolveImportListen = resolve;
      });

      const { listenMock } = setupTauriMock();
      const baseImpl = listenMock.getMockImplementation();
      listenMock.mockImplementation((eventName: string, handler: any) => {
        if (eventName === 'import-progress') {
          return importListenPromise;
        }
        return baseImpl ? baseImpl(eventName, handler) : Promise.resolve(() => {});
      });

      const { unmount } = render(<App />);
      await screen.findByText('Shared Workspace is Empty');

      unmount();
      expect(unlistenImportProgress).not.toHaveBeenCalled();

      resolveImportListen(unlistenImportProgress);
      await waitFor(() => {
        expect(unlistenImportProgress).toHaveBeenCalledTimes(1);
      });
    });
  });

  describe('handleExecuteZipUnpack and handleExecuteUploadAsZip', () => {
    it('unpacks path-based ZIP via import_zip_file and shows summary toast including skipped errors', async () => {
      const { invokeMock } = setupTauriMock({
        handlers: {
          pick_zip_dialog: () => ({
            path: '/tmp/lectures.zip',
            name: 'lectures.zip',
            size_bytes: 2_097_152,
          }),
          import_zip_file: () => ({
            files_imported: 4,
            total_bytes: 1_048_576,
            errors: ['bad.exe: quarantined'],
          }),
        },
      });

      render(<App />);
      await screen.findByText('P2P Shared Cloud');

      fireEvent.click(screen.getByRole('button', { name: /Import ZIP/i }));
      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();

      fireEvent.click(
        screen.getByRole('button', { name: /Unpack & Import All Files into Folder/i })
      );

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('import_zip_file', {
          filePath: '/tmp/lectures.zip',
          targetFolder: null,
        });
      });

      await waitFor(() => {
        expect(
          screen.getByText(/Successfully imported 4 file\(s\) \(1\.00 MB\) from lectures\.zip\./i)
        ).toBeInTheDocument();
        expect(screen.getByText(/1 file\(s\) skipped:/i)).toBeInTheDocument();
      });
    });

    it('unpacks byte-based dropped ZIP via import_zip_bytes and alerts on unpack error', async () => {
      const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});
      const { invokeMock } = setupTauriMock({
        handlers: {
          import_zip_bytes: () => Promise.reject(new Error('Corrupt archive')),
        },
      });

      render(<App />);
      const dropTarget = await screen.findByText('Shared Workspace is Empty');
      const zipFile = createFileWithBytes('broken.zip', 'PK-bad', 'application/zip');

      fireEvent.drop(dropTarget, {
        dataTransfer: { files: [zipFile] },
      });

      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();
      fireEvent.click(
        screen.getByRole('button', { name: /Unpack & Import All Files into Folder/i })
      );

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith(
          'import_zip_bytes',
          expect.anything(),
          { headers: {} }
        );
      });
      const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'import_zip_bytes');
      expect(isRawBinaryPayload(call![1])).toBe(true);
      expect(Array.isArray(call![1])).toBe(false);
      expect(new TextDecoder().decode(toUint8Array(call![1]))).toBe('PK-bad');

      await waitFor(() => {
        expect(alertSpy).toHaveBeenCalledWith(expect.stringContaining('ZIP import failed'));
      });
    });

    it('uploads intercepted ZIP as single archive via upload_file_path or upload_file_bytes', async () => {
      const { invokeMock } = setupTauriMock({
        handlers: {
          upload_file_bytes: () => 'hash-zip-bytes',
        },
      });

      render(<App />);
      const dropTarget = await screen.findByText('Shared Workspace is Empty');
      const zipFile = createFileWithBytes('bundle.zip', 'PK-data', 'application/zip');

      fireEvent.drop(dropTarget, {
        dataTransfer: { files: [zipFile] },
      });

      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();
      fireEvent.click(
        screen.getByRole('button', { name: /Upload as Single Compressed \.zip File/i })
      );

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith(
          'upload_file_bytes',
          expect.anything(),
          { headers: { 'x-file-name': encodeURIComponent('bundle.zip') } }
        );
      });
      const call = invokeMock.mock.calls.find(([cmd]) => cmd === 'upload_file_bytes');
      expect(isRawBinaryPayload(call![1])).toBe(true);
      expect(Array.isArray(call![1])).toBe(false);
      expect(new TextDecoder().decode(toUint8Array(call![1]))).toBe('PK-data');

      await waitFor(() => {
        expect(
          screen.getByText('Uploaded archive "bundle.zip" as single file.')
        ).toBeInTheDocument();
      });

      expect(screen.getByText('Uploaded')).toBeInTheDocument();
      expect(screen.queryByText(/10%|30%|65%/)).not.toBeInTheDocument();
    });

    it('leaves zero items in UploadQueueDrawer when canceling or unpacking a .zip file', async () => {
      setupTauriMock({
        handlers: {
          pick_files_dialog: () => [
            { path: '/tmp/course-pack.zip', name: 'course-pack.zip', size_bytes: 10240 },
          ],
          import_zip_file: () => ({
            files_imported: 2,
            total_bytes: 4096,
            errors: [],
          }),
          import_zip_bytes: () => ({
            files_imported: 2,
            total_bytes: 4096,
            errors: [],
          }),
        },
      });

      render(<App />);
      await screen.findByText('P2P Shared Cloud');

      // Pick ZIP -> open modal -> UploadQueueDrawer must NOT have an orphaned item
      fireEvent.click(screen.getAllByRole('button', { name: /Upload File/i })[0]);
      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();
      expect(screen.queryByRole('button', { name: /Dismiss all uploads/i })).not.toBeInTheDocument();

      // Cancel modal -> UploadQueueDrawer stays absent
      fireEvent.click(screen.getByRole('button', { name: /Cancel/i }));
      await waitFor(() => {
        expect(screen.queryByText('Import ZIP Archive')).not.toBeInTheDocument();
      });
      expect(screen.queryByRole('button', { name: /Dismiss all uploads/i })).not.toBeInTheDocument();

      // Drop ZIP -> Unpack -> UploadQueueDrawer still stays absent (and uses import_zip_bytes under AUDIT-09)
      const dropTarget = screen.getByText('Shared Workspace is Empty');
      const zipFile = createFileWithBytes('dropped-pack.zip', 'PK-data', 'application/zip');
      Object.defineProperty(zipFile, 'path', { value: '/tmp/dropped-pack.zip' });
      fireEvent.drop(dropTarget, { dataTransfer: { files: [zipFile] } });
      expect(await screen.findByText('Import ZIP Archive')).toBeInTheDocument();
      expect(screen.queryByRole('button', { name: /Dismiss all uploads/i })).not.toBeInTheDocument();

      fireEvent.click(screen.getByRole('button', { name: /Unpack & Import All Files into Folder/i }));
      await waitFor(() => {
        expect(screen.getByText(/Successfully imported 2 file\(s\)/i)).toBeInTheDocument();
      });
      expect(screen.queryByRole('button', { name: /Dismiss all uploads/i })).not.toBeInTheDocument();
    });

    it('shows indeterminate stage label without fabricated percentages and retries failed in-memory uploads via upload_file_bytes', async () => {
      const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
      let attempt = 0;
      let resolveSecondAttempt!: (val: string) => void;
      const secondAttemptPromise = new Promise<string>((resolve) => {
        resolveSecondAttempt = resolve;
      });

      const { invokeMock } = setupTauriMock({
        handlers: {
          upload_file_bytes: () => {
            attempt += 1;
            if (attempt === 1) {
              return Promise.reject(new Error('Disk quota exceeded: free space in Cache & Quota settings'));
            }
            return secondAttemptPromise;
          },
        },
      });

      render(<App />);
      const dropTarget = await screen.findByText('Shared Workspace is Empty');
      const file = createFileWithBytes('lab-dataset.csv', 'a,b,c\n1,2,3', 'text/csv');

      fireEvent.drop(dropTarget, { dataTransfer: { files: [file] } });

      // First attempt fails -> error message shown unwrapped with Retry button
      expect(
        await screen.findByText(/Disk quota exceeded: free space in Cache & Quota settings/i)
      ).toBeInTheDocument();
      expect(screen.queryByText(/10%|30%|65%/)).not.toBeInTheDocument();

      const retryBtn = screen.getByRole('button', { name: /Retry lab-dataset\.csv/i });
      fireEvent.click(retryBtn);

      // Second attempt in-flight -> indeterminate progressbar & Uploading to swarm
      expect(await screen.findByText('Uploading to swarm')).toBeInTheDocument();
      const bar = screen.getByRole('progressbar', { name: /Upload progress for lab-dataset\.csv/i });
      expect(bar).not.toHaveAttribute('aria-valuenow');
      // Only one progressbar (UploadQueueDrawer), zero duplicates in FileTree
      expect(screen.getAllByRole('progressbar')).toHaveLength(1);

      resolveSecondAttempt('hash-retry-ok');

      expect(await screen.findByText('Uploaded')).toBeInTheDocument();
      expect(
        invokeMock.mock.calls.filter(([cmd]) => cmd === 'upload_file_bytes')
      ).toHaveLength(2);
      errorSpy.mockRestore();
    });

    it('re-opens native pick_files_dialog when retrying a failed path-based upload (AUDIT-09)', async () => {
      const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
      let pickCount = 0;

      const { invokeMock } = setupTauriMock({
        handlers: {
          pick_files_dialog: () => {
            pickCount += 1;
            return [{ path: '/tmp/notes.pdf', name: 'notes.pdf', size_bytes: 4096 }];
          },
          upload_file_path: () => {
            if (pickCount === 1) {
              return Promise.reject(new Error('Swarm offline'));
            }
            return 'hash-reselected';
          },
        },
      });

      render(<App />);
      await screen.findByText('P2P Shared Cloud');

      fireEvent.click(screen.getAllByRole('button', { name: /Upload File/i })[0]);
      expect(await screen.findByText(/Swarm offline/i)).toBeInTheDocument();

      fireEvent.click(screen.getByRole('button', { name: /Retry notes\.pdf/i }));

      expect(await screen.findByText('Uploaded')).toBeInTheDocument();
      expect(
        invokeMock.mock.calls.filter(([cmd]) => cmd === 'pick_files_dialog')
      ).toHaveLength(2);
      errorSpy.mockRestore();
    });
  });

  describe('handleExportFolderZip preflight, progress, and listener cleanup', () => {
    it('alerts and aborts when preflight reports an empty folder', async () => {
      const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});
      const { invokeMock } = setupTauriMock({
        files: FOLDER_FILES,
        handlers: {
          export_folder_zip_preflight: () => ({
            locally_available: 0,
            needs_download: 0,
            total_size_bytes: 0,
          }),
        },
      });

      render(<App />);
      const menuBtn = await screen.findByRole('button', { name: 'Actions for CS101' });
      fireEvent.click(menuBtn);
      fireEvent.click(screen.getByRole('menuitem', { name: 'Export Folder as ZIP' }));

      await waitFor(() => {
        expect(alertSpy).toHaveBeenCalledWith('Folder "CS101" contains no files to export.');
      });
      expect(invokeMock).not.toHaveBeenCalledWith('pick_folder_export_save_dialog', expect.anything());
      expect(invokeMock).not.toHaveBeenCalledWith('export_folder_zip', expect.anything());
    });

    it('aborts export when user rejects needs_download confirmation prompt', async () => {
      const confirmSpy = vi.spyOn(window, 'confirm').mockReturnValue(false);
      const { invokeMock } = setupTauriMock({
        files: FOLDER_FILES,
        handlers: {
          export_folder_zip_preflight: () => ({
            locally_available: 1,
            needs_download: 2,
            total_size_bytes: 8192,
          }),
        },
      });

      render(<App />);
      const menuBtn = await screen.findByRole('button', { name: 'Actions for CS101' });
      fireEvent.click(menuBtn);
      fireEvent.click(screen.getByRole('menuitem', { name: 'Export Folder as ZIP' }));

      await waitFor(() => {
        expect(confirmSpy).toHaveBeenCalledTimes(1);
      });
      expect(confirmSpy.mock.calls[0][0]).toContain('2 file(s) must be downloaded from swarm peers');
      expect(invokeMock).not.toHaveBeenCalledWith('pick_folder_export_save_dialog', expect.anything());
      expect(invokeMock).not.toHaveBeenCalledWith('export_folder_zip', expect.anything());
    });

    it('updates toast on export-progress events and cleans up listener on success', async () => {
      const confirmSpy = vi.spyOn(window, 'confirm').mockReturnValue(true);
      let resolveExport!: () => void;
      const exportPromise = new Promise<void>((resolve) => {
        resolveExport = resolve;
      });

      const { invokeMock, emitEvent, listeners } = setupTauriMock({
        files: FOLDER_FILES,
        handlers: {
          export_folder_zip_preflight: () => ({
            locally_available: 1,
            needs_download: 2,
            total_size_bytes: 8192,
          }),
          pick_folder_export_save_dialog: () => '/tmp/CS101_export.zip',
          export_folder_zip: () => exportPromise,
        },
      });

      render(<App />);
      const menuBtn = await screen.findByRole('button', { name: 'Actions for CS101' });
      fireEvent.click(menuBtn);
      fireEvent.click(screen.getByRole('menuitem', { name: 'Export Folder as ZIP' }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('export_folder_zip', {
          virtualPath: 'CS101',
          destPath: '/tmp/CS101_export.zip',
        });
      });

      expect(confirmSpy).toHaveBeenCalledTimes(1);
      expect(listeners.get('export-progress')?.size).toBe(1);

      await emitEvent('export-progress', { done: 2, total: 3 });

      await waitFor(() => {
        expect(
          screen.getByText('Exporting "CS101" to ZIP archive... (2/3)')
        ).toBeInTheDocument();
      });

      resolveExport();

      await waitFor(() => {
        expect(
          screen.getByText(/Successfully exported folder to:/i)
        ).toBeInTheDocument();
      });

      expect(listeners.get('export-progress')?.size ?? 0).toBe(0);
    });

    it('cleans up export-progress listener and alerts when export_folder_zip fails', async () => {
      const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});
      const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
      let rejectExport!: (err: Error) => void;
      const exportPromise = new Promise<void>((_, reject) => {
        rejectExport = reject;
      });

      const { invokeMock, listeners } = setupTauriMock({
        files: FOLDER_FILES,
        handlers: {
          export_folder_zip_preflight: () => ({
            locally_available: 1,
            needs_download: 0,
            total_size_bytes: 2048,
          }),
          pick_folder_export_save_dialog: () => '/tmp/CS101_export.zip',
          export_folder_zip: () => exportPromise,
        },
      });

      render(<App />);
      const menuBtn = await screen.findByRole('button', { name: 'Actions for CS101' });
      fireEvent.click(menuBtn);
      fireEvent.click(screen.getByRole('menuitem', { name: 'Export Folder as ZIP' }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('export_folder_zip', {
          virtualPath: 'CS101',
          destPath: '/tmp/CS101_export.zip',
        });
      });
      expect(listeners.get('export-progress')?.size).toBe(1);

      rejectExport(new Error('Disk write error'));

      await waitFor(() => {
        expect(alertSpy).toHaveBeenCalledWith(expect.stringContaining('Folder export failed'));
      });
      expect(errorSpy).toHaveBeenCalled();
      expect(listeners.get('export-progress')?.size ?? 0).toBe(0);
    });

    it('passes exact virtual path without double-prefixing when exporting current folder or nested subfolder from toolbar', async () => {
      const nestedFiles: MockBlobRecord[] = [
        {
          hash: 'a'.repeat(64),
          name: 'CS101/Week1/slides.pdf',
          size_bytes: 4096,
          last_accessed_at: 1700000000,
          is_pinned: false,
          owner_node_id: 'a'.repeat(64),
          is_cached: true,
          is_quarantined: false,
        },
      ];

      const { invokeMock } = setupTauriMock({
        files: nestedFiles,
        handlers: {
          export_folder_zip_preflight: () => ({
            locally_available: 1,
            needs_download: 0,
            total_size_bytes: 4096,
          }),
          pick_folder_export_save_dialog: (args) => `/tmp/${args?.defaultName}`,
          export_folder_zip: () => undefined,
        },
      });

      render(<App />);

      // Navigate into top-level folder CS101 and export via toolbar button
      fireEvent.click(await screen.findByRole('button', { name: 'CS101' }));
      await screen.findByRole('button', { name: 'Week1' });

      fireEvent.click(screen.getByRole('button', { name: /Export Folder as ZIP/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('export_folder_zip_preflight', {
          virtualPath: 'CS101',
        });
        expect(invokeMock).toHaveBeenCalledWith('export_folder_zip', {
          virtualPath: 'CS101',
          destPath: '/tmp/CS101_export.zip',
        });
      });

      // Navigate into nested subfolder CS101/Week1 and export via toolbar button
      invokeMock.mockClear();
      fireEvent.click(screen.getByRole('button', { name: 'Week1' }));
      await screen.findByText('slides.pdf');

      fireEvent.click(screen.getByRole('button', { name: /Export Folder as ZIP/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('export_folder_zip_preflight', {
          virtualPath: 'CS101/Week1',
        });
        expect(invokeMock).toHaveBeenCalledWith('pick_folder_export_save_dialog', {
          defaultName: 'CS101_Week1_export.zip',
        });
        expect(invokeMock).toHaveBeenCalledWith('export_folder_zip', {
          virtualPath: 'CS101/Week1',
          destPath: '/tmp/CS101_Week1_export.zip',
        });
      });
    });
  });

  describe('Downloading badge persistence and FileTree uploading placeholder', () => {
    it('preserves Downloading... badge across list_files refresh polling and restores true pinned state on failure (F-08)', async () => {
      const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
      let rejectDownload!: (err: Error) => void;
      const downloadPromise = new Promise<string>((_, reject) => {
        rejectDownload = reject;
      });

      const pinnedRecord: MockBlobRecord = {
        hash: '2'.repeat(64),
        name: 'PinnedExam.pdf',
        size_bytes: 4096,
        last_accessed_at: 1700000000,
        is_pinned: true,
        owner_node_id: 'a'.repeat(64),
        is_cached: true,
      };

      let listCalls = 0;
      setupTauriMock({
        files: [pinnedRecord],
        handlers: {
          list_files: () => {
            listCalls += 1;
            return [pinnedRecord];
          },
          download_file_to_downloads: () => downloadPromise,
        },
      });

      render(<App />);
      await screen.findByText('PinnedExam.pdf');
      expect(screen.getByText('Pinned')).toBeInTheDocument();

      // Trigger Save to Downloads Folder
      fireEvent.click(screen.getByRole('button', { name: 'Actions for PinnedExam.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: /Save to Downloads Folder/i }));

      expect(await screen.findByText('Downloading...')).toBeInTheDocument();

      // Trigger a manual catalog refresh (simulating 2s list_files poll while download is still in flight)
      const callsBeforeRefresh = listCalls;
      fireEvent.click(
        screen.getByRole('button', { name: /Refresh Swarm Catalog & Verify Online Seeds/i })
      );
      await waitFor(() => {
        expect(listCalls).toBeGreaterThan(callsBeforeRefresh);
      });

      // Badge MUST still say Downloading... rather than reverting to Pinned mid-download
      expect(screen.getByText('Downloading...')).toBeInTheDocument();

      // Reject download -> true backend sync_state ('Pinned') is restored, NOT overwritten to 'Cloud Only'
      rejectDownload(new Error('Disk full'));
      await waitFor(() => {
        expect(screen.getByText('Pinned')).toBeInTheDocument();
      });
      expect(screen.queryByText('Cloud Only')).not.toBeInTheDocument();
      errorSpy.mockRestore();
    });

    it('renders uploading placeholder without duplicating toolbar upload buttons when empty workspace has active uploads (F-15)', () => {
      render(
        <FileTree
          files={[]}
          uploadQueue={[
            {
              id: 'u-1',
              name: 'Syllabus.pdf',
              size_bytes: 1024,
              status: 'preparing',
            },
          ]}
          onSelectFile={vi.fn()}
          onNavigateFolder={vi.fn()}
          onPin={vi.fn()}
          onUnpin={vi.fn()}
          onDownload={vi.fn()}
          onPreview={vi.fn()}
          onTriggerUpload={vi.fn()}
        />
      );

      expect(screen.getByText(/Uploading 1 file\.\.\./i)).toBeInTheDocument();
      expect(screen.queryByText(/Shared Workspace is Empty/i)).not.toBeInTheDocument();
      expect(screen.queryByRole('button', { name: /Upload File/i })).not.toBeInTheDocument();
    });
  });
});
