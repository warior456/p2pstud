import { useState, useEffect, useCallback, useRef } from 'react';
import {
  Archive,
  Download,
  ShieldExclamationPoint,
  CircleCheck,
  Upload,
  RefreshCw,
  Sparkles,
  FolderSearch,
  TriangleExclamationPoint,
  KeyRound,
  Info,
} from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { BackupArchiveInfo, SoleSeedFile, UpdateInfo, UpdateDownloadProgress } from '../../types';
import {
  FormField,
  PassphraseInput,
  ProgressBar,
  RestartRequiredBanner,
  StatusBanner,
  TargetCheckbox,
} from '../ui';
import { useDialog } from '../Modals/DialogProvider';

const MIN_BACKUP_PASSPHRASE_LENGTH = 12;

export function SoftwareUpdatesCard() {
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [swarmMedian, setSwarmMedian] = useState<string | null>(null);
  const [isCheckingUpdate, setIsCheckingUpdate] = useState<boolean>(false);
  const [isDownloadingUpdate, setIsDownloadingUpdate] = useState<boolean>(false);
  const [downloadProgress, setDownloadProgress] = useState<UpdateDownloadProgress | null>(null);
  const [updateActionMsg, setUpdateActionMsg] = useState<string | null>(null);
  const { confirm, notify, dialogHost } = useDialog();

  const fetchUpdateStatus = useCallback(async (isActive: () => boolean = () => true) => {
    try {
      const info = await invoke<UpdateInfo>('check_app_update', { force: false });
      if (!isActive()) return;
      setUpdateInfo(info);
    } catch (err) {
      console.warn('Could not check update status:', err);
    }
    try {
      const swarmInfo = await invoke<{ median_version?: string }>('get_swarm_version_info');
      if (!isActive()) return;
      if (swarmInfo?.median_version) {
        setSwarmMedian(swarmInfo.median_version);
      }
    } catch (err) {
      console.warn('Could not fetch swarm version info:', err);
    }
  }, []);

  useEffect(() => {
    let active = true;
    void fetchUpdateStatus(() => active);

    let unlisten: (() => void) | undefined;
    listen<UpdateDownloadProgress>('update-download-progress', (e) => {
      if (active) {
        setDownloadProgress(e.payload);
      }
    })
      .then((un) => {
        if (!active) {
          un();
        } else {
          unlisten = un;
        }
      })
      .catch(() => {});

    return () => {
      active = false;
      if (unlisten) unlisten();
    };
  }, [fetchUpdateStatus]);

  const handleCheckUpdateNow = async () => {
    setIsCheckingUpdate(true);
    setUpdateActionMsg(null);
    try {
      const info = await invoke<UpdateInfo>('check_app_update', { force: true });
      setUpdateInfo(info);
      if (!info.update_available) {
        setUpdateActionMsg(`You are up to date! Version ${info.current_version} is the latest available.`);
      }
    } catch (err) {
      setUpdateActionMsg(`Update check failed: ${String(err)}`);
    } finally {
      setIsCheckingUpdate(false);
    }
  };

  const handleDownloadUpdate = async () => {
    setIsDownloadingUpdate(true);
    try {
      const msg = await invoke<string>('download_app_update');
      setUpdateActionMsg(msg);
      await fetchUpdateStatus();
    } catch (err) {
      setUpdateActionMsg(`Download failed: ${String(err)}`);
    } finally {
      setIsDownloadingUpdate(false);
    }
  };

  const handleInstallAndRestart = async () => {
    try {
      const soleSeeds = await invoke<SoleSeedFile[]>('get_sole_seed_files');
      if (Array.isArray(soleSeeds) && soleSeeds.length > 0) {
        const proceed = await confirm({
          title: 'Sole-Seed Warning Before Restart',
          message: `Warning: You are currently the ONLY active online seed for ${soleSeeds.length} course file(s). Restarting to install the update will temporarily make those files unavailable to peers.\n\nDo you want to restart and install the update now?`,
          confirmLabel: 'Restart & Install Anyway',
          cancelLabel: 'Cancel',
          variant: 'warning',
        });
        if (!proceed) return;
      }
    } catch (err) {
      const msg = `Could not verify sole-seed files before update: ${String(err)}`;
      setUpdateActionMsg(msg);
      notify(msg, { variant: 'error' });
      return;
    }

    try {
      setUpdateActionMsg('Installing update and restarting...');
      await invoke('install_app_update');
    } catch (err) {
      const msg = `Install and restart failed: ${String(err)}`;
      setUpdateActionMsg(msg);
      notify(msg, { variant: 'error' });
    }
  };

  return (
    <div className="bg-white border border-slate-200 rounded-xl p-5 space-y-4 shadow-xs">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="flex items-start gap-3">
          <div className="w-10 h-10 rounded-lg bg-indigo-50 text-indigo-600 flex items-center justify-center border border-indigo-200 shrink-0">
            <Sparkles className="w-5 h-5" />
          </div>
          <div>
            <h3 className="text-sm font-bold text-slate-900">Software Updates</h3>
            <p className="text-xs text-slate-600 mt-1 leading-relaxed">
              P2P Campus Workspace checks for non-intrusive updates in the background. Updates are prompted strictly on startup or shutdown to prevent study interruptions.
            </p>
          </div>
        </div>
        <button
          type="button"
          onClick={handleCheckUpdateNow}
          disabled={isCheckingUpdate}
          className="px-3 py-1.5 bg-slate-100 hover:bg-slate-200 text-slate-700 rounded-lg text-xs font-semibold flex items-center gap-1.5 transition cursor-pointer disabled:opacity-50 shrink-0"
        >
          <RefreshCw className={`w-3.5 h-3.5 ${isCheckingUpdate ? 'animate-spin' : ''}`} />
          <span>{isCheckingUpdate ? 'Checking...' : 'Check for Updates'}</span>
        </button>
      </div>

      <div className="flex items-center gap-3 text-xs text-slate-700 bg-slate-50 p-3 rounded-lg border border-slate-100 flex-wrap">
        <span>
          Current Installed Version:{' '}
          <strong className="font-mono font-semibold text-slate-900">{updateInfo?.current_version || '...'}</strong>
        </span>
        {swarmMedian && (
          <>
            <span>•</span>
            <span>
              Swarm Median: <strong className="font-mono font-semibold text-blue-700">v{swarmMedian}</strong>
            </span>
          </>
        )}
        <span>•</span>
        <span>
          Latest Available:{' '}
          <strong className="font-mono font-semibold text-slate-900">{updateInfo?.version || '...'}</strong>
        </span>
      </div>

      {updateInfo?.update_available && (
        <div className="bg-indigo-50/80 border border-indigo-200 rounded-lg p-3.5 space-y-2">
          <div className="flex items-center justify-between">
            <div className="text-xs font-bold text-indigo-950">🚀 New Version Available: {updateInfo.version}</div>
            {updateInfo.download_size_bytes > 0 && (
              <span className="text-[10px] font-mono bg-indigo-100 text-indigo-800 px-2 py-0.5 rounded">
                {(updateInfo.download_size_bytes / (1024 * 1024)).toFixed(1)} MB
              </span>
            )}
          </div>
          <p className="text-xs text-indigo-900 leading-relaxed">{updateInfo.notes}</p>
          <div className="pt-1 flex gap-2">
            {updateInfo.is_pending ? (
              <button
                type="button"
                onClick={handleInstallAndRestart}
                className="px-3.5 py-1.5 bg-emerald-600 hover:bg-emerald-700 text-white rounded-lg text-xs font-semibold transition cursor-pointer"
              >
                Restart & Install Now
              </button>
            ) : (
              <button
                type="button"
                onClick={handleDownloadUpdate}
                disabled={isDownloadingUpdate}
                className="px-3.5 py-1.5 bg-indigo-600 hover:bg-indigo-700 disabled:opacity-50 text-white rounded-lg text-xs font-semibold transition cursor-pointer"
              >
                {isDownloadingUpdate ? 'Downloading...' : 'Update on Next Restart'}
              </button>
            )}
          </div>
        </div>
      )}

      {isDownloadingUpdate && downloadProgress && (
        <div className="p-3 bg-indigo-50 border border-indigo-200 rounded-lg space-y-1.5">
          <div className="flex justify-between text-xs text-indigo-950 font-semibold">
            <span>Downloading installer package...</span>
            <span>{downloadProgress.percentage.toFixed(0)}%</span>
          </div>
          <ProgressBar
            value={downloadProgress.percentage}
            label="Installer package download progress"
            className="w-full bg-indigo-200/60 rounded-full h-2 overflow-hidden"
            indicatorClassName="bg-indigo-600 h-2 rounded-full transition-all duration-150"
          />
          <div className="text-[11px] text-indigo-700 font-mono">
            {(downloadProgress.downloaded_bytes / (1024 * 1024)).toFixed(1)} MB
            {downloadProgress.total_bytes > 0
              ? ` / ${(downloadProgress.total_bytes / (1024 * 1024)).toFixed(1)} MB`
              : ''}
          </div>
        </div>
      )}

      <StatusBanner
        urgency={updateActionMsg?.toLowerCase().includes('failed') || updateActionMsg?.toLowerCase().includes('could not') ? 'assertive' : 'polite'}
        visible={Boolean(updateActionMsg)}
        keepMounted
        className="p-3 bg-slate-50 border border-slate-200 rounded-lg text-xs text-slate-800 font-medium"
      >
        {updateActionMsg}
      </StatusBanner>
      {dialogHost}
    </div>
  );
}

export function ExportBackupCard() {
  const [isExporting, setIsExporting] = useState<boolean>(false);
  const [exportMessage, setExportMessage] = useState<string | null>(null);
  const [isSuccess, setIsSuccess] = useState<boolean>(false);
  const [destPath, setDestPath] = useState<string>('');
  const [includeIdentity, setIncludeIdentity] = useState<boolean>(false);
  const [passphrase, setPassphrase] = useState<string>('');
  const [confirmPassphrase, setConfirmPassphrase] = useState<string>('');

  const passphraseChars = Array.from(passphrase).length;
  const isPassphraseBlank = passphrase.length > 0 && !passphrase.trim();
  const isPassphraseLengthMet =
    passphraseChars >= MIN_BACKUP_PASSPHRASE_LENGTH && !isPassphraseBlank;
  const hasConfirmInput = confirmPassphrase.length > 0;
  const isConfirmMatching =
    hasConfirmInput && passphrase.trim().length > 0 && passphrase === confirmPassphrase;
  const isConfirmMismatch = hasConfirmInput && passphrase !== confirmPassphrase;
  const isPassphraseValid = !includeIdentity || (isPassphraseLengthMet && passphrase === confirmPassphrase);

  const handleToggleIncludeIdentity = (checked: boolean) => {
    setIncludeIdentity(checked);
    setExportMessage(null);
    if (!checked) {
      setPassphrase('');
      setConfirmPassphrase('');
    }
  };

  const handleBrowseExportPath = async () => {
    try {
      const chosen = await invoke<string | null>('pick_backup_save_dialog');
      if (chosen) {
        setDestPath(chosen);
      }
    } catch (err) {
      console.error('Failed to open save dialog:', err);
    }
  };

  const handleExportBackup = async () => {
    setExportMessage(null);

    if (includeIdentity) {
      const passphraseChars = Array.from(passphrase).length;
      if (passphraseChars < MIN_BACKUP_PASSPHRASE_LENGTH || !passphrase.trim()) {
        setExportMessage(
          `Passphrase must be at least ${MIN_BACKUP_PASSPHRASE_LENGTH} characters long.`
        );
        setIsSuccess(false);
        return;
      }
      if (passphrase !== confirmPassphrase) {
        setExportMessage('Passphrases do not match.');
        setIsSuccess(false);
        return;
      }
    }

    setIsExporting(true);
    try {
      let targetPath = destPath.trim();
      if (!targetPath) {
        const chosen = await invoke<string | null>('pick_backup_save_dialog');
        if (!chosen) {
          return;
        }
        targetPath = chosen;
        setDestPath(chosen);
      }
      const savedPath = includeIdentity
        ? await invoke<string>('export_app_backup', {
            destPath: targetPath,
            identityPassphrase: passphrase,
          })
        : await invoke<string>('export_app_backup', {
            destPath: targetPath,
          });
      setExportMessage(
        includeIdentity
          ? `Backup successfully saved to: ${savedPath} (includes encrypted identity key).`
          : `Backup successfully saved to: ${savedPath} (catalog only — identity key was not included).`
      );
      setIsSuccess(true);
      setDestPath('');
      setPassphrase('');
      setConfirmPassphrase('');
    } catch (err) {
      const errMsg = String(err);
      setExportMessage(`Export failed: ${errMsg}`);
      setIsSuccess(false);
      // Clear expired/unapproved destination path so the next click re-opens the native save dialog.
      if (errMsg.includes('native save dialog')) {
        setDestPath('');
      }
    } finally {
      setIsExporting(false);
    }
  };

  return (
    <div className="bg-white border border-slate-200 rounded-xl p-5 space-y-4 shadow-xs">
      <div className="flex items-start gap-3">
        <div className="w-10 h-10 rounded-lg bg-blue-50 text-blue-600 flex items-center justify-center border border-blue-200 shrink-0">
          <Archive className="w-5 h-5" />
        </div>
        <div>
          <h3 className="text-sm font-bold text-slate-900">Export Workspace Backup</h3>
          <p className="text-xs text-slate-600 mt-1 leading-relaxed">
            Creates a portable ZIP archive of your workspace catalog (
            <code className="text-blue-700 bg-blue-50 px-1 py-0.5 rounded font-mono text-[11px]">p2pstud.db</code>
            ). Optionally include your passphrase-encrypted Ed25519 node identity key (
            <code className="text-blue-700 bg-blue-50 px-1 py-0.5 rounded font-mono text-[11px]">
              iroh_secret.key.enc
            </code>
            ) to preserve file ownership when migrating devices.
          </p>
        </div>
      </div>

      <div className="bg-slate-50 border border-slate-200 rounded-lg p-3.5 space-y-3">
        <TargetCheckbox
          id="include-encrypted-identity"
          checked={includeIdentity}
          onChange={(e) => handleToggleIncludeIdentity(e.target.checked)}
          wrapperClassName="w-full justify-start gap-2.5"
          className="h-4 w-4 rounded border-slate-300 text-blue-600 focus:ring-blue-500"
        >
          <span className="text-xs font-semibold text-slate-800 flex items-center gap-1.5">
            <KeyRound className="w-3.5 h-3.5 text-blue-600 shrink-0" />
            <span>Include encrypted identity key</span>
          </span>
        </TargetCheckbox>

        {includeIdentity ? (
          <>
            <div className="bg-amber-50 border border-amber-200 rounded-lg p-3 flex items-start gap-2.5 text-xs text-amber-900">
              <ShieldExclamationPoint className="w-4 h-4 text-amber-600 shrink-0 mt-0.5" />
              <span className="leading-relaxed">
                Your identity key will be encrypted with Argon2id + ChaCha20-Poly1305 and stored as{' '}
                <code className="font-mono text-[11px] bg-amber-100 px-1 py-0.5 rounded">
                  iroh_secret.key.enc
                </code>
                . Unencrypted keys are never written to backups. Store this passphrase safely — it cannot be recovered.
              </span>
            </div>

            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <PassphraseInput
                label="Identity Backup Passphrase"
                labelClassName="block text-xs font-semibold text-slate-700"
                className="space-y-1.5"
                showLabel="Show passphrase"
                hideLabel="Hide passphrase"
                autoComplete="new-password"
                value={passphrase}
                onChange={setPassphrase}
                placeholder="At least 12 characters..."
                invalid={isPassphraseBlank || (passphraseChars > 0 && !isPassphraseLengthMet)}
                description={
                  isPassphraseBlank ? (
                    <span className="inline-flex items-center gap-1 text-red-600 font-medium">
                      <TriangleExclamationPoint className="w-3.5 h-3.5 shrink-0" aria-hidden="true" />
                      <span>Passphrase cannot be blank or whitespace only.</span>
                    </span>
                  ) : isPassphraseLengthMet ? (
                    <span className="inline-flex items-center gap-1 text-emerald-700 font-medium">
                      <CircleCheck className="w-3.5 h-3.5 shrink-0" aria-hidden="true" />
                      <span>
                        {passphraseChars} / {MIN_BACKUP_PASSPHRASE_LENGTH} characters minimum met
                      </span>
                    </span>
                  ) : passphraseChars > 0 ? (
                    <span className="inline-flex items-center gap-1 text-amber-700 font-medium">
                      <TriangleExclamationPoint className="w-3.5 h-3.5 shrink-0" aria-hidden="true" />
                      <span>
                        {passphraseChars} / {MIN_BACKUP_PASSPHRASE_LENGTH} characters minimum
                      </span>
                    </span>
                  ) : (
                    <span>
                      0 / {MIN_BACKUP_PASSPHRASE_LENGTH} characters minimum
                    </span>
                  )
                }
                descriptionClassName="text-[11px] text-slate-500"
              />

              <PassphraseInput
                label="Confirm Passphrase"
                labelClassName="block text-xs font-semibold text-slate-700"
                className="space-y-1.5"
                showLabel="Show passphrase confirmation"
                hideLabel="Hide passphrase confirmation"
                autoComplete="new-password"
                value={confirmPassphrase}
                onChange={setConfirmPassphrase}
                placeholder="Re-enter passphrase..."
                invalid={isConfirmMismatch}
                description={
                  isConfirmMismatch ? (
                    <span className="inline-flex items-center gap-1 text-red-600 font-medium">
                      <TriangleExclamationPoint className="w-3.5 h-3.5 shrink-0" aria-hidden="true" />
                      <span>Passphrases do not match.</span>
                    </span>
                  ) : isConfirmMatching ? (
                    <span className="inline-flex items-center gap-1 text-emerald-700 font-medium">
                      <CircleCheck className="w-3.5 h-3.5 shrink-0" aria-hidden="true" />
                      <span>Passphrases match</span>
                    </span>
                  ) : (
                    <span>Re-enter passphrase to confirm.</span>
                  )
                }
                descriptionClassName="text-[11px] text-slate-500"
              />
            </div>
          </>
        ) : (
          <div className="bg-blue-50/70 border border-blue-200 rounded-lg p-3 flex items-start gap-2.5 text-xs text-blue-900">
            <Info className="w-4 h-4 text-blue-600 shrink-0 mt-0.5" />
            <span className="leading-relaxed">
              Catalog-only backup: this archive will contain only{' '}
              <code className="font-mono text-[11px] bg-blue-100 px-1 py-0.5 rounded">p2pstud.db</code>{' '}
              and will not transfer your node identity or file ownership to another device.
            </span>
          </div>
        )}
      </div>

      <FormField
        label="Destination Backup File Path"
        labelClassName="block text-xs font-semibold text-slate-700"
        className="space-y-2"
      >
        {(controlProps) => (
          <div className="flex flex-wrap gap-2">
            <input
              {...controlProps}
              type="text"
              readOnly
              value={destPath}
              placeholder="Click Browse or Export Backup to choose save location..."
              className="flex-1 min-w-[180px] bg-slate-50 border border-slate-300 rounded-lg px-3 py-1.5 text-xs text-slate-900 placeholder-slate-400 shadow-2xs font-mono"
            />
            <button
              type="button"
              onClick={handleBrowseExportPath}
              disabled={isExporting}
              className="px-3 py-1.5 bg-slate-100 hover:bg-slate-200 disabled:opacity-50 text-slate-700 rounded-lg text-xs font-medium flex items-center gap-1 transition cursor-pointer border border-slate-200"
              title="Browse destination folder"
            >
              <FolderSearch className="w-3.5 h-3.5" />
              <span>Browse...</span>
            </button>
            <button
              type="button"
              onClick={handleExportBackup}
              disabled={isExporting || (includeIdentity && !isPassphraseValid)}
              className="px-4 py-1.5 bg-blue-600 hover:bg-blue-700 disabled:opacity-50 text-white rounded-lg text-xs font-semibold flex items-center gap-1.5 shadow-2xs transition cursor-pointer"
            >
              <Download className="w-3.5 h-3.5" />
              <span>{isExporting ? 'Exporting...' : 'Export Backup'}</span>
            </button>
          </div>
        )}
      </FormField>

      <StatusBanner
        urgency={exportMessage && !isSuccess ? 'assertive' : 'polite'}
        visible={Boolean(exportMessage)}
        keepMounted
        className={`p-3 rounded-lg text-xs flex items-center gap-2 font-medium ${
          isSuccess
            ? 'bg-emerald-50 text-emerald-800 border border-emerald-200'
            : 'bg-red-50 text-red-800 border border-red-200'
        }`}
      >
        {isSuccess ? (
          <CircleCheck className="w-4 h-4 text-emerald-600 shrink-0" />
        ) : (
          <TriangleExclamationPoint className="w-4 h-4 text-red-600 shrink-0" />
        )}
        <span>{exportMessage}</span>
      </StatusBanner>
    </div>
  );
}

export function RestoreBackupCard() {
  const [restorePath, setRestorePath] = useState<string>('');
  const [archiveInfo, setArchiveInfo] = useState<BackupArchiveInfo | null>(null);
  const [isInspecting, setIsInspecting] = useState<boolean>(false);
  const [restorePassphrase, setRestorePassphrase] = useState<string>('');
  const [skipIdentityRestore, setSkipIdentityRestore] = useState<boolean>(false);
  const [isRestoring, setIsRestoring] = useState<boolean>(false);
  const [restoreMessage, setRestoreMessage] = useState<string | null>(null);
  const [restoreSuccess, setRestoreSuccess] = useState<boolean>(false);
  const inspectReqIdRef = useRef<number>(0);
  const { confirm, dialogHost } = useDialog();

  const handleBrowseRestorePath = async () => {
    try {
      const chosen = await invoke<string | null>('pick_backup_restore_dialog');
      if (chosen) {
        const reqId = ++inspectReqIdRef.current;
        setRestorePath(chosen);
        setArchiveInfo(null);
        setRestorePassphrase('');
        setSkipIdentityRestore(false);
        setRestoreMessage(null);
        setIsInspecting(true);
        try {
          const info = await invoke<BackupArchiveInfo>('inspect_app_backup', {
            filePath: chosen,
          });
          if (inspectReqIdRef.current !== reqId) return;
          setArchiveInfo(info);
        } catch (inspectErr) {
          if (inspectReqIdRef.current !== reqId) return;
          setRestoreMessage(`Could not inspect backup archive: ${String(inspectErr)}`);
          setRestoreSuccess(false);
        } finally {
          if (inspectReqIdRef.current === reqId) {
            setIsInspecting(false);
          }
        }
      }
    } catch (err) {
      console.error('Failed to open restore dialog:', err);
    }
  };

  const willRestoreEncryptedIdentity =
    Boolean(archiveInfo?.has_encrypted_identity) && !skipIdentityRestore;
  const willRestoreIdentity =
    willRestoreEncryptedIdentity ||
    (Boolean(archiveInfo?.has_legacy_identity) && !skipIdentityRestore);

  const handleRestoreBackup = async () => {
    if (!restorePath.trim()) return;

    if (willRestoreEncryptedIdentity && !restorePassphrase) {
      setRestoreMessage(
        'Please enter the backup passphrase to decrypt the identity key, or select catalog-only restore.'
      );
      setRestoreSuccess(false);
      return;
    }

    const confirmText = willRestoreIdentity
      ? 'Warning: Restoring will overwrite your current workspace catalog database and node identity key with the backup. A safety copy of your current database will be preserved. Do you wish to proceed?'
      : 'Warning: Restoring will overwrite your current workspace catalog database with the backup. Your current node identity key will be kept, and a safety copy of your current database will be preserved. Do you wish to proceed?';

    const accepted = await confirm({
      title: 'Confirm Backup Restore',
      message: confirmText,
      confirmLabel: 'Restore Backup',
      cancelLabel: 'Cancel',
      variant: 'warning',
    });
    if (!accepted) {
      return;
    }

    setIsRestoring(true);
    setRestoreMessage(null);
    try {
      const trimmedRestorePath = restorePath.trim();
      const msg = willRestoreEncryptedIdentity
        ? await invoke<string>('restore_app_backup', {
            filePath: trimmedRestorePath,
            identityPassphrase: restorePassphrase,
          })
        : skipIdentityRestore
          ? await invoke<string>('restore_app_backup', {
              filePath: trimmedRestorePath,
              skipIdentity: true,
            })
          : await invoke<string>('restore_app_backup', {
              filePath: trimmedRestorePath,
            });
      setRestoreMessage(msg);
      setRestoreSuccess(true);
      setRestorePath('');
      setArchiveInfo(null);
      setRestorePassphrase('');
      setSkipIdentityRestore(false);
    } catch (err) {
      const errMsg = String(err);
      setRestoreMessage(`Restore failed: ${errMsg}`);
      setRestoreSuccess(false);
      // Clear expired/unapproved restore path so the user must re-select via the native file picker.
      if (errMsg.includes('native file picker')) {
        setRestorePath('');
        setArchiveInfo(null);
      }
    } finally {
      setIsRestoring(false);
    }
  };

  return (
    <div className="bg-white border border-slate-200 rounded-xl p-5 space-y-4 shadow-xs">
      <div className="flex items-start gap-3">
        <div className="w-10 h-10 rounded-lg bg-emerald-50 text-emerald-600 flex items-center justify-center border border-emerald-200 shrink-0">
          <Upload className="w-5 h-5" />
        </div>
        <div>
          <h3 className="text-sm font-bold text-slate-900">Restore Workspace Backup</h3>
          <p className="text-xs text-slate-600 mt-1 leading-relaxed">
            Restore your workspace catalog database (and encrypted identity key, if included) from an existing{' '}
            <code className="text-emerald-700 bg-emerald-50 px-1 py-0.5 rounded font-mono text-[11px]">.zip</code> backup
            archive.
          </p>
        </div>
      </div>

      <FormField
        label="Backup ZIP Archive Location"
        labelClassName="block text-xs font-semibold text-slate-700"
        className="space-y-2"
      >
        {(controlProps) => (
          <div className="flex flex-wrap gap-2">
            <input
              {...controlProps}
              type="text"
              readOnly
              value={restorePath}
              placeholder="Click Select File to choose a p2pstud backup ZIP archive..."
              className="flex-1 min-w-[180px] bg-slate-50 border border-slate-300 rounded-lg px-3 py-1.5 text-xs text-slate-900 placeholder-slate-400 shadow-2xs font-mono"
            />
            <button
              type="button"
              onClick={handleBrowseRestorePath}
              disabled={isInspecting || isRestoring}
              className="px-3 py-1.5 bg-slate-100 hover:bg-slate-200 disabled:opacity-50 text-slate-700 rounded-lg text-xs font-medium flex items-center gap-1 transition cursor-pointer border border-slate-200"
            >
              <FolderSearch className="w-3.5 h-3.5" />
              <span>Select File...</span>
            </button>
            <button
              type="button"
              onClick={handleRestoreBackup}
              disabled={isRestoring || isInspecting || !restorePath.trim() || !archiveInfo}
              className="px-4 py-1.5 bg-emerald-600 hover:bg-emerald-700 disabled:opacity-50 text-white rounded-lg text-xs font-semibold flex items-center gap-1.5 shadow-2xs transition cursor-pointer"
            >
              <Upload className="w-3.5 h-3.5" />
              <span>{isRestoring ? 'Restoring...' : 'Restore Backup'}</span>
            </button>
          </div>
        )}
      </FormField>

      {archiveInfo && (
        <div className="bg-slate-50 border border-slate-200 rounded-lg p-3.5 space-y-3">
          {archiveInfo.has_encrypted_identity ? (
            <>
              <div className="flex items-start gap-2 text-xs text-slate-800">
                <KeyRound className="w-4 h-4 text-emerald-600 shrink-0 mt-0.5" />
                <span className="leading-relaxed">
                  This backup contains an encrypted identity key (
                  <code className="font-mono text-[11px] bg-emerald-50 text-emerald-800 px-1 py-0.5 rounded">
                    iroh_secret.key.enc
                  </code>
                  ). Enter the backup passphrase to restore both your catalog and node identity.
                </span>
              </div>

              {!skipIdentityRestore && (
                <PassphraseInput
                  label="Backup Passphrase"
                  labelClassName="block text-xs font-semibold text-slate-700"
                  className="space-y-1.5"
                  showLabel="Show restore passphrase"
                  hideLabel="Hide restore passphrase"
                  autoComplete="current-password"
                  value={restorePassphrase}
                  onChange={setRestorePassphrase}
                  placeholder="Enter backup passphrase..."
                />
              )}

              <TargetCheckbox
                id="skip-encrypted-identity-restore"
                checked={skipIdentityRestore}
                onChange={(e) => {
                  setSkipIdentityRestore(e.target.checked);
                  setRestoreMessage(null);
                  if (e.target.checked) {
                    setRestorePassphrase('');
                  }
                }}
                wrapperClassName="w-full justify-start gap-2"
                className="h-4 w-4 rounded border-slate-300 text-emerald-600 focus:ring-emerald-500"
              >
                <span className="text-xs text-slate-700">
                  Restore catalog only (skip encrypted identity key)
                </span>
              </TargetCheckbox>
            </>
          ) : archiveInfo.has_legacy_identity ? (
            <>
              <div className="flex items-start gap-2 text-xs text-amber-900">
                <ShieldExclamationPoint className="w-4 h-4 text-amber-600 shrink-0 mt-0.5" />
                <span className="leading-relaxed">
                  Legacy backup detected: contains both{' '}
                  <code className="font-mono text-[11px] bg-amber-100 px-1 py-0.5 rounded">p2pstud.db</code>{' '}
                  and an unencrypted{' '}
                  <code className="font-mono text-[11px] bg-amber-100 px-1 py-0.5 rounded">iroh_secret.key</code>.
                </span>
              </div>

              <TargetCheckbox
                id="skip-legacy-identity-restore"
                checked={skipIdentityRestore}
                onChange={(e) => {
                  setSkipIdentityRestore(e.target.checked);
                  setRestoreMessage(null);
                }}
                wrapperClassName="w-full justify-start gap-2"
                className="h-4 w-4 rounded border-slate-300 text-emerald-600 focus:ring-emerald-500"
              >
                <span className="text-xs text-slate-700">
                  Restore catalog only (keep current identity key)
                </span>
              </TargetCheckbox>
            </>
          ) : (
            <div className="flex items-start gap-2 text-xs text-slate-700">
              <Info className="w-4 h-4 text-blue-600 shrink-0 mt-0.5" />
              <span className="leading-relaxed">
                Catalog-only backup detected (
                <code className="font-mono text-[11px] bg-slate-200/70 px-1 py-0.5 rounded">p2pstud.db</code>
                ). Your current node identity key will be kept.
              </span>
            </div>
          )}
        </div>
      )}

      {restoreSuccess && restoreMessage ? (
        <RestartRequiredBanner message={restoreMessage} />
      ) : (
        <StatusBanner
          urgency="assertive"
          visible={Boolean(restoreMessage)}
          keepMounted
          className="p-3 rounded-lg text-xs flex items-center gap-2 font-medium bg-red-50 text-red-800 border border-red-200"
        >
          <TriangleExclamationPoint className="w-4 h-4 text-red-600 shrink-0" />
          <span>{restoreMessage}</span>
        </StatusBanner>
      )}
      {dialogHost}
    </div>
  );
}

export function BackupSettings() {
  return (
    <div className="space-y-4">
      <SoftwareUpdatesCard />
      <ExportBackupCard />
      <RestoreBackupCard />
    </div>
  );
}
