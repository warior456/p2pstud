import React from 'react';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { describe, it, expect, vi } from 'vitest';
import { IconButton } from '../components/ui/IconButton';
import { TargetCheckbox } from '../components/ui/TargetCheckbox';
import { CredentialsStep } from '../components/Onboarding/CredentialsStep';
import { FileRow } from '../components/Explorer/FileRow';
import { FileTree } from '../components/Explorer/FileTree';
import { UploadQueueDrawer } from '../components/Explorer/UploadQueueDrawer';
import { TelemetryBar } from '../components/Footer/TelemetryBar';
import { SecurityDetailsModal } from '../components/Modals/SecurityDetailsModal';
import { FileEntry } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(() => Promise.resolve(null)),
}));

describe('Target-size UI Primitives', () => {
  describe('IconButton', () => {
    it('enforces min-w-6 and min-h-6 with default type="button" and forwards events', () => {
      const handleClick = vi.fn();
      const ref = React.createRef<HTMLButtonElement>();

      render(
        <IconButton
          ref={ref}
          onClick={handleClick}
          label="Close panel"
          className="text-gray-400"
        >
          <span>X</span>
        </IconButton>
      );

      const btn = screen.getByRole('button', { name: 'Close panel' });
      expect(btn).toHaveAttribute('type', 'button');
      expect(btn).toHaveClass('min-w-6', 'min-h-6', 'inline-flex', 'items-center', 'justify-center', 'text-gray-400');
      expect(btn.querySelector('span')).toHaveAttribute('aria-hidden', 'true');
      expect(ref.current).toBe(btn);

      fireEvent.click(btn);
      expect(handleClick).toHaveBeenCalledTimes(1);
    });

    it('allows overriding type and disabled attributes', () => {
      const handleClick = vi.fn();
      render(
        <IconButton type="submit" disabled onClick={handleClick} label="Submit icon" title>
          <span>Go</span>
        </IconButton>
      );

      const btn = screen.getByTitle('Submit icon');
      expect(btn).toHaveAttribute('type', 'submit');
      expect(btn).toBeDisabled();
      fireEvent.click(btn);
      expect(handleClick).not.toHaveBeenCalled();
    });
  });

  describe('TargetCheckbox', () => {
    it('wraps native checkbox in a 24x24px (min-w-6 min-h-6) label and forwards change events', () => {
      const handleChange = vi.fn();
      render(
        <TargetCheckbox
          checked={false}
          onChange={handleChange}
          aria-label="Select lecture notes"
          className="w-4 h-4"
        />
      );

      const checkbox = screen.getByRole('checkbox', { name: 'Select lecture notes' });
      const label = checkbox.closest('label');
      expect(label).not.toBeNull();
      expect(label).toHaveClass('min-w-6', 'min-h-6', 'inline-flex', 'items-center', 'justify-center');
      expect(checkbox).toHaveClass('w-4', 'h-4');

      fireEvent.click(checkbox);
      expect(handleChange).toHaveBeenCalledTimes(1);
    });

    it('stops click propagation on the wrapping label when stopPropagation is enabled', () => {
      const handleParentClick = vi.fn();
      const handleChange = vi.fn();

      render(
        <div onClick={handleParentClick}>
          <TargetCheckbox
            checked={false}
            stopPropagation
            onChange={handleChange}
            aria-label="Select row"
          />
        </div>
      );

      const checkbox = screen.getByRole('checkbox', { name: 'Select row' });
      const label = checkbox.closest('label')!;

      fireEvent.click(label);
      expect(handleParentClick).not.toHaveBeenCalled();
      expect(handleChange).toHaveBeenCalledTimes(1);
    });

    it('renders optional inline label children inside the label wrapper', () => {
      const handleChange = vi.fn();
      render(
        <TargetCheckbox checked={true} onChange={handleChange} wrapperClassName="gap-1.5">
          <span>Select All</span>
        </TargetCheckbox>
      );

      const checkbox = screen.getByRole('checkbox', { name: /Select All/i });
      expect(checkbox).toBeChecked();
      expect(checkbox.closest('label')).toHaveClass('min-w-6', 'min-h-6', 'gap-1.5');
    });
  });

  describe('Migrated Controls Target-Size Verification', () => {
    it('applies target-min and pr-16 to CredentialsStep password toggle', () => {
      render(<CredentialsStep onComplete={vi.fn()} />);

      const input = screen.getByPlaceholderText(/e.g. compsci-2026-fall/i);
      expect(input).toHaveClass('pr-16');

      const toggleBtn = screen.getByRole('button', { name: 'Show' });
      expect(toggleBtn).toHaveClass('target-min');
      fireEvent.click(toggleBtn);
      expect(screen.getByRole('button', { name: 'Hide' })).toBeInTheDocument();
    });

    it('enforces 24x24px primitives and stops row click propagation in FileRow', () => {
      const onRowClick = vi.fn();
      const onToggleSelect = vi.fn();
      const onRate = vi.fn();
      const onVoteKeep = vi.fn();

      const file: FileEntry = {
        name: 'Calculus.pdf',
        hash: 'calc123',
        size_bytes: 2048,
        is_dir: false,
        sync_state: 'cached',
        delete_votes: ['peer1'],
        net_rating: 2,
      };

      render(
        <FileRow
          file={file}
          isSelected={false}
          onClick={onRowClick}
          onToggleSelect={onToggleSelect}
          onPin={vi.fn()}
          onUnpin={vi.fn()}
          onDownload={vi.fn()}
          onPreview={vi.fn()}
          onRate={onRate}
          onVoteKeep={onVoteKeep}
        />
      );

      const checkbox = screen.getByRole('checkbox', { name: 'Select Calculus.pdf' });
      expect(checkbox.closest('label')).toHaveClass('min-w-6', 'min-h-6');
      fireEvent.click(checkbox.closest('label')!);
      expect(onToggleSelect).toHaveBeenCalledWith('calc123');
      expect(onRowClick).not.toHaveBeenCalled();

      const defendBtn = screen.getByRole('button', { name: /Defend/i });
      expect(defendBtn).toHaveClass('target-min');
      fireEvent.click(defendBtn);
      expect(onVoteKeep).toHaveBeenCalledWith('calc123');
      expect(onRowClick).not.toHaveBeenCalled();

      const upvoteBtn = screen.getByTitle(/Helpful study material/i);
      const downvoteBtn = screen.getByTitle(/Low quality/i);
      expect(upvoteBtn).toHaveClass('min-w-6', 'min-h-6');
      expect(downvoteBtn).toHaveClass('min-w-6', 'min-h-6');
      fireEvent.click(upvoteBtn);
      expect(onRate).toHaveBeenCalledWith('calc123', 1);
      expect(onRowClick).not.toHaveBeenCalled();
    });

    it('applies TargetCheckbox and target-min in FileTree toolbar', () => {
      const mockFiles: FileEntry[] = [
        {
          name: 'notes.md',
          hash: 'h1',
          size_bytes: 512,
          is_dir: false,
          sync_state: 'cached',
        },
      ];

      render(
        <FileTree
          files={mockFiles}
          selectedHashes={[]}
          onSelectFile={vi.fn()}
          onNavigateFolder={vi.fn()}
          onPin={vi.fn()}
          onUnpin={vi.fn()}
          onDownload={vi.fn()}
          onPreview={vi.fn()}
        />
      );

      const selectAllCheckbox = screen.getByTitle(/Select or deselect all files/i);
      expect(selectAllCheckbox.closest('label')).toHaveClass('min-w-6', 'min-h-6');

      const offlineBtn = screen.getByRole('button', { name: /Offline Ready/i });
      const starredBtn = screen.getByRole('button', { name: /Starred/i });
      expect(offlineBtn).toHaveClass('target-min');
      expect(starredBtn).toHaveClass('target-min');
    });

    it('applies IconButton to UploadQueueDrawer dismiss button and target-min to TelemetryBar & SecurityDetailsModal', async () => {
      const onDismiss = vi.fn();
      const { unmount } = render(
        <>
          <UploadQueueDrawer
            queue={[
              {
                id: 'u1',
                name: 'slides.pdf',
                size_bytes: 1024,
                status: 'completed',
              },
            ]}
            onDismiss={onDismiss}
            onClearAll={vi.fn()}
          />
          <TelemetryBar
            stats={{
              used_bytes: 0,
              quota_bytes: 1024 * 1024 * 1024,
              pinned_bytes: 0,
              peer_count: 1,
              full_mirror: false,
              upload_bytes_per_sec: 0,
              download_bytes_per_sec: 0,
            }}
            networkProfile={{
              ssid: 'eduroam',
              profile: 'campus',
              is_known_network: true,
              override_active: null,
              background_cap_bps: 524288,
              lecture_throttle_active: false,
            }}
          />
        </>
      );

      const dismissBtn = screen.getByTitle('Dismiss');
      expect(dismissBtn).toHaveClass('min-w-6', 'min-h-6');
      fireEvent.click(dismissBtn);
      expect(onDismiss).toHaveBeenCalledWith('u1');

      expect(screen.getByRole('button', { name: /Campus Stealth/i })).toHaveClass('target-min');
      expect(screen.getByTitle(/Click to view host cache settings/i)).toHaveClass('target-min');
      unmount();

      render(
        <SecurityDetailsModal
          isOpen={true}
          file={{
            name: 'flagged.pdf',
            hash: 'deadbeef1234',
            size_bytes: 1024,
            is_dir: false,
            sync_state: 'cloud_only',
            quarantine_report_count: 2,
          }}
          onClose={vi.fn()}
        />
      );

      await waitFor(() => {
        expect(screen.queryByText('Loading reports...')).not.toBeInTheDocument();
      });

      expect(screen.getByRole('button', { name: /Copy/i })).toHaveClass('target-min');
      expect(screen.getByRole('button', { name: /Submit your own report/i })).toHaveClass('target-min');
    });
  });
});
