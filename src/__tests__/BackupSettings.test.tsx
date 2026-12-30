import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, waitFor, act, fireEvent, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createTauriIpcHarness, type TauriIpcHarness } from './helpers/tauriIpcHarness';
import type { BackupArchiveInfo } from '../types';

function createDeferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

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
    await user.click(restoreButton);
    expect(await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /^Cancel$/i }));

    expect(harness.getCalls('restore_app_backup')).toHaveLength(0);
    expect(restoreInput.value).toBe('/backups/restore-1.zip');

    // Accept confirmation -> calls restore_app_backup, shows message, clears path & approval
    await user.click(restoreButton);
    const dialog = await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i });
    await user.click(within(dialog).getByRole('button', { name: /^Restore Backup$/i }));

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

  it('clearly indicates catalog-only export by default and omits identityPassphrase', async () => {
    const user = userEvent.setup();
    render(<BackupSettings />);

    const includeIdentityToggle = screen.getByRole('checkbox', {
      name: /Include encrypted identity key/i,
    });
    expect(includeIdentityToggle).not.toBeChecked();
    expect(
      screen.getByText(/Catalog-only backup: this archive will contain only/i)
    ).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /Export Backup/i }));

    await waitFor(() => {
      expect(
        screen.getByText(
          /Backup successfully saved to: \/backups\/export-1\.zip \(catalog only — identity key was not included\)\./i
        )
      ).toBeInTheDocument();
    });

    const exportCalls = harness.getCalls('export_app_backup');
    expect(exportCalls).toHaveLength(1);
    expect(exportCalls[0].args).toEqual({ destPath: '/backups/export-1.zip' });
  });

  it('validates passphrase length, non-blank rule, and confirmation live inline and disables export until valid', async () => {
    const user = userEvent.setup();
    render(<BackupSettings />);

    await user.click(
      screen.getByRole('checkbox', { name: /Include encrypted identity key/i })
    );

    const passphraseInput = screen.getByLabelText(/Identity Backup Passphrase/i);
    const confirmInput = screen.getByLabelText(/Confirm Passphrase/i);
    const exportButton = screen.getByRole('button', { name: /Export Backup/i });

    // Empty passphrase disables Export Backup
    expect(exportButton).toBeDisabled();
    expect(screen.getByText(/0 \/ 12 characters minimum/i)).toBeInTheDocument();

    // Whitespace-only (>= 12 spaces) shows blank error and keeps button disabled
    await user.type(passphraseInput, '            ');
    await user.type(confirmInput, '            ');
    expect(
      screen.getByText(/Passphrase cannot be blank or whitespace only\./i)
    ).toBeInTheDocument();
    expect(exportButton).toBeDisabled();

    // Too short (< 12 chars) shows live character count and keeps button disabled
    await user.clear(passphraseInput);
    await user.clear(confirmInput);
    await user.type(passphraseInput, 'short-pass');
    await user.type(confirmInput, 'short-pass');
    expect(screen.getByText(/10 \/ 12 characters minimum/i)).toBeInTheDocument();
    expect(exportButton).toBeDisabled();
    expect(harness.getCalls('pick_backup_save_dialog')).toHaveLength(0);
    expect(harness.getCalls('export_app_backup')).toHaveLength(0);

    // Mismatching confirmation shows live mismatch feedback and keeps button disabled
    await user.clear(passphraseInput);
    await user.clear(confirmInput);
    await user.type(passphraseInput, 'correct-horse-battery');
    await user.type(confirmInput, 'different-horse-battery');
    expect(screen.getByText(/21 \/ 12 characters minimum met/i)).toBeInTheDocument();
    expect(screen.getByText(/Passphrases do not match\./i)).toBeInTheDocument();
    expect(exportButton).toBeDisabled();
    expect(harness.getCalls('export_app_backup')).toHaveLength(0);

    // Valid matching passphrase >= 12 chars -> enables button, exports with identityPassphrase and clears inputs
    await user.clear(confirmInput);
    await user.type(confirmInput, 'correct-horse-battery');
    expect(screen.getByText(/Passphrases match/i)).toBeInTheDocument();
    expect(exportButton).toBeEnabled();

    await user.click(exportButton);

    await waitFor(() => {
      expect(
        screen.getByText(
          /Backup successfully saved to: \/backups\/export-1\.zip \(includes encrypted identity key\)\./i
        )
      ).toBeInTheDocument();
    });

    const exportCalls = harness.getCalls('export_app_backup');
    expect(exportCalls).toHaveLength(1);
    expect(exportCalls[0].args).toEqual({
      destPath: '/backups/export-1.zip',
      identityPassphrase: 'correct-horse-battery',
    });
    expect((passphraseInput as HTMLInputElement).value).toBe('');
    expect((confirmInput as HTMLInputElement).value).toBe('');
  });

  it('toggles visibility on all three passphrase fields via click and keyboard', async () => {
    const user = userEvent.setup();
    harness.state.backupArchiveInfoByPath['/backups/restore-1.zip'] = {
      has_database: true,
      has_encrypted_identity: true,
      has_legacy_identity: false,
    };

    render(<BackupSettings />);

    // Export passphrase fields
    await user.click(
      screen.getByRole('checkbox', { name: /Include encrypted identity key/i })
    );

    const exportPassInput = screen.getByLabelText(/Identity Backup Passphrase/i) as HTMLInputElement;
    const confirmPassInput = screen.getByLabelText(/Confirm Passphrase/i) as HTMLInputElement;
    expect(exportPassInput.type).toBe('password');
    expect(confirmPassInput.type).toBe('password');

    const toggleExportPass = screen.getByRole('button', {
      name: /^Show passphrase$/i,
    });
    await user.click(toggleExportPass);
    expect(exportPassInput.type).toBe('text');
    expect(
      screen.getByRole('button', { name: /^Hide passphrase$/i })
    ).toBeInTheDocument();

    // Keyboard activation on confirm passphrase toggle
    const toggleConfirmPass = screen.getByRole('button', {
      name: /^Show passphrase confirmation$/i,
    });
    toggleConfirmPass.focus();
    await user.keyboard('{Enter}');
    expect(confirmPassInput.type).toBe('text');
    await user.keyboard(' ');
    expect(confirmPassInput.type).toBe('password');

    // Restore passphrase field
    await user.click(screen.getByRole('button', { name: /Select File\.\.\./i }));
    await waitFor(() => {
      expect(screen.getByLabelText(/^Backup Passphrase$/i)).toBeInTheDocument();
    });
    const restorePassInput = screen.getByLabelText(/^Backup Passphrase$/i) as HTMLInputElement;
    expect(restorePassInput.type).toBe('password');

    await user.click(screen.getByRole('button', { name: /^Show restore passphrase$/i }));
    expect(restorePassInput.type).toBe('text');
    await user.click(screen.getByRole('button', { name: /^Hide restore passphrase$/i }));
    expect(restorePassInput.type).toBe('password');
  });

  it('preserves destPath on retryable export failure so user can retry immediately', async () => {
    const user = userEvent.setup();
    render(<BackupSettings />);

    const exportInput = screen.getByPlaceholderText(
      /Click Browse or Export Backup to choose save location/i
    ) as HTMLInputElement;

    await user.click(screen.getByRole('button', { name: /Browse\.\.\./i }));
    await waitFor(() => {
      expect(exportInput.value).toBe('/backups/export-1.zip');
    });

    harness.failNext('export_app_backup', 'Disk temporarily busy');
    await user.click(screen.getByRole('button', { name: /Export Backup/i }));

    await waitFor(() => {
      expect(screen.getByText(/Export failed:.*Disk temporarily busy/i)).toBeInTheDocument();
    });

    // Destination path stays populated for immediate retry
    expect(exportInput.value).toBe('/backups/export-1.zip');
    expect(harness.getCalls('pick_backup_save_dialog')).toHaveLength(1);

    // Retry immediately without re-opening save dialog
    await user.click(screen.getByRole('button', { name: /Export Backup/i }));
    await waitFor(() => {
      expect(
        screen.getByText(/Backup successfully saved to: \/backups\/export-1\.zip/i)
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('pick_backup_save_dialog')).toHaveLength(1);
    expect(harness.getCalls('export_app_backup')).toHaveLength(2);
    expect(exportInput.value).toBe('');
  });

  it('prompts for passphrase only when selected restore archive contains iroh_secret.key.enc and supports retry or catalog-only fallback', async () => {
    const user = userEvent.setup();

    harness.state.backupArchiveInfoByPath['/backups/restore-1.zip'] = {
      has_database: true,
      has_encrypted_identity: true,
      has_legacy_identity: false,
    };

    render(<BackupSettings />);

    // No passphrase input before selecting an encrypted archive
    expect(screen.queryByLabelText(/Backup Passphrase/i)).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /Select File\.\.\./i }));

    await waitFor(() => {
      expect(screen.getByLabelText(/Backup Passphrase/i)).toBeInTheDocument();
    });
    expect(harness.getCalls('inspect_app_backup')).toHaveLength(1);

    const restoreButton = screen.getByRole('button', { name: /Restore Backup/i });

    // Attempting restore without passphrase shows validation error without calling restore_app_backup
    await user.click(restoreButton);
    expect(
      screen.getByText(
        /Please enter the backup passphrase to decrypt the identity key, or select catalog-only restore\./i
      )
    ).toBeInTheDocument();
    expect(harness.getCalls('restore_app_backup')).toHaveLength(0);

    // Enter wrong passphrase -> backend rejects, path stays selected for retry
    const passphraseInput = screen.getByLabelText(/Backup Passphrase/i);
    await user.type(passphraseInput, 'wrong-passphrase-123');
    harness.failNext(
      'restore_app_backup',
      'Failed to decrypt identity key: incorrect passphrase or corrupted backup.'
    );
    await user.click(restoreButton);
    const dlg1 = await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i });
    expect(dlg1).toHaveTextContent('catalog database and node identity key');
    await user.click(within(dlg1).getByRole('button', { name: /^Restore Backup$/i }));

    await waitFor(() => {
      expect(
        screen.getByText(/Restore failed:.*incorrect passphrase/i)
      ).toBeInTheDocument();
    });

    // Retry with correct passphrase -> succeeds
    await user.clear(passphraseInput);
    await user.type(passphraseInput, 'correct-horse-battery');
    await user.click(restoreButton);
    const dlg2 = await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i });
    await user.click(within(dlg2).getByRole('button', { name: /^Restore Backup$/i }));

    await waitFor(() => {
      expect(
        screen.getByText(/Workspace restored successfully from \/backups\/restore-1\.zip/i)
      ).toBeInTheDocument();
    });

    const restoreCalls = harness.getCalls('restore_app_backup');
    expect(restoreCalls).toHaveLength(2);
    expect(restoreCalls[1].args).toEqual({
      filePath: '/backups/restore-1.zip',
      identityPassphrase: 'correct-horse-battery',
    });
  });

  it('allows catalog-only restore fallback when an encrypted archive is selected', async () => {
    const user = userEvent.setup();

    harness.state.backupArchiveInfoByPath['/backups/restore-1.zip'] = {
      has_database: true,
      has_encrypted_identity: true,
      has_legacy_identity: false,
    };

    render(<BackupSettings />);

    await user.click(screen.getByRole('button', { name: /Select File\.\.\./i }));
    await waitFor(() => {
      expect(screen.getByLabelText(/Backup Passphrase/i)).toBeInTheDocument();
    });

    await user.click(
      screen.getByRole('checkbox', {
        name: /Restore catalog only \(skip encrypted identity key\)/i,
      })
    );
    expect(screen.queryByLabelText(/Backup Passphrase/i)).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /Restore Backup/i }));
    const dlg = await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i });
    expect(dlg).toHaveTextContent('Your current node identity key will be kept');
    await user.click(within(dlg).getByRole('button', { name: /^Restore Backup$/i }));

    await waitFor(() => {
      expect(harness.getCalls('restore_app_backup')).toHaveLength(1);
    });
    expect(harness.getCalls('restore_app_backup')[0].args).toEqual({
      filePath: '/backups/restore-1.zip',
      skipIdentity: true,
    });
  });

  it('renders catalog-only restore checkbox for legacy archives and passes skipIdentity: true', async () => {
    const user = userEvent.setup();

    harness.state.backupArchiveInfoByPath['/backups/restore-1.zip'] = {
      has_database: true,
      has_encrypted_identity: false,
      has_legacy_identity: true,
    };

    render(<BackupSettings />);

    await user.click(screen.getByRole('button', { name: /Select File\.\.\./i }));
    await waitFor(() => {
      expect(screen.getByText(/Legacy backup detected:/i)).toBeInTheDocument();
    });

    const legacySkipCheckbox = screen.getByRole('checkbox', {
      name: /Restore catalog only \(keep current identity key\)/i,
    });
    expect(legacySkipCheckbox).not.toBeChecked();
    await user.click(legacySkipCheckbox);
    expect(legacySkipCheckbox).toBeChecked();

    await user.click(screen.getByRole('button', { name: /Restore Backup/i }));
    const dlg = await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i });
    expect(dlg).toHaveTextContent('Your current node identity key will be kept');
    await user.click(within(dlg).getByRole('button', { name: /^Restore Backup$/i }));

    await waitFor(() => {
      expect(harness.getCalls('restore_app_backup')).toHaveLength(1);
    });
    expect(harness.getCalls('restore_app_backup')[0].args).toEqual({
      filePath: '/backups/restore-1.zip',
      skipIdentity: true,
    });

    // Success banner includes Restart Now button that invokes restart_app
    const restartButton = screen.getByRole('button', { name: /Restart Now/i });
    await user.click(restartButton);
    await waitFor(() => {
      expect(harness.getCalls('restart_app')).toHaveLength(1);
    });
  });

  it('shows fallback error copy when restart_app fails after restore', async () => {
    const user = userEvent.setup();

    render(<BackupSettings />);

    await user.click(screen.getByRole('button', { name: /Select File\.\.\./i }));
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /Restore Backup/i })).toBeEnabled();
    });
    await user.click(screen.getByRole('button', { name: /Restore Backup/i }));
    const dlg = await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i });
    await user.click(within(dlg).getByRole('button', { name: /^Restore Backup$/i }));

    await waitFor(() => {
      expect(screen.getByRole('button', { name: /Restart Now/i })).toBeInTheDocument();
    });

    harness.failNext('restart_app', 'Restart unavailable in test');
    await user.click(screen.getByRole('button', { name: /Restart Now/i }));

    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent(
        /Could not restart automatically.*Restart unavailable in test.*manually/i
      );
    });
  });

  it('disables Browse while exporting, preserves destPath on retryable failure, and retries without re-prompting', async () => {
    const user = userEvent.setup();
    const firstExport = createDeferred<string>();
    let exportAttempt = 0;

    harness.setCommandHandler('export_app_backup', (args) => {
      exportAttempt += 1;
      if (exportAttempt === 1) {
        return firstExport.promise;
      }
      return String(args.destPath ?? '/backups/export-1.zip');
    });

    render(<BackupSettings />);

    const browseButton = screen.getByRole('button', { name: /Browse\.\.\./i });
    const exportButton = screen.getByRole('button', { name: /Export Backup/i });
    const exportInput = screen.getByPlaceholderText(
      /Click Browse or Export Backup to choose save location/i
    ) as HTMLInputElement;

    // Pick destination path first via Browse...
    await user.click(browseButton);
    await waitFor(() => {
      expect(exportInput.value).toBe('/backups/export-1.zip');
    });
    expect(harness.getCalls('pick_backup_save_dialog')).toHaveLength(1);

    // Start export -> Browse and Export buttons disable while IPC is active
    await user.click(exportButton);
    await waitFor(() => {
      expect(browseButton).toBeDisabled();
      expect(screen.getByRole('button', { name: /Exporting\.\.\./i })).toBeDisabled();
    });

    // Reject export -> preserves destPath for immediate retry, re-enables Browse, and renders assertive error
    await act(async () => {
      firstExport.reject(new Error('Disk full'));
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.getByText(/Export failed:.*Disk full/i)).toBeInTheDocument();
    });
    expect(exportInput.value).toBe('/backups/export-1.zip');
    expect(browseButton).toBeEnabled();
    expect(screen.getByRole('button', { name: /Export Backup/i })).toBeEnabled();

    // Retrying export reuses preserved destPath without re-opening save dialog and clears it on success
    await user.click(screen.getByRole('button', { name: /Export Backup/i }));
    await waitFor(() => {
      expect(
        screen.getByText(/Backup successfully saved to: \/backups\/export-1\.zip/i)
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('pick_backup_save_dialog')).toHaveLength(1);
    expect(harness.getCalls('export_app_backup')).toHaveLength(2);
    expect(exportInput.value).toBe('');
  });

  it('disables Select File while inspecting or restoring a backup archive', async () => {
    const user = userEvent.setup();
    vi.spyOn(window, 'confirm').mockReturnValue(true);

    const inspectDeferred = createDeferred<BackupArchiveInfo>();
    const restoreDeferred = createDeferred<string>();

    harness.setCommandHandler('inspect_app_backup', () => inspectDeferred.promise);
    harness.setCommandHandler('restore_app_backup', () => restoreDeferred.promise);

    render(<BackupSettings />);

    const selectFileButton = screen.getByRole('button', { name: /Select File\.\.\./i });
    const restoreButton = screen.getByRole('button', { name: /Restore Backup/i });

    // Start archive selection -> Select File disables while inspect_app_backup is in flight
    await user.click(selectFileButton);
    await waitFor(() => {
      expect(selectFileButton).toBeDisabled();
      expect(restoreButton).toBeDisabled();
    });

    // Resolve inspection -> Select File and Restore Backup re-enable
    await act(async () => {
      inspectDeferred.resolve({
        has_database: true,
        has_encrypted_identity: false,
        has_legacy_identity: false,
      });
      await inspectDeferred.promise;
    });

    await waitFor(() => {
      expect(selectFileButton).toBeEnabled();
      expect(restoreButton).toBeEnabled();
    });

    // Start restore -> confirm dialog -> Select File disables while restore_app_backup is in flight
    await user.click(restoreButton);
    const dlg = await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i });
    await user.click(within(dlg).getByRole('button', { name: /^Restore Backup$/i }));
    await waitFor(() => {
      expect(selectFileButton).toBeDisabled();
      expect(screen.getByRole('button', { name: /Restoring\.\.\./i })).toBeDisabled();
    });

    // Complete restore -> Select File re-enables
    await act(async () => {
      restoreDeferred.resolve('Workspace restored successfully from /backups/restore-1.zip.');
      await restoreDeferred.promise;
    });

    await waitFor(() => {
      expect(selectFileButton).toBeEnabled();
      expect(
        screen.getByText(/Workspace restored successfully from \/backups\/restore-1\.zip\./i)
      ).toBeInTheDocument();
    });
  });

  it('discards stale out-of-order inspect_app_backup responses and errors when a newer archive is selected', async () => {
    const dialog1 = createDeferred<string | null>();
    const dialog2 = createDeferred<string | null>();
    const dialogQueue = [dialog1, dialog2];

    const inspect1 = createDeferred<BackupArchiveInfo>();
    const inspect2 = createDeferred<BackupArchiveInfo>();

    harness.setCommandHandler('pick_backup_restore_dialog', () => {
      return dialogQueue.shift()?.promise ?? Promise.resolve(null);
    });
    harness.setCommandHandler('inspect_app_backup', (args) => {
      if (args.filePath === '/backups/old-encrypted.zip') {
        return inspect1.promise;
      }
      return inspect2.promise;
    });

    render(<BackupSettings />);

    const selectFileButton = screen.getByRole('button', { name: /Select File\.\.\./i });
    const restoreInput = screen.getByPlaceholderText(
      /Click Select File to choose a p2pstud backup ZIP archive/i
    ) as HTMLInputElement;

    // Trigger two overlapping file-dialog invocations before either resolves
    fireEvent.click(selectFileButton);
    fireEvent.click(selectFileButton);
    expect(harness.getCalls('pick_backup_restore_dialog')).toHaveLength(2);

    // First dialog resolves -> starts inspect #1
    await act(async () => {
      dialog1.resolve('/backups/old-encrypted.zip');
      await dialog1.promise;
    });
    expect(restoreInput.value).toBe('/backups/old-encrypted.zip');
    expect(selectFileButton).toBeDisabled();

    // Second dialog resolves -> supersedes inspect #1 and starts inspect #2
    await act(async () => {
      dialog2.resolve('/backups/new-catalog-only.zip');
      await dialog2.promise;
    });
    expect(restoreInput.value).toBe('/backups/new-catalog-only.zip');
    expect(selectFileButton).toBeDisabled();

    // Newer inspect #2 resolves first (catalog-only, no passphrase required)
    await act(async () => {
      inspect2.resolve({
        has_database: true,
        has_encrypted_identity: false,
        has_legacy_identity: false,
      });
      await inspect2.promise;
    });

    await waitFor(() => {
      expect(selectFileButton).toBeEnabled();
      expect(screen.getByRole('button', { name: /Restore Backup/i })).toBeEnabled();
    });
    expect(screen.queryByLabelText(/Backup Passphrase/i)).not.toBeInTheDocument();

    // Stale inspect #1 resolves late with has_encrypted_identity: true -> must be discarded
    await act(async () => {
      inspect1.resolve({
        has_database: true,
        has_encrypted_identity: true,
        has_legacy_identity: false,
      });
      await inspect1.promise;
    });

    expect(restoreInput.value).toBe('/backups/new-catalog-only.zip');
    expect(screen.queryByLabelText(/Backup Passphrase/i)).not.toBeInTheDocument();
  });

  it('ignores stale inspect_app_backup errors and keeps Select File disabled until the newer inspection finishes', async () => {
    const dialog1 = createDeferred<string | null>();
    const dialog2 = createDeferred<string | null>();
    const dialogQueue = [dialog1, dialog2];

    const inspect1 = createDeferred<BackupArchiveInfo>();
    const inspect2 = createDeferred<BackupArchiveInfo>();

    harness.setCommandHandler('pick_backup_restore_dialog', () => {
      return dialogQueue.shift()?.promise ?? Promise.resolve(null);
    });
    harness.setCommandHandler('inspect_app_backup', (args) => {
      if (args.filePath === '/backups/corrupt-old.zip') {
        return inspect1.promise;
      }
      return inspect2.promise;
    });

    render(<BackupSettings />);

    const selectFileButton = screen.getByRole('button', { name: /Select File\.\.\./i });
    fireEvent.click(selectFileButton);
    fireEvent.click(selectFileButton);

    await act(async () => {
      dialog1.resolve('/backups/corrupt-old.zip');
      await dialog1.promise;
    });
    await act(async () => {
      dialog2.resolve('/backups/valid-new.zip');
      await dialog2.promise;
    });

    // Stale inspect #1 rejects while inspect #2 is still pending
    await act(async () => {
      inspect1.reject(new Error('Corrupt ZIP header'));
      await Promise.resolve();
    });

    // Error must be dropped and Select File must remain disabled until inspect #2 settles
    expect(screen.queryByText(/Could not inspect backup archive/i)).not.toBeInTheDocument();
    expect(selectFileButton).toBeDisabled();

    await act(async () => {
      inspect2.resolve({
        has_database: true,
        has_encrypted_identity: true,
        has_legacy_identity: false,
      });
      await inspect2.promise;
    });

    await waitFor(() => {
      expect(selectFileButton).toBeEnabled();
      expect(screen.getByLabelText(/Backup Passphrase/i)).toBeInTheDocument();
    });
    expect(screen.queryByText(/Could not inspect backup archive/i)).not.toBeInTheDocument();
  });

  it('clears stale restorePath and archiveInfo when restore_app_backup rejects due to expired native file picker approval', async () => {
    const user = userEvent.setup();
    vi.spyOn(window, 'confirm').mockReturnValue(true);

    harness.state.backupArchiveInfoByPath['/backups/restore-1.zip'] = {
      has_database: true,
      has_encrypted_identity: true,
      has_legacy_identity: false,
    };

    render(<BackupSettings />);

    const restoreInput = screen.getByPlaceholderText(
      /Click Select File to choose a p2pstud backup ZIP archive/i
    ) as HTMLInputElement;
    const restoreButton = screen.getByRole('button', { name: /Restore Backup/i });

    await user.click(screen.getByRole('button', { name: /Select File\.\.\./i }));
    await waitFor(() => {
      expect(restoreInput.value).toBe('/backups/restore-1.zip');
      expect(screen.getByLabelText(/Backup Passphrase/i)).toBeInTheDocument();
    });

    await user.type(screen.getByLabelText(/Backup Passphrase/i), 'correct-horse-battery');
    harness.failNext(
      'restore_app_backup',
      'Restore path approval expired — please re-select the archive via the native file picker.'
    );

    await user.click(restoreButton);
    const dlg = await screen.findByRole('alertdialog', { name: /Confirm Backup Restore/i });
    await user.click(within(dlg).getByRole('button', { name: /^Restore Backup$/i }));

    await waitFor(() => {
      expect(screen.getByText(/Restore failed:.*native file picker/i)).toBeInTheDocument();
    });
    expect(restoreInput.value).toBe('');
    expect(screen.queryByLabelText(/Backup Passphrase/i)).not.toBeInTheDocument();
    expect(restoreButton).toBeDisabled();
  });
});
