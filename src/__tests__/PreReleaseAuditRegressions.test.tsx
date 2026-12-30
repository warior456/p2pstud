import { useState } from 'react';
import { render, renderHook, screen, fireEvent, waitFor, within, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import App from '../App';
import { MarkdownEditor } from '../components/Viewers/MarkdownEditor';
import {
  CodePreviewViewer,
  MAX_CODE_PREVIEW_CHARS,
  MAX_CSV_PREVIEW_COLS,
  parseCsvRows,
} from '../components/Viewers/CodePreviewViewer';
import { ImageViewer } from '../components/Viewers/ImageViewer';
import { ModalDialog } from '../components/Modals/ModalDialog';
import { DialogProvider, useDialog } from '../components/Modals/DialogProvider';
import { OnboardingWizard } from '../components/Onboarding/OnboardingWizard';
import { OverlayStack } from '../components/OverlayStack';
import {
  refreshSharedNetworkProfile,
  refreshSharedWorkspaces,
  useSharedNetworkProfile,
  useSharedWorkspaces,
} from '../hooks/useSharedWorkspaceState';
import { setupTauriMock, type MockBlobRecord } from './test-utils/tauriMock';
import { createTauriIpcHarness } from './helpers/tauriIpcHarness';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

const invokeMock = vi.mocked(invoke);
const listenMock = vi.mocked(listen);

function encodeUtf8Buffer(text: string): ArrayBuffer {
  const encoded = new TextEncoder().encode(text);
  return encoded.buffer.slice(encoded.byteOffset, encoded.byteOffset + encoded.byteLength);
}

describe('Pre-Release Audit Frontend Regressions', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  describe('HIGH #1: MarkdownEditor blocks edits & auto-save while loading or on loadError', () => {
    it('sets readOnly and ignores changes/auto-saves during loading and after loadError, formatting errors with latest fileName', async () => {
      vi.useFakeTimers();
      vi.spyOn(console, 'error').mockImplementation(() => {});

      let rejectLoad!: (err: Error) => void;
      const onSave = vi.fn();

      setupTauriMock({
        handlers: {
          read_file_bytes: () =>
            new Promise<ArrayBuffer>((_, reject) => {
              rejectLoad = reject;
            }),
        },
      });

      const { rerender } = render(
        <MarkdownEditor
          hash="note-hash-loading"
          fileName="old-name.md"
          initialContent="# Placeholder"
          onSave={onSave}
        />
      );

      const textarea = screen.getByLabelText('Markdown note editor') as HTMLTextAreaElement;
      expect(textarea.readOnly).toBe(true);

      // Programmatic change while loading must be ignored and must never trigger onSave
      fireEvent.change(textarea, { target: { value: '# Overwritten while loading' } });
      expect(textarea.value).toBe('# Placeholder');

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1500);
      });
      expect(onSave).not.toHaveBeenCalled();

      // Update fileName before the load fails to verify fileNameRef stays fresh
      rerender(
        <MarkdownEditor
          hash="note-hash-loading"
          fileName="Lectures/updated-name.md"
          initialContent="# Placeholder"
          onSave={onSave}
        />
      );

      await act(async () => {
        rejectLoad(new Error('Blob missing'));
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(
        screen.getByText(/Could not load "Lectures\/updated-name\.md": Blob missing/i)
      ).toBeInTheDocument();
      expect(textarea.readOnly).toBe(true);

      // Typing while loadError is active must also be blocked and never auto-saved
      fireEvent.change(textarea, { target: { value: '# Overwritten after error' } });
      expect(textarea.value).toBe('# Placeholder');

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1500);
      });
      expect(onSave).not.toHaveBeenCalled();
    });
  });

  describe('HIGH #2 & LOW #12: Subfolder Markdown auto-save preserves full virtual path & direct-click safety guards', () => {
    it('passes the full virtual path "Lectures/notes.md" to save_note when clicking a note inside a subfolder', async () => {
      const NOTE_HASH_V1 = 'a'.repeat(64);
      const NOTE_HASH_V2 = 'b'.repeat(64);

      const subfolderFiles: MockBlobRecord[] = [
        {
          hash: NOTE_HASH_V1,
          name: 'Lectures/notes.md',
          size_bytes: 64,
          last_accessed_at: 1700000000,
          is_pinned: true,
          owner_node_id: 'node-self',
          is_cached: true,
          is_quarantined: false,
        },
      ];

      const { invokeMock: mock } = setupTauriMock({
        files: subfolderFiles,
        handlers: {
          read_file_bytes: () => encodeUtf8Buffer('# Lecture 1'),
          save_note: () => NOTE_HASH_V2,
        },
      });

      render(<App />);

      // Navigate into Lectures subfolder
      fireEvent.click(await screen.findByRole('button', { name: 'Lectures' }));
      const noteBtn = await screen.findByRole('button', { name: 'notes.md' });
      fireEvent.click(noteBtn);

      const textarea = (await screen.findByLabelText('Markdown note editor')) as HTMLTextAreaElement;
      await waitFor(() => {
        expect(textarea.value).toBe('# Lecture 1');
      });

      vi.useFakeTimers();
      fireEvent.change(textarea, { target: { value: '# Lecture 1 — Updated' } });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1000);
      });

      expect(mock).toHaveBeenCalledWith('save_note', {
        hash: NOTE_HASH_V1,
        name: 'Lectures/notes.md',
        content: '# Lecture 1 — Updated',
      });
    });

    it('requires confirmation before opening a quarantined file via direct row click', async () => {
      const QUARANTINED_HASH = 'c'.repeat(64);
      const { invokeMock: mock } = setupTauriMock({
        files: [
          {
            hash: QUARANTINED_HASH,
            name: 'suspect.md',
            size_bytes: 128,
            last_accessed_at: 1700000000,
            is_pinned: false,
            owner_node_id: 'node-other',
            is_cached: true,
            is_quarantined: true,
            quarantine_report_count: 5,
          },
        ],
        handlers: {
          read_file_bytes: () => encodeUtf8Buffer('# Quarantined content'),
        },
      });

      render(<App />);
      fireEvent.click(await screen.findByRole('button', { name: 'suspect.md' }));

      const alertDialog = await screen.findByRole('alertdialog', {
        name: /Quarantined File Security Alert/i,
      });
      expect(mock).not.toHaveBeenCalledWith('read_file_bytes', expect.anything());

      // Cancel keeps user in Explorer without loading file bytes
      fireEvent.click(within(alertDialog).getByRole('button', { name: /^Cancel$/i }));
      await waitFor(() => {
        expect(screen.queryByRole('alertdialog')).not.toBeInTheDocument();
      });
      expect(screen.queryByLabelText('Markdown note editor')).not.toBeInTheDocument();
      expect(mock).not.toHaveBeenCalledWith('read_file_bytes', expect.anything());
    });
  });

  describe('HIGH #3: CodePreviewViewer slices oversized byte buffers before decode & caps CSV columns', () => {
    it('subarrays oversized byte buffers before calling TextDecoder.decode and shows truncation badge', async () => {
      const oversizedLen = MAX_CODE_PREVIEW_CHARS * 4 + 4096;
      const oversizedBytes = new Uint8Array(oversizedLen);
      oversizedBytes.fill(65); // 'A'

      const decodeSpy = vi.spyOn(TextDecoder.prototype, 'decode');
      setupTauriMock({
        handlers: {
          read_file_bytes: () => oversizedBytes.buffer,
        },
      });

      render(
        <CodePreviewViewer
          hash="oversized-hash"
          fileName="huge.log"
          onClose={vi.fn()}
        />
      );

      expect(await screen.findByText('Truncated at 250 KB')).toBeInTheDocument();

      // Verify TextDecoder.decode never received the full oversized buffer
      const decodedArg = decodeSpy.mock.calls.find(
        ([arg]) => arg instanceof Uint8Array && arg.byteLength > 1000
      )?.[0] as Uint8Array | undefined;
      expect(decodedArg).toBeDefined();
      expect(decodedArg!.byteLength).toBe(MAX_CODE_PREVIEW_CHARS * 4);
    });

    it('caps parsed CSV columns at MAX_CSV_PREVIEW_COLS and marks colsTruncated', async () => {
      const headerCols = Array.from({ length: MAX_CSV_PREVIEW_COLS + 50 }, (_, i) => `col_${i}`);
      const rowCols = Array.from({ length: MAX_CSV_PREVIEW_COLS + 50 }, (_, i) => `val_${i}`);
      const csvText = `${headerCols.join(',')}\n${rowCols.join(',')}`;

      const parsed = parseCsvRows(csvText);
      expect(parsed.colsTruncated).toBe(true);
      expect(parsed.rows[0]).toHaveLength(MAX_CSV_PREVIEW_COLS);
      expect(parsed.rows[1]).toHaveLength(MAX_CSV_PREVIEW_COLS);

      setupTauriMock({
        handlers: {
          read_file_bytes: () => encodeUtf8Buffer(csvText),
        },
      });

      render(
        <CodePreviewViewer
          hash="wide-csv-hash"
          fileName="wide.csv"
          onClose={vi.fn()}
        />
      );

      expect(
        await screen.findByText(`Preview capped at ${MAX_CSV_PREVIEW_COLS} columns`)
      ).toBeInTheDocument();
      const headers = screen.getAllByRole('columnheader');
      expect(headers).toHaveLength(MAX_CSV_PREVIEW_COLS);
    });
  });

  describe('MEDIUM #8: ImageViewer renders error banner and Retry on <img onError>', () => {
    it('shows decode error banner with Retry when image fails to decode', async () => {
      Object.defineProperty(URL, 'createObjectURL', {
        writable: true,
        configurable: true,
        value: vi.fn(() => 'blob:corrupt-image-url'),
      });
      Object.defineProperty(URL, 'revokeObjectURL', {
        writable: true,
        configurable: true,
        value: vi.fn(),
      });

      setupTauriMock({
        handlers: {
          read_file_bytes: () => new Uint8Array([0x00, 0x01, 0x02, 0x03]).buffer,
        },
      });

      render(
        <ImageViewer
          hash="corrupt-img-hash"
          fileName="broken.png"
          onClose={vi.fn()}
        />
      );

      const img = await screen.findByRole('img', { name: 'broken.png' });
      fireEvent.error(img);

      const alert = await screen.findByRole('alert');
      expect(alert).toHaveTextContent(
        'Could not decode image "broken.png". The file may be corrupted or not a valid image.'
      );
      expect(within(alert).getByRole('button', { name: /Retry/i })).toBeInTheDocument();
    });
  });

  describe('MEDIUM #4: useSharedWorkspaceState prevents listener leaks and stale response overwrites across fast unmount -> remount', () => {
    it('unsubscribes stale pending network-profile-changed listener and rejects stale pre-remount IPC responses', async () => {
      let resolveListen1!: (unlisten: () => void) => void;
      let resolveListen2!: (unlisten: () => void) => void;
      let listenCall = 0;
      const unlisten1 = vi.fn();
      const unlisten2 = vi.fn();

      listenMock.mockImplementation(() => {
        listenCall += 1;
        return new Promise<() => void>((resolve) => {
          if (listenCall === 1) resolveListen1 = resolve;
          else resolveListen2 = resolve;
        });
      });

      let resolveStaleProfile!: (p: unknown) => void;
      let resolveFreshProfile!: (p: unknown) => void;
      let profileCall = 0;

      let resolveStaleWorkspaces!: (w: unknown) => void;
      let resolveFreshWorkspaces!: (w: unknown) => void;
      let workspacesCall = 0;

      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === 'get_network_profile') {
          profileCall += 1;
          return new Promise((resolve) => {
            if (profileCall === 1) resolveStaleProfile = resolve;
            else resolveFreshProfile = resolve;
          });
        }
        if (cmd === 'list_network_databases') {
          workspacesCall += 1;
          return new Promise((resolve) => {
            if (workspacesCall === 1) resolveStaleWorkspaces = resolve;
            else resolveFreshWorkspaces = resolve;
          });
        }
        return Promise.resolve(null);
      });

      // Mount #1 starts listen #1 + profile/workspaces requests #1
      const firstProfile = renderHook(() => useSharedNetworkProfile());
      const firstWorkspaces = renderHook(() => useSharedWorkspaces());
      void refreshSharedNetworkProfile(true);
      void refreshSharedWorkspaces(true);

      // Unmount #1 while listen #1 and requests #1 are STILL pending
      firstProfile.unmount();
      firstWorkspaces.unmount();

      // Immediately remount #2 -> starts listen #2 + fresh requests #2
      const secondProfile = renderHook(() => useSharedNetworkProfile());
      const secondWorkspaces = renderHook(() => useSharedWorkspaces());
      void refreshSharedNetworkProfile(true);
      void refreshSharedWorkspaces(true);

      // Resolve listen #1 (stale epoch) AFTER remount -> must immediately call unlisten1()!
      await act(async () => {
        resolveListen1(unlisten1);
        await Promise.resolve();
      });
      expect(unlisten1).toHaveBeenCalledTimes(1);

      // Resolve listen #2 (active epoch) -> kept active until unmount
      await act(async () => {
        resolveListen2(unlisten2);
        await Promise.resolve();
      });
      expect(unlisten2).not.toHaveBeenCalled();

      // Resolve fresh responses first, then stale pre-unmount responses last
      await act(async () => {
        resolveFreshProfile({
          profile: 'trusted',
          ssid: 'FreshWiFi',
          lecture_throttle_active: false,
          override_active: null,
          background_cap_bps: 0,
          is_known_network: true,
        });
        resolveFreshWorkspaces([
          {
            network_secret: '',
            display_name: 'Fresh Workspace',
            db_file: 'fresh.db',
            file_count: 2,
            seedable_file_count: 2,
            is_active: true,
            sync_enabled: true,
          },
        ]);
        await Promise.resolve();
      });

      expect(secondProfile.result.current.networkProfile?.ssid).toBe('FreshWiFi');
      expect(secondWorkspaces.result.current.workspaces[0]?.display_name).toBe('Fresh Workspace');

      // Now stale pre-unmount responses arrive late -> MUST be rejected
      await act(async () => {
        resolveStaleProfile({
          profile: 'campus',
          ssid: 'StaleEduroam',
          lecture_throttle_active: true,
          override_active: 'campus',
          background_cap_bps: 512000,
          is_known_network: true,
        });
        resolveStaleWorkspaces([
          {
            network_secret: '',
            display_name: 'Stale Workspace',
            db_file: 'stale.db',
            file_count: 99,
            seedable_file_count: 99,
            is_active: true,
            sync_enabled: true,
          },
        ]);
        await Promise.resolve();
      });

      expect(secondProfile.result.current.networkProfile?.ssid).toBe('FreshWiFi');
      expect(secondWorkspaces.result.current.workspaces[0]?.display_name).toBe('Fresh Workspace');

      // Cleanup unsubscribes active listener #2
      secondProfile.unmount();
      secondWorkspaces.unmount();
      expect(unlisten2).toHaveBeenCalledTimes(1);
    });
  });

  describe('MEDIUM #7: ModalDialog does not close when clicking inside a Sonner toast', () => {
    it('prevents outside-click dismissal when pointerdown targets an element inside [data-sonner-toast] while still allowing normal outside dismissal', async () => {
      const user = userEvent.setup({ pointerEventsCheck: 0 });
      const onClose = vi.fn();

      function Harness() {
        const [open, setOpen] = useState(true);
        return (
          <div>
            <div data-testid="outside-backdrop">Outside area</div>
            <div data-sonner-toaster="">
              <div data-sonner-toast="">
                <button type="button" data-testid="sonner-dismiss-btn">
                  Dismiss Toast
                </button>
              </div>
            </div>
            <ModalDialog
              isOpen={open}
              onClose={() => {
                onClose();
                setOpen(false);
              }}
              titleId="sonner-modal-title"
            >
              <div>
                <h2 id="sonner-modal-title">Keep Me Open</h2>
                <button type="button">Modal Button</button>
              </div>
            </ModalDialog>
          </div>
        );
      }

      render(<Harness />);
      expect(screen.getByRole('dialog', { name: 'Keep Me Open' })).toBeInTheDocument();

      // Wait for Radix DismissableLayer to attach its document pointerdown listener (setTimeout 0)
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });

      const toastBtn = screen.getByTestId('sonner-dismiss-btn');
      await user.click(toastBtn);

      expect(onClose).not.toHaveBeenCalled();
      expect(screen.getByRole('dialog', { name: 'Keep Me Open' })).toBeInTheDocument();

      // Clicking a normal outside area still dismisses the modal
      const outside = screen.getByTestId('outside-backdrop');
      await user.click(outside);

      await waitFor(() => {
        expect(onClose).toHaveBeenCalledTimes(1);
      });
    });
  });

  describe('MEDIUM #10: OnboardingWizard allows non-workspace setting changes in a private workspace during active transfers', () => {
    it('saves storage quota changes in a private workspace when hasActiveTransfer is true without invoking set_network_secret', async () => {
      const user = userEvent.setup();
      const onComplete = vi.fn();

      const harness = createTauriIpcHarness({
        settings: {
          onboarding_complete: 'true',
          network_secret: 'private-cohort-secret',
          cache_limit_bytes: 5 * 1024 * 1024 * 1024,
        },
      });
      harness.bind(invokeMock);

      render(
        <OnboardingWizard
          isOpen
          hasActiveTransfer={true}
          onComplete={onComplete}
          onCancel={vi.fn()}
        />
      );

      await user.click(screen.getByRole('button', { name: /Quick Setup/i }));

      const passphraseInput = screen.getByPlaceholderText(
        /e\.g\. compsci-2026-fall/i
      ) as HTMLInputElement;
      await waitFor(() => {
        expect(passphraseInput.value).toBe('private-cohort-secret');
      });

      // Continue without changing the passphrase
      await user.click(screen.getByRole('button', { name: /Continue/i }));
      fireEvent.change(screen.getByRole('slider'), { target: { value: '15' } });
      await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

      await waitFor(() => {
        expect(onComplete).toHaveBeenCalledTimes(1);
      });

      expect(harness.getCalls('set_network_secret')).toHaveLength(0);
      expect(harness.state.settings.cache_limit_bytes).toBe(15 * 1024 * 1024 * 1024);
      expect(harness.state.settings.network_secret).toBe('private-cohort-secret');
    });
  });

  describe('MEDIUM #5: Hiding an active upload in UploadQueueDrawer still blocks workspace switching', () => {
    it('keeps blocking workspace switch after dismissing an in-flight upload until the upload settles', async () => {
      let resolveUpload!: (hash: string) => void;
      const uploadPromise = new Promise<string>((resolve) => {
        resolveUpload = resolve;
      });

      const { invokeMock: mock } = setupTauriMock({
        handlers: {
          list_network_databases: () => [
            {
              network_secret: '',
              display_name: 'Default Network',
              db_file: 'p2pstud.db',
              file_count: 1,
              seedable_file_count: 1,
              is_active: true,
              sync_enabled: true,
            },
            {
              network_secret: 'course-xyz',
              display_name: 'Course XYZ',
              custom_name: 'Course XYZ',
              db_file: 'p2pstud_xyz.db',
              file_count: 0,
              seedable_file_count: 0,
              is_active: false,
              sync_enabled: false,
            },
          ],
          pick_files_dialog: () => [
            { path: '/tmp/big-slides.pdf', name: 'big-slides.pdf', size_bytes: 1024 * 1024 },
          ],
          upload_file_path: () => uploadPromise,
          switch_network_database: () => undefined,
        },
      });

      render(<App />);
      await screen.findByText('Course XYZ');

      // Start an upload that stays in flight
      fireEvent.click(screen.getAllByRole('button', { name: /Upload File/i })[0]);

      // Wait for upload item to appear in UploadQueueDrawer, then dismiss/hide it
      const dismissBtn = await screen.findByRole('button', { name: 'Dismiss big-slides.pdf' });
      fireEvent.click(dismissBtn);

      const hideDialog = await screen.findByRole('alertdialog', {
        name: /Dismiss Active Upload\?/i,
      });
      fireEvent.click(within(hideDialog).getByRole('button', { name: /Hide Upload/i }));

      await waitFor(() => {
        expect(screen.queryByRole('button', { name: 'Dismiss big-slides.pdf' })).not.toBeInTheDocument();
      });

      // Attempt to switch workspaces while the hidden upload is STILL in flight -> MUST be blocked
      fireEvent.click(screen.getByRole('button', { name: /Course XYZ/i }));

      expect(
        await screen.findByText(/Cannot switch workspaces while an upload or import is in progress/i)
      ).toBeInTheDocument();
      expect(mock).not.toHaveBeenCalledWith('switch_network_database', expect.anything());

      // Finish the upload -> workspace switch should now succeed
      await act(async () => {
        resolveUpload('uploaded-hash-1');
        await Promise.resolve();
        await Promise.resolve();
      });

      await waitFor(() => {
        expect(mock).toHaveBeenCalledWith('list_files');
      });

      fireEvent.click(screen.getByRole('button', { name: /Course XYZ/i }));
      await waitFor(() => {
        expect(mock).toHaveBeenCalledWith('switch_network_database', { secret: 'course-xyz' });
      });
    });
  });

  describe('LOW #11 & LOW #14: Queued DialogProvider remounting & unknown total_bytes progress text', () => {
    it('remounts back-to-back queued confirm dialogs cleanly and restores focus on each', async () => {
      const results: boolean[] = [];

      function TwoDialogTrigger() {
        const { confirm } = useDialog();
        return (
          <button
            type="button"
            onClick={() => {
              void confirm({
                title: 'First Dialog',
                message: 'First body',
                confirmLabel: 'Confirm First',
              }).then((r) => results.push(r));
              void confirm({
                title: 'Second Dialog',
                message: 'Second body',
                confirmLabel: 'Confirm Second',
              }).then((r) => results.push(r));
            }}
          >
            Trigger Two
          </button>
        );
      }

      render(
        <DialogProvider>
          <TwoDialogTrigger />
        </DialogProvider>
      );

      fireEvent.click(screen.getByRole('button', { name: 'Trigger Two' }));

      const firstBtn = await screen.findByRole('button', { name: 'Confirm First' });
      expect(firstBtn).toHaveFocus();
      fireEvent.click(firstBtn);

      const secondBtn = await screen.findByRole('button', { name: 'Confirm Second' });
      await waitFor(() => {
        expect(secondBtn).toHaveFocus();
      });
      fireEvent.click(secondBtn);

      await waitFor(() => {
        expect(results).toEqual([true, true]);
      });
    });

    it('omits "/ 0.0 MB" in OverlayStack when update download total_bytes is 0', () => {
      render(
        <OverlayStack
          visibleToasts={[]}
          queuedToastCount={0}
          onDismissToast={vi.fn()}
          onPauseToast={vi.fn()}
          onResumeToast={vi.fn()}
          availableUpdate={{
            update_available: true,
            current_version: '0.3.2',
            version: '0.4.0',
            notes: 'Release notes',
            download_size_bytes: 0,
            is_pending: false,
          }}
          downloadProgress={{
            downloaded_bytes: 1.5 * 1024 * 1024,
            total_bytes: 0,
            percentage: 0,
          }}
          isUpdatingNow={true}
          onUpdateAndRestartNow={vi.fn()}
          onApplyUpdateOnRestart={vi.fn()}
          onDismissUpdateToast={vi.fn()}
          uploadQueue={[]}
          onDismissUpload={vi.fn()}
          onClearUploadQueue={vi.fn()}
        />
      );

      expect(screen.getByText('Downloading: 1.5 MB')).toBeInTheDocument();
      expect(screen.queryByText(/\/ 0\.0 MB/)).not.toBeInTheDocument();
    });
  });
});
