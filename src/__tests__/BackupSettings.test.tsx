import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, waitFor, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createTauriIpcHarness, type TauriIpcHarness } from './helpers/tauriIpcHarness';

const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: invokeMock,
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: listenMock,
}));

import { BackupSettings } from '../components/Settings/BackupSettings';

describe('BackupSettings workflows', () => {
  let harness: TauriIpcHarness;

  beforeEach(() => {
    harness = createTauriIpcHarness({
      updateInfo: {
        current_version: '0.1.64',
        version: '0.1.65',
        notes: 'Bug fixes and stability improvements.',
        download_size_bytes: 20 * 1024 * 1024,
        is_pending: false,
        update_available: true,
      },
      swarmMedianVersion: '0.1.64',
      saveDialogQueue: ['/backups/export-1.zip', '/backups/export-2.zip'],
      restoreDialogQueue: ['/backups/restore-1.zip'],
    });
    harness.bind(invokeMock, listenMock);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('renders read-only path inputs for both export and restore', async () => {
    render(<BackupSettings />);

    const exportInput = screen.getByPlaceholderText(
      /Click Browse or Export Backup to choose save location/i
    ) as HTMLInputElement;
    const restoreInput = screen.getByPlaceholderText(
      /Click Select File to choose a p2pstud backup ZIP archive/i
    ) as HTMLInputElement;

    expect(exportInput).toHaveAttribute('readonly');
    expect(restoreInput).toHaveAttribute('readonly');

    await waitFor(() => {
      expect(screen.getByText('0.1.64')).toBeInTheDocument();
    });
  });

  it('opens pick_backup_save_dialog on empty path and resets one-shot approval so a second export prompts again', async () => {
    const user = userEvent.setup();
    render(<BackupSettings />);

    const exportButton = screen.getByRole('button', { name: /Export Backup/i });
    const exportInput = screen.getByPlaceholderText(
      /Click Browse or Export Backup to choose save location/i
    ) as HTMLInputElement;

    // First export with empty path launches native save picker
    await user.click(exportButton);

    await waitFor(() => {
      expect(
        screen.getByText(/Backup successfully saved to: \/backups\/export-1\.zip/i)
      ).toBeInTheDocument();
    });

    // Consumed one-shot approval and path input are cleared
    expect(exportInput.value).toBe('');
    expect(harness.state.approvedSavePath).toBeNull();
    expect(harness.getCalls('pick_backup_save_dialog')).toHaveLength(1);
    expect(harness.getCalls('export_app_backup')).toHaveLength(1);

    // Second export click must open pick_backup_save_dialog again
    await user.click(exportButton);

    await waitFor(() => {
      expect(
        screen.getByText(/Backup successfully saved to: \/backups\/export-2\.zip/i)
      ).toBeInTheDocument();
    });

    expect(harness.getCalls('pick_backup_save_dialog')).toHaveLength(2);
    expect(harness.getCalls('export_app_backup')).toHaveLength(2);
    expect(exportInput.value).toBe('');
    expect(harness.state.approvedSavePath).toBeNull();
  });

  it('aborts export silently when the native save dialog is cancelled', async () => {
    const user = userEvent.setup();
    harness.state.saveDialogQueue = [null];
    harness.state.defaultSavePath = null;

    render(<BackupSettings />);

    await user.click(screen.getByRole('button', { name: /Export Backup/i }));

    await waitFor(() => {
      expect(harness.getCalls('pick_backup_save_dialog')).toHaveLength(1);
    });
    expect(harness.getCalls('export_app_backup')).toHaveLength(0);
    expect(screen.queryByText(/Backup successfully saved/i)).not.toBeInTheDocument();
  });

  it('handles restore confirmation cancellation and acceptance, clearing the path after restore', async () => {
    const user = userEvent.setup();
    const confirmSpy = vi.spyOn(window, 'confirm');

    render(<BackupSettings />);

    const restoreButton = screen.getByRole('button', { name: /Restore Backup/i });
    const restoreInput = screen.getByPlaceholderText(
      /Click Select File to choose a p2pstud backup ZIP archive/i
    ) as HTMLInputElement;

    expect(restoreButton).toBeDisabled();

    // Pick a restore archive via native dialog
    await user.click(screen.getByRole('button', { name: /Select File\.\.\./i }));

    await waitFor(() => {
      expect(restoreInput.value).toBe('/backups/restore-1.zip');
    });
    expect(restoreButton).toBeEnabled();

    // Cancel confirmation -> does not call restore_app_backup and preserves selected path
    confirmSpy.mockReturnValueOnce(false);
    await user.click(restoreButton);

    expect(confirmSpy).toHaveBeenCalledTimes(1);
    expect(harness.getCalls('restore_app_backup')).toHaveLength(0);
    expect(restoreInput.value).toBe('/backups/restore-1.zip');

    // Accept confirmation -> calls restore_app_backup, shows message, clears path & approval
    confirmSpy.mockReturnValueOnce(true);
    await user.click(restoreButton);

    await waitFor(() => {
      expect(
        screen.getByText(/Workspace restored successfully from \/backups\/restore-1\.zip/i)
      ).toBeInTheDocument();
    });

    expect(harness.getCalls('restore_app_backup')).toHaveLength(1);
    expect(restoreInput.value).toBe('');
    expect(restoreButton).toBeDisabled();
    expect(harness.state.approvedRestorePath).toBeNull();
  });

  it('updates download progress bar from update-download-progress events and unsubscribes on unmount', async () => {
    const user = userEvent.setup();
    let resolveDownload!: (msg: string) => void;

    harness.setCommandHandler('download_app_update', () => {
      return new Promise<string>((resolve) => {
        resolveDownload = resolve;
      });
    });

    const { unmount } = render(<BackupSettings />);

    // Wait for update info and event listener registration
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /Update on Next Restart/i })).toBeInTheDocument();
      expect(harness.listenerCount('update-download-progress')).toBe(1);
    });

    await user.click(screen.getByRole('button', { name: /Update on Next Restart/i }));

    // Emit progress event while download is in flight
    act(() => {
      harness.emit('update-download-progress', {
        downloaded_bytes: 10 * 1024 * 1024,
        total_bytes: 20 * 1024 * 1024,
        percentage: 50,
      });
    });

    expect(screen.getByText(/Downloading installer package\.\.\./i)).toBeInTheDocument();
    expect(screen.getByText('50%')).toBeInTheDocument();
    expect(screen.getByText('10.0 MB / 20.0 MB')).toBeInTheDocument();

    // Advance progress to 90%
    act(() => {
      harness.emit('update-download-progress', {
        downloaded_bytes: 18 * 1024 * 1024,
        total_bytes: 20 * 1024 * 1024,
        percentage: 90,
      });
    });

    expect(screen.getByText('90%')).toBeInTheDocument();
    expect(screen.getByText('18.0 MB / 20.0 MB')).toBeInTheDocument();

    // Complete download
    await act(async () => {
      harness.state.updateInfo.is_pending = true;
      resolveDownload('Update v0.1.65 downloaded and staged.');
    });

    await waitFor(() => {
      expect(screen.getByText(/Update v0\.1\.65 downloaded and staged\./i)).toBeInTheDocument();
      expect(screen.getByRole('button', { name: /Restart & Install Now/i })).toBeInTheDocument();
    });

    unmount();
    expect(harness.listenerCount('update-download-progress')).toBe(0);
  });
});
