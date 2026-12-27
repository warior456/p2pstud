import { useRef, useState } from 'react';
import { render, screen, waitFor, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import * as pdfjsLib from 'pdfjs-dist';
import { ModalDialog } from '../components/Modals/ModalDialog';
import { SecurityDetailsModal } from '../components/Modals/SecurityDetailsModal';
import { ZipImportModal } from '../components/Explorer/ZipImportModal';
import { OnboardingWizard } from '../components/Onboarding/OnboardingWizard';
import App from '../App';
import { FileEntry } from '../types';

vi.mock('pdfjs-dist', () => ({
  GlobalWorkerOptions: { workerSrc: '' },
  getDocument: vi.fn(),
}));

const mockInvoke = vi.fn();
const eventHandlers = new Map<string, (event: { payload: unknown }) => void>();
const mockListen = vi.fn((eventName: string, handler: (event: { payload: unknown }) => void) => {
  eventHandlers.set(eventName, handler);
  return Promise.resolve(() => {
    eventHandlers.delete(eventName);
  });
});

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: (...args: unknown[]) => mockListen(...(args as [string, (event: { payload: unknown }) => void])),
}));

describe('ModalDialog and 5 Modal Overlays Accessibility', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    mockListen.mockClear();
    eventHandlers.clear();
    localStorage.clear();
  });

  describe('Shared ModalDialog primitive', () => {
    it('renders native <dialog> via showModal(), traps Tab focus, closes on Escape, and restores trigger focus', async () => {
      const user = userEvent.setup();
      const showModalSpy = vi.spyOn(HTMLDialogElement.prototype, 'showModal');
      const closeSpy = vi.spyOn(HTMLDialogElement.prototype, 'close');

      function Harness() {
        const [open, setOpen] = useState(false);
        return (
          <div>
            <button type="button" onClick={() => setOpen(true)}>
              Open Dialog
            </button>
            <button type="button">Background Control</button>
            <ModalDialog
              isOpen={open}
              onClose={() => setOpen(false)}
              titleId="harness-title"
              descriptionId="harness-desc"
            >
              <div>
                <h2 id="harness-title">Sample Modal</h2>
                <p id="harness-desc">Modal description text</p>
                <button type="button">First Action</button>
                <button type="button" onClick={() => setOpen(false)}>
                  Last Action
                </button>
              </div>
            </ModalDialog>
          </div>
        );
      }

      render(<Harness />);

      const trigger = screen.getByRole('button', { name: 'Open Dialog' });
      const backgroundBtn = screen.getByRole('button', { name: 'Background Control' });

      await user.click(trigger);

      const dialog = screen.getByRole('dialog', { name: 'Sample Modal' });
      expect(dialog.tagName).toBe('DIALOG');
      expect(dialog).toHaveAttribute('open');
      expect(dialog).toHaveAttribute('aria-labelledby', 'harness-title');
      expect(dialog).toHaveAttribute('aria-describedby', 'harness-desc');
      expect(dialog).toHaveAttribute('aria-modal', 'true');
      expect(showModalSpy).toHaveBeenCalled();

      const firstAction = screen.getByRole('button', { name: 'First Action' });
      const lastAction = screen.getByRole('button', { name: 'Last Action' });

      // Tab through modal controls and verify wrap-around never reaches background controls
      await user.tab();
      expect(firstAction).toHaveFocus();

      await user.tab();
      expect(lastAction).toHaveFocus();

      await user.tab();
      expect(firstAction).toHaveFocus();
      expect(backgroundBtn).not.toHaveFocus();

      // Shift+Tab wraps back to last focusable element inside the dialog
      await user.tab({ shift: true });
      expect(lastAction).toHaveFocus();

      // Escape dismisses modal and restores focus to trigger
      await user.keyboard('{Escape}');
      expect(screen.queryByRole('dialog', { name: 'Sample Modal' })).not.toBeInTheDocument();
      expect(closeSpy).toHaveBeenCalled();
      expect(trigger).toHaveFocus();

      showModalSpy.mockRestore();
      closeSpy.mockRestore();
    });

    it('supports role="alertdialog", initialFocusRef, and dismissible={false}', async () => {
      const user = userEvent.setup();
      const onClose = vi.fn();

      function NonDismissibleHarness() {
        const inputRef = useRef<HTMLInputElement>(null);
        return (
          <ModalDialog
            isOpen={true}
            onClose={onClose}
            titleId="alert-title"
            descriptionId="alert-desc"
            role="alertdialog"
            dismissible={false}
            initialFocusRef={inputRef}
          >
            <div>
              <h2 id="alert-title">Critical Alert</h2>
              <p id="alert-desc">Action required before continuing.</p>
              <input ref={inputRef} aria-label="Confirmation input" />
            </div>
          </ModalDialog>
        );
      }

      render(<NonDismissibleHarness />);

      const dialog = screen.getByRole('alertdialog', { name: 'Critical Alert' });
      expect(dialog.tagName).toBe('DIALOG');
      expect(dialog).toHaveAccessibleDescription('Action required before continuing.');
      expect(screen.getByLabelText('Confirmation input')).toHaveFocus();

      await user.keyboard('{Escape}');
      expect(onClose).not.toHaveBeenCalled();
      expect(screen.getByRole('alertdialog', { name: 'Critical Alert' })).toBeInTheDocument();
    });

    it('stops non-Tab keydown propagation to background window listeners while keeping Escape dismissal intact', async () => {
      const user = userEvent.setup();
      const windowKeyDownSpy = vi.fn();
      window.addEventListener('keydown', windowKeyDownSpy);

      function PropagationHarness() {
        const [open, setOpen] = useState(false);
        return (
          <div>
            <button type="button" onClick={() => setOpen(true)}>
              Launch Modal
            </button>
            <ModalDialog
              isOpen={open}
              onClose={() => setOpen(false)}
              titleId="prop-modal-title"
            >
              <div>
                <h2 id="prop-modal-title">Isolated Modal</h2>
                <button type="button">Modal Action</button>
              </div>
            </ModalDialog>
          </div>
        );
      }

      try {
        render(<PropagationHarness />);

        const trigger = screen.getByRole('button', { name: 'Launch Modal' });
        await user.click(trigger);
        expect(screen.getByRole('dialog', { name: 'Isolated Modal' })).toBeInTheDocument();

        const modalAction = screen.getByRole('button', { name: 'Modal Action' });
        modalAction.focus();

        windowKeyDownSpy.mockClear();
        await user.keyboard('{ArrowRight}{PageDown}+-0[[');
        expect(windowKeyDownSpy).not.toHaveBeenCalled();

        await user.keyboard('{Escape}');
        expect(windowKeyDownSpy).not.toHaveBeenCalled();
        expect(screen.queryByRole('dialog', { name: 'Isolated Modal' })).not.toBeInTheDocument();
        expect(trigger).toHaveFocus();
      } finally {
        window.removeEventListener('keydown', windowKeyDownSpy);
      }
    });
  });

  describe('SecurityDetailsModal', () => {
    const flaggedFile: FileEntry = {
      name: 'suspicious_lab.pdf',
      hash: 'abcdef1234567890',
      size_bytes: 2048,
      is_dir: false,
      sync_state: 'cloud_only',
      is_quarantined: false,
      quarantine_report_count: 2,
    };

    it('exposes dialog semantics, labeled close button, Escape dismissal, and focus restoration', async () => {
      const user = userEvent.setup();
      mockInvoke.mockResolvedValue({
        is_quarantined: false,
        report_count: 2,
        reasons: ['Suspicious link'],
      });

      function Wrapper() {
        const [open, setOpen] = useState(false);
        return (
          <div>
            <button type="button" onClick={() => setOpen(true)}>
              Inspect Threat
            </button>
            <SecurityDetailsModal
              isOpen={open}
              file={flaggedFile}
              onClose={() => setOpen(false)}
            />
          </div>
        );
      }

      render(<Wrapper />);
      const trigger = screen.getByRole('button', { name: 'Inspect Threat' });
      await user.click(trigger);

      const dialog = await screen.findByRole('dialog', { name: 'Community Threat Warning' });
      expect(dialog.tagName).toBe('DIALOG');

      const closeIconBtn = screen.getByRole('button', { name: 'Close security details' });
      expect(closeIconBtn).toHaveAttribute('type', 'button');

      await user.keyboard('{Escape}');
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
      expect(trigger).toHaveFocus();
    });
  });

  describe('ZipImportModal', () => {
    const dummyZip = new File(['zip'], 'course_pack.zip', { type: 'application/zip' });

    it('exposes dialog semantics, labeled close button, Escape dismissal, and focus restoration', async () => {
      const user = userEvent.setup();

      function Wrapper() {
        const [open, setOpen] = useState(false);
        return (
          <div>
            <button type="button" onClick={() => setOpen(true)}>
              Import ZIP
            </button>
            <ZipImportModal
              isOpen={open}
              file={dummyZip}
              targetFolder="Shared Cloud"
              onUnpack={vi.fn()}
              onUploadAsZip={vi.fn()}
              onCancel={() => setOpen(false)}
            />
          </div>
        );
      }

      render(<Wrapper />);
      const trigger = screen.getByRole('button', { name: 'Import ZIP' });
      await user.click(trigger);

      const dialog = screen.getByRole('dialog', { name: 'Import ZIP Archive' });
      expect(dialog.tagName).toBe('DIALOG');

      const closeIconBtn = screen.getByRole('button', { name: 'Close ZIP import dialog' });
      expect(closeIconBtn).toHaveAttribute('type', 'button');

      await user.keyboard('{Escape}');
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
      expect(trigger).toHaveFocus();
    });
  });

  describe('OnboardingWizard', () => {
    it('is non-dismissible on first launch (no onCancel)', async () => {
      const user = userEvent.setup();
      render(<OnboardingWizard onComplete={vi.fn()} />);

      const dialog = screen.getByRole('dialog', { name: 'Welcome to P2P Campus Workspace' });
      expect(dialog.tagName).toBe('DIALOG');
      expect(screen.queryByRole('button', { name: 'Close onboarding wizard' })).not.toBeInTheDocument();

      await user.keyboard('{Escape}');
      expect(screen.getByRole('dialog', { name: 'Welcome to P2P Campus Workspace' })).toBeInTheDocument();
    });

    it('is dismissible via Escape and labeled close button when reopened with onCancel', async () => {
      const user = userEvent.setup();

      function Wrapper() {
        const [open, setOpen] = useState(false);
        return (
          <div>
            <button type="button" onClick={() => setOpen(true)}>
              Re-run Onboarding
            </button>
            {open && (
              <OnboardingWizard
                isOpen={open}
                onComplete={() => setOpen(false)}
                onCancel={() => setOpen(false)}
              />
            )}
          </div>
        );
      }

      render(<Wrapper />);
      const trigger = screen.getByRole('button', { name: 'Re-run Onboarding' });
      await user.click(trigger);

      const dialog = screen.getByRole('dialog', { name: 'Welcome to P2P Campus Workspace' });
      expect(dialog.tagName).toBe('DIALOG');

      const closeBtn = screen.getByRole('button', { name: 'Close onboarding wizard' });
      expect(closeBtn).toHaveAttribute('type', 'button');

      // Pressing Escape cancels and restores focus to trigger
      await user.keyboard('{Escape}');
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
      expect(trigger).toHaveFocus();

      // Reopen and close via labeled close button
      await user.click(trigger);
      await user.click(screen.getByRole('button', { name: 'Close onboarding wizard' }));
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
      expect(trigger).toHaveFocus();
    });
  });

  describe('App integration: showQuitModal, showAddFilterModal, and Settings Onboarding', () => {
    const setupAppMocks = () => {
      mockInvoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
        if (cmd === 'get_setting' && args?.key === 'onboarding_complete') return Promise.resolve('true');
        if (cmd === 'get_setting' && args?.key === 'update_pending') return Promise.resolve('false');
        if (cmd === 'get_storage_stats') {
          return Promise.resolve({
            used_bytes: 1024,
            quota_bytes: 5 * 1024 * 1024 * 1024,
            pinned_bytes: 0,
            peer_count: 2,
            full_mirror: false,
            upload_bytes_per_sec: 0,
            download_bytes_per_sec: 0,
          });
        }
        if (cmd === 'get_peer_status') return Promise.resolve({ node_id: 'node-1234567890abcdef', peer_count: 2 });
        if (cmd === 'get_connection_status') {
          return Promise.resolve({ is_online: true, relay_connected: true, relay_url: 'https://relay.example/' });
        }
        if (cmd === 'list_workspace_files') return Promise.resolve([]);
        if (cmd === 'list_custom_folders') return Promise.resolve([]);
        if (cmd === 'get_network_profile_info') return Promise.resolve(null);
        if (cmd === 'check_app_update') return Promise.resolve({ available: false, is_pending: false });
        if (cmd === 'get_sole_seed_files') {
          return Promise.resolve([{ name: 'important_lecture.pdf', hash: 'abc123' }]);
        }
        if (cmd === 'list_blocked_files_detailed') return Promise.resolve([]);
        if (cmd === 'get_auto_host_public_files') return Promise.resolve(false);
        if (cmd === 'get_autostart_enabled') return Promise.resolve(false);
        return Promise.resolve(null);
      });
    };

    it('opens showAddFilterModal with initial focus on Filter Label, closes on Escape, and restores focus', async () => {
      const user = userEvent.setup();
      setupAppMocks();

      render(<App />);

      const addFilterBtn = await screen.findByTitle('Add custom file filter');
      await user.click(addFilterBtn);

      const dialog = screen.getByRole('dialog', { name: 'Add Custom Quick Filter' });
      expect(dialog.tagName).toBe('DIALOG');

      const labelInput = screen.getByLabelText('Filter Label');
      expect(labelInput).toHaveFocus();

      const closeBtn = screen.getByRole('button', { name: 'Close custom filter dialog' });
      expect(closeBtn).toHaveAttribute('type', 'button');

      await user.keyboard('{Escape}');
      expect(screen.queryByRole('dialog', { name: 'Add Custom Quick Filter' })).not.toBeInTheDocument();
      expect(addFilterBtn).toHaveFocus();
    });

    it('opens showQuitModal as role="alertdialog" with accessible name & description and dismisses on Escape', async () => {
      const user = userEvent.setup();
      setupAppMocks();

      render(<App />);

      await waitFor(() => {
        expect(eventHandlers.has('app-quit-requested')).toBe(true);
      });

      await act(async () => {
        await eventHandlers.get('app-quit-requested')?.({ payload: null });
      });

      const alertDialog = await screen.findByRole('alertdialog', { name: 'Sole Seed Shutdown Warning' });
      expect(alertDialog.tagName).toBe('DIALOG');
      expect(alertDialog).toHaveAccessibleDescription(
        /You are currently the ONLY active online seed for 1 course file\(s\)/i
      );

      await user.keyboard('{Escape}');
      expect(screen.queryByRole('alertdialog', { name: 'Sole Seed Shutdown Warning' })).not.toBeInTheDocument();
    });

    it('reopens OnboardingWizard from Settings while keeping Settings mounted and restores focus on Escape', async () => {
      const user = userEvent.setup();
      setupAppMocks();

      render(<App />);

      const settingsBtn = await screen.findByRole('button', { name: /^Settings$/i });
      await user.click(settingsBtn);

      const rerunBtn = await screen.findByRole('button', { name: /Re-run Onboarding/i });
      await user.click(rerunBtn);

      // Onboarding opens as a dialog while Settings remains mounted underneath
      const dialog = screen.getByRole('dialog', { name: 'Welcome to P2P Campus Workspace' });
      expect(dialog.tagName).toBe('DIALOG');
      expect(screen.getByText('Application Settings')).toBeInTheDocument();

      // Escape dismisses onboarding and returns focus to Re-run Onboarding button
      await user.keyboard('{Escape}');
      expect(screen.queryByRole('dialog', { name: 'Welcome to P2P Campus Workspace' })).not.toBeInTheDocument();
      expect(rerunBtn).toHaveFocus();
    });

    it('keeps PdfViewer open and unchanged when dismissing showQuitModal or mobile nav drawer with Escape', async () => {
      const user = userEvent.setup();
      const getContextSpy = vi
        .spyOn(HTMLCanvasElement.prototype, 'getContext')
        .mockReturnValue({} as CanvasRenderingContext2D);

      const mockPage = {
        getViewport: vi.fn(({ scale }: { scale: number }) => ({
          width: 600 * scale,
          height: 800 * scale,
          scale,
        })),
        render: vi.fn(() => ({ promise: Promise.resolve(), cancel: vi.fn() })),
        getTextContent: vi.fn().mockResolvedValue({ items: [], styles: {} }),
      };
      const mockDoc = {
        numPages: 4,
        getPage: vi.fn().mockResolvedValue(mockPage),
        getOutline: vi.fn().mockResolvedValue(null),
      };
      vi.mocked(pdfjsLib.getDocument).mockReturnValue({
        promise: Promise.resolve(mockDoc),
        destroy: vi.fn(),
      } as any);

      setupAppMocks();
      const baseMock = mockInvoke.getMockImplementation()!;
      mockInvoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
        if (cmd === 'list_files') {
          return Promise.resolve([
            {
              name: 'lecture_notes.pdf',
              hash: 'pdf-hash-1',
              size_bytes: 4096,
              is_dir: false,
              sync_state: 'cached',
            },
          ]);
        }
        if (cmd === 'read_file_bytes' && args?.hash === 'pdf-hash-1') {
          return Promise.resolve(new Uint8Array([0x25, 0x50, 0x44, 0x46]).buffer);
        }
        return baseMock(cmd, args);
      });

      try {
        render(<App />);

        // Open the PDF file from the explorer
        const pdfItem = await screen.findByText('lecture_notes.pdf');
        await user.click(pdfItem);

        await waitFor(() => {
          expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();
        });
        expect(screen.getByText('120%')).toBeInTheDocument();
        expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

        // 1. Open showQuitModal over PdfViewer
        await waitFor(() => {
          expect(eventHandlers.has('app-quit-requested')).toBe(true);
        });
        await act(async () => {
          await eventHandlers.get('app-quit-requested')?.({ payload: null });
        });

        const alertDialog = await screen.findByRole('alertdialog', { name: 'Sole Seed Shutdown Warning' });
        expect(alertDialog).toBeInTheDocument();

        // Study shortcuts while quit modal is open must not mutate PDF state
        await user.keyboard('{ArrowRight}{PageDown}+-0[[');
        expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();
        expect(screen.getByText('120%')).toBeInTheDocument();
        expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

        // Escape closes ONLY the quit modal and keeps PdfViewer open
        await user.keyboard('{Escape}');
        expect(screen.queryByRole('alertdialog', { name: 'Sole Seed Shutdown Warning' })).not.toBeInTheDocument();
        expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();
        expect(screen.getByText('120%')).toBeInTheDocument();

        // 2. Open mobile navigation drawer over PdfViewer
        const navToggle = screen.getByRole('button', { name: /Open workspace navigation/i });
        await user.click(navToggle);

        const drawer = document.getElementById('workspace-navigation-drawer');
        expect(drawer).toHaveAttribute('role', 'dialog');
        expect(drawer).toHaveAttribute('aria-modal', 'true');

        // Study shortcuts while mobile drawer is open must not mutate PDF state
        await user.keyboard('{ArrowRight}{PageDown}+-0[[');
        expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();
        expect(screen.getByText('120%')).toBeInTheDocument();
        expect(screen.getByRole('complementary', { name: 'Document navigation' })).toBeInTheDocument();

        // Escape closes ONLY the mobile navigation drawer and keeps PdfViewer open
        await user.keyboard('{Escape}');
        await waitFor(() => {
          expect(navToggle).toHaveAttribute('aria-expanded', 'false');
          expect(navToggle).toHaveFocus();
        });
        expect(drawer).not.toHaveAttribute('aria-modal');
        expect(screen.getByText('Page 1 of 4')).toBeInTheDocument();

        // 3. After closing overlays, PdfViewer shortcuts work normally again
        await user.keyboard('{ArrowRight}');
        await waitFor(() => {
          expect(screen.getByText('Page 2 of 4')).toBeInTheDocument();
        });

        await user.keyboard('{Escape}');
        await waitFor(() => {
          expect(screen.queryByText('Page 2 of 4')).not.toBeInTheDocument();
        });
      } finally {
        getContextSpy.mockRestore();
      }
    });
  });
});
