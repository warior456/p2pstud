import { render, screen, fireEvent } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi } from 'vitest';
import { FileRow } from '../components/Explorer/FileRow';
import { FileEntry } from '../types';

describe('FileRow Component', () => {
  const dummyProps = {
    isSelected: false,
    onClick: vi.fn(),
    onPin: vi.fn(),
    onUnpin: vi.fn(),
    onDownload: vi.fn(),
    onPreview: vi.fn(),
    onVoteDelete: vi.fn(),
    onUnvoteDelete: vi.fn(),
  };

  it('renders pinned badge correctly', () => {
    const pinnedFile: FileEntry = {
      name: 'Important-Lecture.pdf',
      hash: 'abc1234',
      size_bytes: 1048576,
      is_dir: false,
      sync_state: 'pinned',
    };

    render(<FileRow file={pinnedFile} {...dummyProps} />);

    expect(screen.getByText('Important-Lecture.pdf')).toBeInTheDocument();
    expect(screen.getByText('Pinned')).toBeInTheDocument();
  });

  it('renders cloud_only badge correctly', () => {
    const cloudFile: FileEntry = {
      name: 'Uncached-Slides.pdf',
      hash: 'def5678',
      size_bytes: 2097152,
      is_dir: false,
      sync_state: 'cloud_only',
    };

    render(<FileRow file={cloudFile} {...dummyProps} />);

    expect(screen.getByText('Uncached-Slides.pdf')).toBeInTheDocument();
    expect(screen.getByText('Cloud Only')).toBeInTheDocument();
  });

  it('renders seeding badge correctly', () => {
    const cachedFile: FileEntry = {
      name: 'Shared-Notes.md',
      hash: 'ghi9012',
      size_bytes: 4096,
      is_dir: false,
      sync_state: 'cached',
    };

    render(<FileRow file={cachedFile} {...dummyProps} />);

    expect(screen.getByText('Shared-Notes.md')).toBeInTheDocument();
    expect(screen.getByText('Seeding')).toBeInTheDocument();
  });

  it('renders Downloading... badge without fabricated percentage and marks spinner aria-hidden when download_progress is absent', () => {
    const downloadingFile: FileEntry = {
      name: 'Lectures_Week04.mp4',
      hash: 'dl9012',
      size_bytes: 480 * 1024 * 1024,
      is_dir: false,
      sync_state: 'downloading',
    };

    render(<FileRow file={downloadingFile} {...dummyProps} />);

    expect(screen.getByText('Lectures_Week04.mp4')).toBeInTheDocument();
    const badge = screen.getByText('Downloading...');
    expect(badge).toBeInTheDocument();
    const spinner = badge.querySelector('svg');
    expect(spinner).toHaveAttribute('aria-hidden', 'true');
    expect(screen.queryByText(/%/)).not.toBeInTheDocument();
  });

  it('renders delete vote count badge when marked for deletion', () => {
    const votedFile: FileEntry = {
      name: 'Old-Exam.pdf',
      hash: 'jkl3456',
      size_bytes: 524288,
      is_dir: false,
      sync_state: 'cached',
      delete_votes: ['peer1', 'peer2'],
    };

    render(<FileRow file={votedFile} {...dummyProps} />);

    expect(screen.getByText(/2\s*🗑️/)).toBeInTheDocument();
    expect(screen.getByText(/Defend/i)).toBeInTheDocument();
  });

  it('renders pending deletion grace period warning badge when scheduled', () => {
    const pendingFile: FileEntry = {
      name: 'Soon-Deleted.pdf',
      hash: 'sched999',
      size_bytes: 524288,
      is_dir: false,
      sync_state: 'cloud_only',
      delete_votes: ['peer1', 'peer2', 'peer3'],
      deletion_scheduled_at: Math.floor(Date.now() / 1000) + 7200,
    };

    render(<FileRow file={pendingFile} {...dummyProps} />);

    expect(screen.getByText(/Deleting in/i)).toBeInTheDocument();
  });

  it('renders seed count badge with rare indicator when seeds <= 1', () => {
    const rareFile: FileEntry = {
      name: 'Rare-Manuscript.pdf',
      hash: 'rare123',
      size_bytes: 1048576,
      is_dir: false,
      sync_state: 'cloud_only',
      seeds_count: 1,
    };

    render(<FileRow file={rareFile} {...dummyProps} />);

    expect(screen.getByText(/1 seed \(rare\)/i)).toBeInTheDocument();
  });

  it('renders folder row with item count and folder badge', () => {
    const folderEntry: FileEntry = {
      name: 'ComputerScience',
      hash: 'folder-cs',
      size_bytes: 4194304,
      is_dir: true,
      sync_state: 'cached',
      item_count: 5,
    };

    render(<FileRow file={folderEntry} {...dummyProps} />);

    expect(screen.getByText('ComputerScience')).toBeInTheDocument();
    expect(screen.getByText(/5 items/i)).toBeInTheDocument();
    expect(screen.getByText('Folder')).toBeInTheDocument();
  });

  it('renders move to folder action in context menu and calls onMove', () => {
    const onMove = vi.fn();
    const testFile: FileEntry = {
      name: 'AlgorithmNotes.pdf',
      hash: 'algo999',
      size_bytes: 1048576,
      is_dir: false,
      sync_state: 'cached',
    };

    render(<FileRow file={testFile} {...dummyProps} onMove={onMove} />);

    // Open context menu
    const menuBtn = screen.getByRole('button', { name: /Actions for AlgorithmNotes\.pdf/i });
    fireEvent.click(menuBtn);

    const moveOption = screen.getByText(/Move to Folder\.\.\./i);
    expect(moveOption).toBeInTheDocument();
    fireEvent.click(moveOption);

    expect(onMove).toHaveBeenCalledWith('algo999');
  });

  it('shows sole seed protection and prevents local eviction when seeds <= 1', () => {
    const alertMock = vi.spyOn(window, 'alert').mockImplementation(() => {});
    const onEvictLocal = vi.fn();
    const soleSeedFile: FileEntry = {
      name: 'Sole-Copy.pdf',
      hash: 'sole111',
      size_bytes: 2048576,
      is_dir: false,
      sync_state: 'cached',
      seeds_count: 1, // Sole active seed!
    };

    render(<FileRow file={soleSeedFile} {...dummyProps} onEvictLocal={onEvictLocal} />);

    // Open context menu
    const menuBtn = screen.getByRole('button', { name: /Actions for Sole-Copy\.pdf/i });
    fireEvent.click(menuBtn);

    const evictBtn = screen.getByText(/Free Local Disk Space/i);
    expect(screen.getByText('Sole Seed')).toBeInTheDocument();

    fireEvent.click(evictBtn);

    // Eviction must be blocked and alert shown!
    expect(alertMock).toHaveBeenCalledWith(
      expect.stringContaining('You are currently the ONLY active seed in the swarm')
    );
    expect(onEvictLocal).not.toHaveBeenCalled();

    alertMock.mockRestore();
  });

  describe('Keyboard Accessibility', () => {
    it('opens a file and a folder via Enter and Space on the primary button without nesting interactive controls', async () => {
      const user = userEvent.setup();
      const onFileClick = vi.fn();
      const onFolderClick = vi.fn();

      const fileEntry: FileEntry = {
        name: 'CalculusNotes.pdf',
        hash: 'calc123',
        size_bytes: 4096,
        is_dir: false,
        sync_state: 'cached',
      };
      const folderEntry: FileEntry = {
        name: 'Physics',
        hash: 'folder-phys',
        size_bytes: 0,
        is_dir: true,
        sync_state: 'cached',
        item_count: 3,
      };

      const { container } = render(
        <div>
          <FileRow
            file={fileEntry}
            {...dummyProps}
            onClick={onFileClick}
            onToggleSelect={vi.fn()}
            onToggleStar={vi.fn()}
            onRate={vi.fn()}
          />
          <FileRow file={folderEntry} {...dummyProps} onClick={onFolderClick} />
        </div>
      );

      // No nested interactive controls inside any button
      const buttons = container.querySelectorAll('button');
      buttons.forEach((btn) => {
        expect(btn.querySelector('button, input, a[href]')).toBeNull();
      });

      const filePrimaryBtn = screen.getByRole('button', { name: 'CalculusNotes.pdf' });
      expect(filePrimaryBtn).toHaveClass('focus-visible:ring-2');

      filePrimaryBtn.focus();
      await user.keyboard('{Enter}');
      await user.keyboard(' ');
      expect(onFileClick).toHaveBeenCalledTimes(2);

      const folderPrimaryBtn = screen.getByRole('button', { name: 'Physics' });
      folderPrimaryBtn.focus();
      await user.keyboard('{Enter}');
      expect(onFolderClick).toHaveBeenCalledTimes(1);
    });

    it('renders Quarantined and Flagged badges as native focusable buttons and triggers onInspectSecurity via Enter and Space', async () => {
      const user = userEvent.setup();
      const onInspectSecurity = vi.fn();
      const onRowClick = vi.fn();

      const quarantinedFile: FileEntry = {
        name: 'bad-tool.exe',
        hash: 'bad111',
        size_bytes: 1024,
        is_dir: false,
        sync_state: 'cloud_only',
        is_quarantined: true,
        quarantine_report_count: 6,
      };

      const flaggedFile: FileEntry = {
        name: 'warn-notes.pdf',
        hash: 'warn222',
        size_bytes: 1024,
        is_dir: false,
        sync_state: 'cloud_only',
        is_quarantined: false,
        quarantine_report_count: 2,
      };

      render(
        <div>
          <FileRow
            file={quarantinedFile}
            {...dummyProps}
            onClick={onRowClick}
            onInspectSecurity={onInspectSecurity}
          />
          <FileRow
            file={flaggedFile}
            {...dummyProps}
            onClick={onRowClick}
            onInspectSecurity={onInspectSecurity}
          />
        </div>
      );

      const quarantinedBtn = screen.getByRole('button', {
        name: /Inspect security details for quarantined file bad-tool\.exe/i,
      });
      expect(quarantinedBtn.tagName).toBe('BUTTON');
      expect(quarantinedBtn).toHaveClass('focus-visible:ring-2');

      quarantinedBtn.focus();
      await user.keyboard('{Enter}');
      expect(onInspectSecurity).toHaveBeenCalledWith(quarantinedFile);
      expect(onRowClick).not.toHaveBeenCalled();

      const flaggedBtn = screen.getByRole('button', {
        name: /Inspect security details for flagged file warn-notes\.pdf/i,
      });
      expect(flaggedBtn.tagName).toBe('BUTTON');
      expect(flaggedBtn).toHaveClass('focus-visible:ring-2');

      flaggedBtn.focus();
      await user.keyboard(' ');
      expect(onInspectSecurity).toHaveBeenCalledWith(flaggedFile);
      expect(onRowClick).not.toHaveBeenCalled();
    });

    it('supports full keyboard menu navigation (ArrowDown, ArrowUp, Home, End, Escape, Shift+F10, outside click) without mouseLeave closing', async () => {
      const user = userEvent.setup();
      const onPin = vi.fn();
      const fileEntry: FileEntry = {
        name: 'LinearAlgebra.pdf',
        hash: 'la123456',
        size_bytes: 2048,
        is_dir: false,
        sync_state: 'cached',
      };

      render(
        <div>
          <FileRow file={fileEntry} {...dummyProps} onPin={onPin} />
          <div data-testid="outside-area">Outside</div>
        </div>
      );

      const trigger = screen.getByRole('button', { name: /Actions for LinearAlgebra\.pdf/i });
      expect(trigger).toHaveAttribute('aria-haspopup', 'menu');
      expect(trigger).toHaveAttribute('aria-expanded', 'false');
      expect(trigger).toHaveAttribute('aria-controls');

      // Open via ArrowDown on trigger -> focuses first menuitem
      trigger.focus();
      await user.keyboard('{ArrowDown}');

      expect(trigger).toHaveAttribute('aria-expanded', 'true');
      const menu = screen.getByRole('menu');
      expect(menu).toBeInTheDocument();
      expect(trigger.getAttribute('aria-controls')).toBe(menu.id);

      const items = screen.getAllByRole('menuitem');
      expect(items.length).toBeGreaterThan(2);
      expect(items[0]).toHaveFocus();

      // Mouse leaving menu must NOT close it
      fireEvent.mouseLeave(menu);
      expect(screen.getByRole('menu')).toBeInTheDocument();

      // ArrowDown, End, Home, ArrowUp navigation
      await user.keyboard('{ArrowDown}');
      expect(items[1]).toHaveFocus();

      await user.keyboard('{End}');
      expect(items[items.length - 1]).toHaveFocus();

      await user.keyboard('{Home}');
      expect(items[0]).toHaveFocus();

      await user.keyboard('{ArrowUp}');
      expect(items[items.length - 1]).toHaveFocus();

      // Escape closes menu and restores focus to trigger
      await user.keyboard('{Escape}');
      expect(screen.queryByRole('menu')).not.toBeInTheDocument();
      expect(trigger).toHaveAttribute('aria-expanded', 'false');
      expect(trigger).toHaveFocus();

      // Shift+F10 on the row opens the menu and focuses first menuitem
      const primaryBtn = screen.getByRole('button', { name: 'LinearAlgebra.pdf' });
      primaryBtn.focus();
      await user.keyboard('{Shift>}{F10}{/Shift}');
      expect(screen.getByRole('menu')).toBeInTheDocument();
      expect(screen.getAllByRole('menuitem')[0]).toHaveFocus();

      // Clicking outside closes the menu and restores focus to trigger
      await user.click(screen.getByTestId('outside-area'));
      expect(screen.queryByRole('menu')).not.toBeInTheDocument();
      expect(trigger).toHaveFocus();

      // Selecting Pin via keyboard triggers callback, closes menu, and restores focus
      await user.keyboard('{Enter}');
      const pinItem = screen.getByRole('menuitem', { name: /Keep Offline \(Pin\)/i });
      pinItem.focus();
      await user.keyboard('{Enter}');
      expect(onPin).toHaveBeenCalledWith('la123456');
      expect(screen.queryByRole('menu')).not.toBeInTheDocument();
      expect(trigger).toHaveFocus();
    });
  });

  describe('Active Rating State & Clipboard Feedback', () => {
    it('renders aria-pressed active states and sends rating 0 when clicking the active vote button', () => {
      const onRate = vi.fn();
      const upvotedFile: FileEntry = {
        name: 'OrganicChem.pdf',
        hash: 'chem123456',
        size_bytes: 2048,
        is_dir: false,
        sync_state: 'cached',
        net_rating: 3,
        user_rating: 1,
      };

      const { rerender } = render(
        <FileRow file={upvotedFile} {...dummyProps} onRate={onRate} />
      );

      const upBtn = screen.getByRole('button', { name: /Remove helpful rating for OrganicChem\.pdf/i });
      const downBtn = screen.getByRole('button', { name: /Rate OrganicChem\.pdf low quality \(-1\)/i });
      expect(upBtn).toHaveAttribute('aria-pressed', 'true');
      expect(downBtn).toHaveAttribute('aria-pressed', 'false');

      // Clicking active upvote clears vote (0)
      fireEvent.click(upBtn);
      expect(onRate).toHaveBeenCalledWith('chem123456', 0);

      // Rerender with downvote active
      rerender(
        <FileRow
          file={{ ...upvotedFile, user_rating: -1, net_rating: 1 }}
          {...dummyProps}
          onRate={onRate}
        />
      );
      const activeDownBtn = screen.getByRole('button', { name: /Remove low quality rating for OrganicChem\.pdf/i });
      const inactiveUpBtn = screen.getByRole('button', { name: /Rate OrganicChem\.pdf helpful \(\+1\)/i });
      expect(activeDownBtn).toHaveAttribute('aria-pressed', 'true');
      expect(inactiveUpBtn).toHaveAttribute('aria-pressed', 'false');

      fireEvent.click(activeDownBtn);
      expect(onRate).toHaveBeenCalledWith('chem123456', 0);
    });

    it('awaits clipboard write on Copy Hash, shows Copied confirmation, and notifies on success', async () => {
      const writeText = vi.fn().mockResolvedValueOnce(undefined);
      Object.defineProperty(navigator, 'clipboard', {
        value: { writeText },
        configurable: true,
      });
      const onNotify = vi.fn();
      const file: FileEntry = {
        name: 'ExamPrep.pdf',
        hash: 'deadbeef12345678',
        size_bytes: 1024,
        is_dir: false,
        sync_state: 'cached',
      };

      render(<FileRow file={file} {...dummyProps} onNotify={onNotify} />);

      fireEvent.click(screen.getByRole('button', { name: /Actions for ExamPrep\.pdf/i }));
      fireEvent.click(screen.getByRole('menuitem', { name: /Copy Hash/i }));

      expect(writeText).toHaveBeenCalledWith('deadbeef12345678');
      expect(await screen.findByText('Copied')).toBeInTheDocument();
      expect(onNotify).toHaveBeenCalledWith(
        'Copied hash for "ExamPrep.pdf" to clipboard.',
        'success'
      );
    });

    it('reports clipboard write failures via onNotify and falls back to an inline alert when onNotify is omitted', async () => {
      const writeText = vi.fn().mockRejectedValue(new Error('Clipboard denied'));
      Object.defineProperty(navigator, 'clipboard', {
        value: { writeText },
        configurable: true,
      });
      const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
      const onNotify = vi.fn();
      const file: FileEntry = {
        name: 'ExamPrep.pdf',
        hash: 'deadbeef12345678',
        size_bytes: 1024,
        is_dir: false,
        sync_state: 'cached',
      };

      const { rerender } = render(<FileRow file={file} {...dummyProps} onNotify={onNotify} />);

      fireEvent.click(screen.getByRole('button', { name: /Actions for ExamPrep\.pdf/i }));
      fireEvent.click(screen.getByRole('menuitem', { name: /Copy Hash/i }));

      await vi.waitFor(() => {
        expect(onNotify).toHaveBeenCalledWith(
          'Could not copy hash for "ExamPrep.pdf" to clipboard.',
          'error'
        );
      });

      // Without onNotify, renders an inline assertive alert
      rerender(<FileRow file={file} {...dummyProps} />);
      fireEvent.click(screen.getByRole('button', { name: /Actions for ExamPrep\.pdf/i }));
      fireEvent.click(screen.getByRole('menuitem', { name: /Copy Hash/i }));

      const alert = await screen.findByRole('alert');
      expect(alert).toHaveTextContent('Could not copy hash for "ExamPrep.pdf" to clipboard.');

      warnSpy.mockRestore();
    });
  });
});
