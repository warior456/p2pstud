import React, { useState, useMemo, useCallback, useEffect, useRef } from 'react';
import { 
  Folder, 
  FileText, 
  Cloud, 
  CircleArrowUp, 
  Pin, 
  LoaderCircle, 
  EllipsisVertical,
  Download,
  Eye,
  Copy,
  Check,
  Trash,
  HardDriveDownload,
  TriangleExclamationPoint,
  User,
  Vote,
  Sprout,
  FolderInput,
  Shield,
  Clock,
  Star,
  ThumbsUp,
  ThumbsDown,
  ShieldExclamationPoint,
  Archive,
  Ban
} from 'lucide-react';
import { FileEntry } from '../../types';
import { isSameNodeId } from '../../utils/nodeId';
import { formatBytes } from '../../utils/formatters';
import { IconButton, StatusBanner } from '../ui';
import { ActionMenu, ActionMenuEntry } from '../ui/ActionMenu';
import { InteractiveRow, InteractiveRowPrimaryButton } from '../ui/InteractiveRow';
import { TargetCheckbox } from '../ui/TargetCheckbox';
import { useDialog } from '../Modals/DialogProvider';

interface FileRowProps {
  file: FileEntry;
  isSelected?: boolean;
  onToggleSelect?: (hash: string) => void;
  currentUserId?: string | null;
  onClick: (file: FileEntry) => void;
  onPin: (hash: string) => void;
  onUnpin: (hash: string) => void;
  onDownload: (hash: string) => void;
  onSaveAs?: (hash: string) => void;
  onOpenExternal?: (hash: string) => void;
  onPreview: (hash: string) => void;
  onDelete?: (hash: string) => void;
  onVoteDelete?: (hash: string) => void;
  onUnvoteDelete?: (hash: string) => void;
  onVoteKeep?: (hash: string) => void;
  onUnvoteKeep?: (hash: string) => void;
  onEvictLocal?: (hash: string) => void;
  onMove?: (hash: string) => void;
  onMoveToFolder?: (sourceHash: string, targetFolderName: string) => void;
  onRate?: (hash: string, rating: 1 | -1 | 0) => void;
  onToggleStar?: (hash: string) => void;
  onReportDangerous?: (hash: string, reason: string) => void;
  onExportFolderZip?: (folderName: string) => void;
  onDeleteFolder?: (folderName: string) => void;
  onBlockFile?: (hash: string) => void;
  onInspectSecurity?: (file: FileEntry) => void;
  onNotify?: (message: string, variant?: 'info' | 'success' | 'error') => void;
}

export const DANGEROUS_EXTENSIONS = [
  '.exe', '.bat', '.cmd', '.msi', '.msp', '.mst', '.ps1', '.ps2', '.psm1', '.psd1',
  '.sh', '.bash', '.command', '.elf', '.bin', '.appimage', '.deb', '.rpm', '.pkg', '.dmg', '.app',
  '.dll', '.so', '.dylib', '.vbs', '.js', '.jse', '.vbe', '.wsf', '.wsh', '.scr', '.pif',
  '.lnk', '.url', '.hta', '.jar', '.iso', '.img', '.vhd', '.vhdx', '.com', '.cpl', '.reg', '.inf', '.msc', '.gadget',
  '.html', '.htm', '.xhtml', '.svg',
  '.doc', '.xls', '.ppt', '.docm', '.xlsm', '.pptm', '.dotm', '.xltm', '.potm', '.ppam', '.xlam', '.sldm',
];

export function isDangerousFile(filename: string): boolean {
  const lower = filename.toLowerCase();
  return DANGEROUS_EXTENSIONS.some((ext) => lower.endsWith(ext));
}

export const FileRow: React.FC<FileRowProps> = React.memo(({
  file,
  isSelected = false,
  onToggleSelect,
  currentUserId,
  onClick,
  onPin,
  onUnpin,
  onDownload,
  onSaveAs,
  onOpenExternal,
  onPreview,
  onDelete,
  onVoteDelete,
  onUnvoteDelete,
  onVoteKeep,
  onUnvoteKeep,
  onEvictLocal,
  onMove,
  onMoveToFolder,
  onRate,
  onToggleStar,
  onReportDangerous,
  onExportFolderZip,
  onDeleteFolder,
  onBlockFile,
  onInspectSecurity,
  onNotify,
}) => {
  const [menuOpen, setMenuOpen] = useState(false);
  const [isDragTarget, setIsDragTarget] = useState(false);
  const [copiedHash, setCopiedHash] = useState(false);
  const [copyError, setCopyError] = useState<string | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const mountedRef = useRef(true);
  const { confirm, prompt, notify, dialogHost } = useDialog();

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (copyTimerRef.current !== null) {
        clearTimeout(copyTimerRef.current);
        copyTimerRef.current = null;
      }
    };
  }, []);

  const {
    isOwner,
    isSoleSeed,
    deleteVotes,
    keepVotes,
    hasVotedDelete,
    hasVotedKeep,
    deleteRatio,
    isScheduledForDeletion,
    timeRemaining,
  } = useMemo(() => {
    const owner = Boolean(
      file.owner_node_id && currentUserId && isSameNodeId(file.owner_node_id, currentUserId)
    );
    const soleSeed = (file.seeds_count ?? 1) <= 1;
    const dVotes = file.delete_votes || [];
    const kVotes = file.keep_votes || [];
    const votedDelete = Boolean(currentUserId && dVotes.some((v) => isSameNodeId(v, currentUserId)));
    const votedKeep = Boolean(currentUserId && kVotes.some((v) => isSameNodeId(v, currentUserId)));

    const totalVotes = dVotes.length + kVotes.length;
    const ratio = totalVotes > 0 ? Math.round((dVotes.length / totalVotes) * 100) : 0;

    const nowSecs = Math.floor(Date.now() / 1000);
    const scheduled = Boolean(file.deletion_scheduled_at && file.deletion_scheduled_at > nowSecs);
    const remainingSecs = scheduled ? (file.deletion_scheduled_at || 0) - nowSecs : 0;
    const remainingHours = Math.floor(remainingSecs / 3600);
    const remainingMins = Math.floor((remainingSecs % 3600) / 60);
    const remaining = remainingHours > 0 ? `${remainingHours}h ${remainingMins}m` : `${remainingMins}m`;

    return {
      isOwner: owner,
      isSoleSeed: soleSeed,
      deleteVotes: dVotes,
      keepVotes: kVotes,
      hasVotedDelete: votedDelete,
      hasVotedKeep: votedKeep,
      deleteRatio: ratio,
      isScheduledForDeletion: scheduled,
      timeRemaining: remaining,
    };
  }, [file, currentUserId]);

  const handleActivate = useCallback(() => {
    onClick(file);
  }, [onClick, file]);

  const copyHash = async (e?: React.MouseEvent | Event) => {
    e?.stopPropagation?.();
    if (copyTimerRef.current !== null) {
      clearTimeout(copyTimerRef.current);
      copyTimerRef.current = null;
    }
    try {
      if (!navigator.clipboard?.writeText) {
        throw new Error('Clipboard API unavailable');
      }
      await navigator.clipboard.writeText(file.hash);
      if (!mountedRef.current) return;
      setCopyError(null);
      setCopiedHash(true);
      onNotify?.(`Copied hash for "${file.name}" to clipboard.`, 'success');
      copyTimerRef.current = setTimeout(() => {
        copyTimerRef.current = null;
        if (mountedRef.current) {
          setCopiedHash(false);
        }
      }, 2000);
    } catch (err) {
      console.warn('Failed to copy file hash:', err);
      if (!mountedRef.current) return;
      setCopiedHash(false);
      const message = `Could not copy hash for "${file.name}" to clipboard.`;
      if (onNotify) {
        onNotify(message, 'error');
      } else {
        setCopyError(message);
        copyTimerRef.current = setTimeout(() => {
          copyTimerRef.current = null;
          if (mountedRef.current) {
            setCopyError(null);
          }
        }, 5000);
      }
    }
  };

  const handleSafeAction = async (action: () => void, isDangerousPrompt: string) => {
    if (file.is_quarantined) {
      const proceed = await confirm({
        title: 'Quarantined File Security Alert',
        message: `SECURITY ALERT: "${file.name}" is currently QUARANTINED by community safety consensus.\n\nAre you sure you want to proceed?`,
        confirmLabel: 'Proceed Anyway',
        cancelLabel: 'Cancel',
        variant: 'danger',
      });
      if (!proceed) return;
    }

    if (isDangerousFile(file.name)) {
      const proceed = await confirm({
        title: 'Executable or Script Security Warning',
        message: `SECURITY WARNING: "${file.name}" is an executable or script (${isDangerousPrompt}). Running untrusted software downloaded over P2P may harm your computer.\n\nDo you want to proceed?`,
        confirmLabel: 'Proceed Anyway',
        cancelLabel: 'Cancel',
        variant: 'warning',
      });
      if (!proceed) return;
    }

    action();
  };

  const renderBadge = () => {
    switch (file.sync_state) {
      case 'cloud_only':
        return (
          <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-xs font-medium bg-gray-100 text-gray-600">
            <Cloud className="w-3.5 h-3.5 text-gray-500" />
            Cloud Only
          </span>
        );
      case 'cached':
        return (
          <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-xs font-medium bg-blue-50 text-blue-700">
            <CircleArrowUp className="w-3.5 h-3.5 text-blue-500" />
            Seeding
          </span>
        );
      case 'pinned':
        return (
          <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-xs font-medium bg-green-50 text-green-700">
            <Pin className="w-3.5 h-3.5 text-green-600 fill-green-600" />
            Pinned
          </span>
        );
      case 'downloading':
        return (
          <span className="inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-xs font-medium bg-orange-50 text-orange-700 border border-orange-200/70 whitespace-nowrap">
            <LoaderCircle
              className="w-3.5 h-3.5 text-orange-500 animate-spin motion-reduce:animate-none"
              aria-hidden="true"
            />
            {typeof file.download_progress === 'number'
              ? `${file.download_progress}%`
              : 'Downloading...'}
          </span>
        );
    }
  };

  // Wave 3.4: Build menu items lazily only when ActionMenu is opened.
  const getMenuItems = (): ActionMenuEntry[] => {
    const menuItems: ActionMenuEntry[] = [];
    const requiresSafetyConfirm = Boolean(file.is_quarantined || isDangerousFile(file.name));

    if (file.is_dir) {
      menuItems.push({
        id: 'open-folder',
        label: 'Open Folder',
        icon: <Folder className="w-3.5 h-3.5 text-blue-500" />,
        restoreFocus: false,
        onSelect: handleActivate,
      });
      if (onExportFolderZip) {
        menuItems.push({
          id: 'export-folder-zip',
          label: 'Export Folder as ZIP',
          icon: <Archive className="w-3.5 h-3.5 text-amber-600" />,
          title: 'Export this folder as a compressed ZIP archive',
          restoreFocus: false,
          onSelect: () => onExportFolderZip(file.name),
        });
      }
      if (onDeleteFolder) {
        menuItems.push({ id: 'sep-folder-delete', type: 'separator' });
        menuItems.push({
          id: 'delete-folder',
          label: 'Delete Folder',
          icon: <Trash className="w-3.5 h-3.5 text-red-600" />,
          className: 'hover:bg-red-50 text-red-600 font-medium cursor-pointer',
          restoreFocus: false,
          onSelect: () => onDeleteFolder(file.name),
        });
      }
    } else {
      menuItems.push({
        id: 'preview',
        label: 'Preview',
        icon: <Eye className="w-3.5 h-3.5" />,
        restoreFocus: false,
        onSelect: () => {
          void handleSafeAction(() => onPreview(file.hash), 'Preview');
        },
      });
      menuItems.push({
        id: 'download',
        label: 'Save to Downloads Folder',
        icon: <Download className="w-3.5 h-3.5" />,
        ...(requiresSafetyConfirm ? { restoreFocus: false } : {}),
        onSelect: () => {
          void handleSafeAction(() => onDownload(file.hash), 'Download');
        },
      });
      if (onSaveAs) {
        menuItems.push({
          id: 'save-as',
          label: 'Save As...',
          icon: <HardDriveDownload className="w-3.5 h-3.5 text-blue-600" />,
          ...(requiresSafetyConfirm ? { restoreFocus: false } : {}),
          onSelect: () => {
            void handleSafeAction(() => onSaveAs(file.hash), 'Save As');
          },
        });
      }
      if (onOpenExternal) {
        menuItems.push({
          id: 'open-external',
          label: 'Open with System Viewer',
          icon: <Eye className="w-3.5 h-3.5 text-indigo-600" />,
          title: "Open this file in your operating system's default application",
          ...(requiresSafetyConfirm ? { restoreFocus: false } : {}),
          onSelect: () => {
            void handleSafeAction(() => onOpenExternal(file.hash), 'Open');
          },
        });
      }
      if (file.sync_state === 'pinned') {
        menuItems.push({
          id: 'unpin',
          label: 'Unpin from Offline',
          icon: <Pin className="w-3.5 h-3.5" />,
          onSelect: () => onUnpin(file.hash),
        });
      } else {
        menuItems.push({
          id: 'pin',
          label: 'Keep Offline (Pin)',
          icon: <Pin className="w-3.5 h-3.5 text-green-600" />,
          onSelect: () => onPin(file.hash),
        });
      }
      if (onMove) {
        menuItems.push({
          id: 'move',
          label: 'Move to Folder...',
          icon: <FolderInput className="w-3.5 h-3.5 text-blue-600" />,
          restoreFocus: false,
          onSelect: () => onMove(file.hash),
        });
      }
      if (file.sync_state !== 'cloud_only' && onEvictLocal) {
        menuItems.push({
          id: 'evict-local',
          label: 'Free Local Disk Space',
          icon: (
            <HardDriveDownload
              className={`w-3.5 h-3.5 ${isSoleSeed ? 'text-amber-500' : 'text-gray-500'}`}
            />
          ),
          badge: isSoleSeed ? (
            <span className="ml-auto text-[9px] font-semibold text-amber-700 bg-amber-50 px-1 py-0.5 rounded border border-amber-200">
              Sole Seed
            </span>
          ) : undefined,
          className: `hover:bg-gray-100 ${isSoleSeed ? 'text-gray-400' : 'text-gray-700'}`,
          title: isSoleSeed
            ? 'You are the only active seed! Eviction is blocked to prevent permanent file loss.'
            : 'Remove local copy to free space; file stays in cloud catalog',
          keepOpen: isSoleSeed,
          onSelect: () => {
            if (isSoleSeed) {
              const msg = `Cannot remove "${file.name}" from local disk: You are currently the ONLY active seed in the swarm! Wait until another peer caches it, or vote to delete the file.`;
              if (onNotify) {
                onNotify(msg, 'error');
              } else {
                notify(msg, { variant: 'warning' });
                setCopyError(msg);
              }
              return;
            }
            onEvictLocal(file.hash);
          },
        });
      }
      menuItems.push({ id: 'sep-file-actions', type: 'separator' });
    }

    menuItems.push({
      id: 'copy-hash',
      label: 'Copy Hash (BLAKE3)',
      icon: <Copy className="w-3.5 h-3.5" />,
      onSelect: copyHash,
    });

    if (
      !file.is_dir &&
      onInspectSecurity &&
      (file.is_quarantined || (file.quarantine_report_count || 0) > 0)
    ) {
      menuItems.push({
        id: 'inspect-security',
        label: 'View Threat Details',
        icon: <ShieldExclamationPoint className="w-3.5 h-3.5 text-amber-600" />,
        className: 'hover:bg-amber-50 text-amber-800 font-medium',
        restoreFocus: false,
        onSelect: () => onInspectSecurity(file),
      });
    }

    if (!file.is_dir && onReportDangerous) {
      menuItems.push({
        id: 'report-dangerous',
        label: 'Report Dangerous / Malicious',
        icon: <ShieldExclamationPoint className="w-3.5 h-3.5 text-red-600" />,
        className: 'hover:bg-red-50 text-red-600',
        restoreFocus: false,
        onSelect: () => {
          void prompt({
            title: 'Report Dangerous File',
            message: `Report "${file.name}" for security quarantine.\nProvide a reason (e.g. malware, trojan, phishing, scam):`,
            label: 'Security report reason',
            placeholder: 'e.g. malware, trojan, phishing...',
            confirmLabel: 'Submit Report',
            required: true,
          }).then((reason) => {
            if (reason && reason.trim()) {
              onReportDangerous(file.hash, reason.trim());
            }
          });
        },
      });
    }

    if (!file.is_dir && onBlockFile) {
      menuItems.push({
        id: 'block-file',
        label: 'Block & Purge Locally',
        icon: <Ban className="w-3.5 h-3.5 text-rose-700" />,
        className: 'hover:bg-rose-50 text-rose-700',
        title: 'Permanently remove from local disk and block future sync',
        restoreFocus: false,
        onSelect: () => {
          void confirm({
            title: 'Block & Purge File Locally',
            message: `Block and purge "${file.name}" locally?\n\nThis will permanently delete the file from your disk and ignore all swarm announcements for this content.`,
            confirmLabel: 'Block & Purge',
            cancelLabel: 'Cancel',
            variant: 'danger',
          }).then((accepted) => {
            if (accepted) {
              onBlockFile(file.hash);
            }
          });
        },
      });
    }

    if (!file.is_dir) {
      menuItems.push({ id: 'sep-file-governance', type: 'separator' });
      if (isOwner) {
        menuItems.push({
          id: 'delete-my-file',
          label: 'Delete My File',
          icon: <Trash className="w-3.5 h-3.5 text-red-600" />,
          className: 'hover:bg-red-50 text-red-600 font-medium',
          restoreFocus: false,
          onSelect: () => {
            if (onDelete) onDelete(file.hash);
          },
        });
      } else {
        if (hasVotedKeep) {
          menuItems.push({
            id: 'unvote-keep',
            label: `Retract Keep Vote (${keepVotes.length} 🛡️)`,
            icon: <Shield className="w-3.5 h-3.5 text-emerald-600 fill-emerald-600" />,
            className: 'hover:bg-emerald-50 text-emerald-800 font-medium',
            title: 'Retract your vote to keep this file',
            onSelect: () => {
              if (onUnvoteKeep) onUnvoteKeep(file.hash);
            },
          });
        } else {
          menuItems.push({
            id: 'vote-keep',
            label: `Defend / Vote to Keep (${keepVotes.length} 🛡️)`,
            icon: <Shield className="w-3.5 h-3.5 text-emerald-600" />,
            className: 'hover:bg-emerald-50 text-emerald-800 font-medium',
            title: 'Vote to KEEP/DEFEND this file against community deletion',
            onSelect: () => {
              if (onVoteKeep) onVoteKeep(file.hash);
            },
          });
        }

        if (hasVotedDelete) {
          menuItems.push({
            id: 'unvote-delete',
            label: `Retract Delete Vote (${deleteVotes.length} 🗑️)`,
            icon: <Vote className="w-3.5 h-3.5 text-amber-600" />,
            className: 'hover:bg-amber-50 text-amber-800 font-medium',
            title: 'Retract your vote to delete this file',
            onSelect: () => {
              if (onUnvoteDelete) onUnvoteDelete(file.hash);
            },
          });
        } else {
          menuItems.push({
            id: 'vote-delete',
            label: `Vote to Delete (${deleteVotes.length} 🗑️)`,
            icon: <Vote className="w-3.5 h-3.5 text-amber-600" />,
            className: 'hover:bg-amber-50 text-amber-800 font-medium',
            title:
              'Vote to delete this file. Requires 3 community votes and >= 86% ratio to schedule deletion.',
            restoreFocus: false,
            onSelect: () => {
              if (onVoteDelete) onVoteDelete(file.hash);
            },
          });
        }
      }
    }

    return menuItems;
  };

  return (
    <>
    <InteractiveRow
      onActivate={handleActivate}
      onOpenContextMenu={() => setMenuOpen(true)}
      draggable={!file.is_dir}
      onDragStart={(e) => {
        if (!file.is_dir) {
          e.dataTransfer.setData('text/p2pstud-hash', file.hash);
          e.dataTransfer.setData('text/plain', file.name);
        }
      }}
      onDragOver={(e) => {
        if (file.is_dir) {
          e.preventDefault();
          e.stopPropagation();
          setIsDragTarget(true);
        }
      }}
      onDragLeave={() => {
        if (file.is_dir) {
          setIsDragTarget(false);
        }
      }}
      onDrop={(e) => {
        if (file.is_dir) {
          e.preventDefault();
          e.stopPropagation();
          setIsDragTarget(false);
          const hash = e.dataTransfer.getData('text/p2pstud-hash');
          if (hash && onMoveToFolder) {
            onMoveToFolder(hash, file.name);
          }
        }
      }}
      className={`group flex items-center justify-between px-4 py-3 hover:bg-gray-50 border-b border-gray-100 cursor-pointer relative transition-all ${
        isSelected ? 'bg-blue-50/50' : ''
      } ${file.is_quarantined ? 'bg-red-50/40 border-red-100' : ''} ${
        isDragTarget ? 'bg-blue-100/70 border-blue-400 ring-2 ring-blue-400/50' : ''
      }`}
    >
      <div className="flex items-center gap-3 overflow-hidden">
        {/* Selection Checkbox */}
        {onToggleSelect && !file.is_dir && (
          <TargetCheckbox
            checked={isSelected}
            stopPropagation
            onChange={(e) => {
              e.stopPropagation();
              onToggleSelect(file.hash);
            }}
            onClick={(e) => e.stopPropagation()}
            className="w-4 h-4 rounded border-gray-300 text-blue-600 focus:ring-blue-500 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-1 cursor-pointer shrink-0"
            aria-label={`Select ${file.name}`}
          />
        )}

        {/* Star Button for study prioritization */}
        {!file.is_dir && onToggleStar && (
          <IconButton
            label={file.is_starred ? `Remove star from ${file.name}` : `Star ${file.name}`}
            aria-pressed={Boolean(file.is_starred)}
            title={file.is_starred ? 'Remove star' : 'Star file for quick access'}
            onClick={(e) => {
              e.stopPropagation();
              onToggleStar(file.hash);
            }}
            className="p-1 rounded text-fg-icon hover:text-status-warning transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-1"
          >
            <Star
              className={`w-4 h-4 ${
                file.is_starred ? 'text-status-warning fill-status-warning' : 'hover:text-status-warning'
              }`}
            />
          </IconButton>
        )}

        {file.is_dir ? (
          <Folder className="w-5 h-5 text-blue-500 fill-blue-50 shrink-0" />
        ) : file.is_quarantined ? (
          <ShieldExclamationPoint className="w-5 h-5 text-red-600 shrink-0 animate-pulse motion-reduce:animate-none" />
        ) : (
          <FileText className="w-5 h-5 text-fg-icon shrink-0" />
        )}

        <div className="flex flex-col truncate">
          <div className="flex items-center gap-2 truncate">
            <InteractiveRowPrimaryButton
              onClick={handleActivate}
              className={`text-sm font-medium truncate ${
                file.is_quarantined ? 'text-red-900 line-through' : 'text-gray-800'
              }`}
            >
              {file.name}
            </InteractiveRowPrimaryButton>

            {file.is_quarantined ? (
              <button
                type="button"
                onClick={(e) => {
                  e.stopPropagation();
                  onInspectSecurity?.(file);
                }}
                aria-label={`Inspect security details for quarantined file ${file.name} (${file.quarantine_report_count || 5} reports)`}
                className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-[10px] font-bold bg-red-100 text-red-800 border border-red-300 hover:bg-red-200 cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-red-500 focus-visible:ring-inset"
                title={`Quarantined by community security reports (${file.quarantine_report_count || 5}+ reports). Click to inspect threat details.`}
              >
                <ShieldExclamationPoint className="w-3 h-3 text-red-600" />
                ⛔ Quarantined ({file.quarantine_report_count || 5} reports)
              </button>
            ) : (file.quarantine_report_count || 0) > 0 ? (
              <button
                type="button"
                onClick={(e) => {
                  e.stopPropagation();
                  onInspectSecurity?.(file);
                }}
                aria-label={`Inspect security details for flagged file ${file.name} (${file.quarantine_report_count} reports)`}
                className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-[10px] font-semibold bg-amber-100 text-amber-800 border border-amber-300 hover:bg-amber-200 cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-500 focus-visible:ring-inset"
                title={`Reported as suspicious by ${file.quarantine_report_count} peer(s). Click to inspect threat details.`}
              >
                <ShieldExclamationPoint className="w-3 h-3 text-amber-600" />
                ⚠️ Flagged ({file.quarantine_report_count})
              </button>
            ) : null}

            {isScheduledForDeletion ? (
              <span
                className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-[10px] font-bold bg-red-100 text-red-800 border border-red-300 animate-pulse motion-reduce:animate-none"
                title={`Consensus reached (>= 86%). Scheduled for permanent deletion in ${timeRemaining}. Cast a Keep vote to defend and rescue this file!`}
              >
                <Clock className="w-3 h-3 text-red-600" />
                ⚠️ Deleting in {timeRemaining} ({deleteVotes.length}🗑️ / {keepVotes.length}🛡️)
              </span>
            ) : deleteVotes.length > 0 ? (
              <span
                className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded text-[10px] font-semibold bg-amber-100 text-amber-800 border border-amber-300"
                title={`${deleteVotes.length} delete vote(s), ${keepVotes.length} keep vote(s). Delete consensus: ${deleteRatio}%. Deletion requires >= 3 delete votes and >= 86% ratio.`}
              >
                <TriangleExclamationPoint className="w-3 h-3 text-amber-600" />
                {deleteVotes.length}🗑️ {keepVotes.length > 0 ? `| ${keepVotes.length}🛡️` : ''} ({deleteRatio}%)
              </span>
            ) : null}

            {!file.is_dir && !isOwner && (isScheduledForDeletion || deleteVotes.length > 0) && (
              <button
                type="button"
                aria-pressed={hasVotedKeep}
                onClick={(e) => {
                  e.stopPropagation();
                  if (hasVotedKeep) {
                    if (onUnvoteKeep) onUnvoteKeep(file.hash);
                  } else {
                    if (onVoteKeep) onVoteKeep(file.hash);
                  }
                }}
                className={`target-min gap-1 px-2 py-0.5 rounded text-[10px] font-medium transition-colors shadow-2xs focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-emerald-500 focus-visible:ring-inset ${
                  hasVotedKeep
                    ? 'bg-emerald-600 text-white hover:bg-emerald-700'
                    : 'bg-emerald-50 text-emerald-700 border border-emerald-300 hover:bg-emerald-100'
                }`}
                title={hasVotedKeep ? 'Click to retract your keep vote' : 'Click to vote to keep and defend this file from deletion'}
              >
                <Shield className="w-2.5 h-2.5" />
                {hasVotedKeep ? 'Defending' : 'Defend'}
              </button>
            )}

            {!file.is_dir && file.seeds_count !== undefined && (
              <span
                className={`inline-flex items-center gap-1 px-1.5 py-0.5 rounded text-[10px] font-medium border ${
                  file.seeds_count <= 1
                    ? 'bg-amber-50 text-amber-700 border-amber-200'
                    : 'bg-emerald-50 text-emerald-700 border-emerald-200'
                }`}
                title={
                  file.seeds_count <= 1
                    ? 'Only 1 active seed in swarm! The smart cache automatically prioritizes caching and seeding this file.'
                    : `${file.seeds_count} active seeds across the swarm`
                }
              >
                <Sprout className="w-3 h-3" />
                {file.seeds_count} {file.seeds_count === 1 ? 'seed (rare)' : 'seeds'}
              </span>
            )}
          </div>

          <div className="flex items-center gap-2 text-[10px] text-fg-muted mt-0.5">
            {file.is_dir ? (
              <span className="font-medium text-blue-600">
                {file.item_count ?? 0} {file.item_count === 1 ? 'item' : 'items'}
              </span>
            ) : (
              <>
                {file.owner_node_id && (
                  <span
                    className={`flex items-center gap-1 font-mono ${
                      isOwner ? 'text-blue-600 font-semibold' : 'text-gray-500'
                    }`}
                    title={isOwner ? 'You created and own this file' : `Owner Node ID: ${file.owner_node_id}`}
                  >
                    <User className="w-2.5 h-2.5" />
                    {isOwner ? 'You (Owner)' : `Owner: ${file.owner_node_id.slice(0, 8)}...`}
                  </span>
                )}
                <span className="font-mono text-fg-muted" title={`Blob hash: ${file.hash}`}>
                  #{file.hash.slice(0, 8)}...
                </span>
                {copiedHash && (
                  <span
                    role="status"
                    aria-live="polite"
                    className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded bg-emerald-50 text-emerald-700 border border-emerald-200 font-medium"
                  >
                    <Check className="w-2.5 h-2.5" aria-hidden="true" />
                    Copied
                  </span>
                )}
                {copyError && (
                  <StatusBanner
                    urgency="assertive"
                    as="span"
                    className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-rose-50 text-rose-700 border border-rose-200 font-medium"
                  >
                    {copyError}
                  </StatusBanner>
                )}
              </>
            )}
          </div>
        </div>
      </div>

      <div className="flex items-center gap-4">
        {/* Rating Controls (Thumbs up / down) */}
        {!file.is_dir && onRate && (() => {
          const userRating = file.user_rating ?? 0;
          const isUpvoted = userRating === 1;
          const isDownvoted = userRating === -1;
          return (
            <div className="flex items-center gap-1 bg-gray-100/70 rounded-md px-1 py-0.5 text-xs text-gray-600">
              <IconButton
                label={
                  isUpvoted
                    ? `Remove helpful rating for ${file.name}`
                    : `Rate ${file.name} helpful (+1)`
                }
                title={isUpvoted ? 'Remove helpful rating' : 'Helpful study material (+1)'}
                aria-pressed={isUpvoted}
                onClick={(e) => {
                  e.stopPropagation();
                  onRate(file.hash, isUpvoted ? 0 : 1);
                }}
                className={`rounded transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 ${
                  isUpvoted
                    ? 'bg-emerald-100 text-emerald-700 hover:bg-emerald-200'
                    : 'hover:text-emerald-600'
                }`}
              >
                <ThumbsUp className={`w-3 h-3 ${isUpvoted ? 'fill-current' : ''}`} />
              </IconButton>
              <span
                className={`font-mono text-[11px] font-semibold px-0.5 ${
                  (file.net_rating ?? 0) > 0
                    ? 'text-emerald-600'
                    : (file.net_rating ?? 0) < 0
                    ? 'text-red-500'
                    : 'text-gray-500'
                }`}
              >
                {(file.net_rating ?? 0) > 0 ? `+${file.net_rating}` : file.net_rating ?? 0}
              </span>
              <IconButton
                label={
                  isDownvoted
                    ? `Remove low quality rating for ${file.name}`
                    : `Rate ${file.name} low quality (-1)`
                }
                title={isDownvoted ? 'Remove low quality rating' : 'Low quality / inaccurate (-1)'}
                aria-pressed={isDownvoted}
                onClick={(e) => {
                  e.stopPropagation();
                  onRate(file.hash, isDownvoted ? 0 : -1);
                }}
                className={`rounded transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 ${
                  isDownvoted
                    ? 'bg-red-100 text-red-700 hover:bg-red-200'
                    : 'hover:text-red-600'
                }`}
              >
                <ThumbsDown className={`w-3 h-3 ${isDownvoted ? 'fill-current' : ''}`} />
              </IconButton>
            </div>
          );
        })()}

        <span className="text-xs text-fg-muted font-mono w-16 text-right">
          {formatBytes(file.size_bytes)}
        </span>

        <div className="min-w-28 shrink-0 flex justify-end">
          {file.is_dir ? (
            <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-xs font-medium bg-gray-100 text-gray-600">
              Folder
            </span>
          ) : (
            renderBadge()
          )}
        </div>

        <ActionMenu
          getItems={getMenuItems}
          open={menuOpen}
          onOpenChange={setMenuOpen}
          triggerLabel={`Actions for ${file.name}`}
          triggerIcon={<EllipsisVertical className="w-4 h-4" />}
          triggerClassName="inline-flex items-center justify-center min-w-6 min-h-6 p-1 rounded hover:bg-gray-200 text-gray-400 hover:text-gray-600 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-1"
        />
      </div>
    </InteractiveRow>
    {dialogHost}
    </>
  );
});

FileRow.displayName = 'FileRow';
