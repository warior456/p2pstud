import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import App from '../App';
import { setupTauriMock, MockBlobRecord } from './test-utils/tauriMock';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

const MY_NODE_ID = 'a'.repeat(64);
const OTHER_NODE_ID = 'b'.repeat(64);

const OWNED_FILE: MockBlobRecord = {
  hash: '1'.repeat(64),
  name: 'my-notes.pdf',
  size_bytes: 2048,
  last_accessed_at: 1700000000,
  is_pinned: false,
  owner_node_id: MY_NODE_ID,
  seed_count: 3,
  is_cached: true,
  is_quarantined: false,
  is_starred: false,
  net_rating: 1,
};

const COMMUNITY_FILE: MockBlobRecord = {
  hash: '2'.repeat(64),
  name: 'classmate-slides.pdf',
  size_bytes: 4096,
  last_accessed_at: 1700000001,
  is_pinned: true,
  owner_node_id: OTHER_NODE_ID,
  seed_count: 1,
  is_cached: true,
  is_quarantined: false,
  delete_votes: [],
  keep_votes: [],
  is_starred: false,
  net_rating: 0,
};

describe('App folder CRUD, batch mutations, voting, eviction, and file actions', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  describe('Folder CRUD and ownership guard', () => {
    it('creates a sanitized folder via handleCreateFolder and skips empty prompts', async () => {
      const { invokeMock } = setupTauriMock({ nodeId: MY_NODE_ID, files: [OWNED_FILE] });

      render(<App />);
      fireEvent.click(await screen.findByRole('button', { name: /New Folder/i }));

      const input = await screen.findByLabelText('Folder name');
      fireEvent.change(input, { target: { value: '  Week 1/Notes  ' } });
      fireEvent.click(screen.getByRole('button', { name: /^Create Folder$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('create_folder', {
          folderPath: 'Week 1-Notes',
        });
      });

      // Cancelled prompt does not invoke create_folder
      invokeMock.mockClear();
      fireEvent.click(screen.getByRole('button', { name: /New Folder/i }));
      await screen.findByLabelText('Folder name');
      fireEvent.click(screen.getByRole('button', { name: /^Cancel$/i }));
      expect(invokeMock).not.toHaveBeenCalledWith('create_folder', expect.anything());
    });

    it('blocks handleDeleteFolder when folder contains foreign-owned files without invoking delete_folder', async () => {
      const confirmSpy = vi.spyOn(window, 'confirm').mockReturnValue(true);
      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        files: [
          {
            ...COMMUNITY_FILE,
            name: 'SharedCourse/peer-file.pdf',
          },
        ],
      });

      render(<App />);
      fireEvent.click(await screen.findByRole('button', { name: 'Actions for SharedCourse' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Delete Folder' }));

      await waitFor(() => {
        expect(
          screen.getByText(
            'Cannot delete "SharedCourse": it contains 1 file(s) uploaded by other peers. Only their owner can remove them.'
          )
        ).toBeInTheDocument();
      });

      expect(confirmSpy).not.toHaveBeenCalled();
      expect(invokeMock).not.toHaveBeenCalledWith('delete_folder', expect.anything());
    });

    it('deletes an owned folder after confirmation and respects cancelled confirmation', async () => {
      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        files: [
          {
            ...OWNED_FILE,
            name: 'MyCourse/homework.pdf',
          },
        ],
      });

      render(<App />);
      fireEvent.click(await screen.findByRole('button', { name: 'Actions for MyCourse' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Delete Folder' }));

      await screen.findByRole('alertdialog', { name: /Delete Folder/i });
      fireEvent.click(screen.getByRole('button', { name: /^Cancel$/i }));
      expect(invokeMock).not.toHaveBeenCalledWith('delete_folder', expect.anything());

      // Now confirm deletion
      fireEvent.click(screen.getByRole('button', { name: 'Actions for MyCourse' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Delete Folder' }));
      await screen.findByRole('alertdialog', { name: /Delete Folder/i });
      fireEvent.click(screen.getByRole('button', { name: /^Delete Folder$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('delete_folder', {
          folderPath: 'MyCourse',
          recursive: true,
        });
      });
    });

    it('deletes the current empty top-level and nested subfolder without double-prefixing its path', async () => {
      let folders = ['EmptyTop', 'CS101', 'CS101/EmptyWeek'];

      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        files: [],
        handlers: {
          list_folders: () => folders,
          delete_folder: (args) => {
            const target = String(args?.folderPath ?? '');
            folders = folders.filter((f) => f !== target && !f.startsWith(`${target}/`));
            return undefined;
          },
        },
      });

      render(<App />);

      // 1. Top-level empty folder: navigate in and click "Delete This Empty Folder"
      fireEvent.click(await screen.findByRole('button', { name: 'EmptyTop' }));
      fireEvent.click(await screen.findByRole('button', { name: /Delete This Empty Folder/i }));
      await screen.findByRole('alertdialog', { name: /Delete Folder/i });
      fireEvent.click(screen.getByRole('button', { name: /^Delete Folder$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('delete_folder', {
          folderPath: 'EmptyTop',
          recursive: true,
        });
      });
      // Returned to workspace root where CS101 is visible
      expect(await screen.findByRole('button', { name: 'CS101' })).toBeInTheDocument();

      // 2. Nested empty subfolder: navigate into CS101 -> EmptyWeek and delete
      invokeMock.mockClear();
      fireEvent.click(screen.getByRole('button', { name: 'CS101' }));
      fireEvent.click(await screen.findByRole('button', { name: 'EmptyWeek' }));
      fireEvent.click(await screen.findByRole('button', { name: /Delete This Empty Folder/i }));
      await screen.findByRole('alertdialog', { name: /Delete Folder/i });
      fireEvent.click(screen.getByRole('button', { name: /^Delete Folder$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('delete_folder', {
          folderPath: 'CS101/EmptyWeek',
          recursive: true,
        });
      });
      // Returned up one level to CS101 (now empty), NOT stuck in EmptyWeek
      expect(await screen.findByText('This Folder is Empty')).toBeInTheDocument();
    });
  });

  describe('handleBatchDelete and handleBatchMove', () => {
    it('shows owned-only, community-only, and mixed confirmation messages in handleBatchDelete', async () => {
      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        files: [OWNED_FILE, COMMUNITY_FILE],
        handlers: {
          batch_delete_files: (args) => (args?.hashes as string[]) ?? [],
        },
      });

      render(<App />);

      // 1. Owned-only selection
      fireEvent.click(await screen.findByLabelText('Select my-notes.pdf'));
      fireEvent.click(screen.getByTitle('Delete 1 file(s) owned by you'));

      const dlg1 = await screen.findByRole('alertdialog', { name: /Confirm Batch Delete/i });
      expect(dlg1).toHaveTextContent('Are you sure you want to delete 1 file(s) owned by you?');
      fireEvent.click(screen.getByRole('button', { name: /^Delete \/ Vote$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('batch_delete_files', {
          hashes: [OWNED_FILE.hash],
        });
      });

      // 2. Community-only selection
      invokeMock.mockClear();
      fireEvent.click(screen.getByLabelText('Select classmate-slides.pdf'));
      fireEvent.click(screen.getByTitle('Vote to delete 1 community file(s)'));

      const dlg2 = await screen.findByRole('alertdialog', { name: /Confirm Batch Delete Vote/i });
      expect(dlg2).toHaveTextContent('Vote to mark 1 file(s) for deletion?');
      fireEvent.click(screen.getByRole('button', { name: /^Cast Delete Votes$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('batch_delete_files', {
          hashes: [COMMUNITY_FILE.hash],
        });
      });

      // 3. Mixed owned + community selection
      invokeMock.mockClear();
      fireEvent.click(screen.getByLabelText('Select my-notes.pdf'));
      fireEvent.click(screen.getByLabelText('Select classmate-slides.pdf'));
      fireEvent.click(screen.getByTitle('Delete 1 file(s) owned by you'));

      const dlg3 = await screen.findByRole('alertdialog', { name: /Confirm Batch Delete/i });
      expect(dlg3).toHaveTextContent('1 owned file(s) will be PERMANENTLY DELETED');
      expect(dlg3).toHaveTextContent('1 community file(s) will receive your DELETE VOTE');
      fireEvent.click(screen.getByRole('button', { name: /^Delete \/ Vote$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('batch_delete_files', {
          hashes: [OWNED_FILE.hash, COMMUNITY_FILE.hash],
        });
      });
      expect(
        await screen.findByText('Processed deletion/votes for 2 file(s).')
      ).toBeInTheDocument();
    });

    it('moves selected files via handleBatchMove and skips when prompt is cancelled', async () => {
      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        files: [OWNED_FILE],
        folders: ['Archive'],
        handlers: {
          batch_move_files: (args) => (args?.hashes as string[]) ?? [],
        },
      });

      render(<App />);
      fireEvent.click(await screen.findByLabelText('Select my-notes.pdf'));
      fireEvent.click(screen.getByTitle('Move selected files to another folder'));

      await screen.findByLabelText('Destination folder path');
      fireEvent.click(screen.getByRole('button', { name: /^Cancel$/i }));
      expect(invokeMock).not.toHaveBeenCalledWith('batch_move_files', expect.anything());

      fireEvent.click(screen.getByTitle('Move selected files to another folder'));
      const moveInput = await screen.findByLabelText('Destination folder path');
      fireEvent.change(moveInput, { target: { value: 'Archive' } });
      fireEvent.click(screen.getByRole('button', { name: /^Move$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('batch_move_files', {
          hashes: [OWNED_FILE.hash],
          targetFolder: 'Archive',
        });
      });
      expect(await screen.findByText('Moved 1 file(s) to "Archive".')).toBeInTheDocument();
    });
  });

  describe('handleMoveFile and handleEvictLocal', () => {
    it('moves a file via prompt menu and via drag-drop onto a folder row', async () => {
      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        files: [OWNED_FILE],
        folders: ['Lectures'],
      });

      render(<App />);

      // Move via menu prompt
      fireEvent.click(await screen.findByRole('button', { name: 'Actions for my-notes.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Move to Folder...' }));
      const moveInput = await screen.findByLabelText('Destination folder path');
      fireEvent.change(moveInput, { target: { value: 'Lectures' } });
      fireEvent.click(screen.getByRole('button', { name: /^Move$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('move_file', {
          hash: OWNED_FILE.hash,
          newPath: 'Lectures/my-notes.pdf',
        });
      });

      // Move via drag-and-drop onto folder row (handleMoveToFolder -> handleMoveFile)
      invokeMock.mockClear();
      const folderButton = screen.getByRole('button', { name: 'Lectures' });
      fireEvent.drop(folderButton, {
        dataTransfer: {
          getData: (type: string) => (type === 'text/p2pstud-hash' ? OWNED_FILE.hash : ''),
        },
      });

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('move_file', {
          hash: OWNED_FILE.hash,
          newPath: 'Lectures/my-notes.pdf',
        });
      });
    });

    it('blocks sole-seed eviction without invoking evict_local_file and allows eviction when seeds > 1', async () => {
      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        files: [OWNED_FILE, COMMUNITY_FILE],
      });

      render(<App />);

      // Sole-seed file (seed_count: 1) must be blocked
      fireEvent.click(
        await screen.findByRole('button', { name: 'Actions for classmate-slides.pdf' })
      );
      fireEvent.click(screen.getByRole('menuitem', { name: /Free Local Disk Space/i }));

      expect(
        await screen.findByText(/You are currently the ONLY active seed in the swarm/i)
      ).toBeInTheDocument();
      expect(invokeMock).not.toHaveBeenCalledWith('evict_local_file', expect.anything());

      // Close sole-seed menu (keepOpen is true for sole-seed eviction) before opening next row menu
      fireEvent.click(screen.getByRole('button', { name: 'Actions for classmate-slides.pdf' }));

      // Multi-seed file (seed_count: 3) invokes evict_local_file and updates state to Cloud Only
      fireEvent.click(screen.getByRole('button', { name: 'Actions for my-notes.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: /Free Local Disk Space/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('evict_local_file', { hash: OWNED_FILE.hash });
      });
      expect(await screen.findByText('Cloud Only')).toBeInTheDocument();
    });
  });

  describe('Community vote handlers', () => {
    it('invokes vote_delete_file, unvote_delete_file, vote_keep_file, and unvote_keep_file', async () => {
      let currentFile: MockBlobRecord = {
        ...COMMUNITY_FILE,
        delete_votes: [],
        keep_votes: [],
      };

      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        handlers: {
          list_files: () => [currentFile],
          vote_delete_file: () => {
            currentFile = { ...currentFile, delete_votes: [MY_NODE_ID] };
            return 1;
          },
          unvote_delete_file: () => {
            currentFile = { ...currentFile, delete_votes: [] };
            return 0;
          },
          vote_keep_file: () => {
            currentFile = { ...currentFile, keep_votes: [MY_NODE_ID] };
            return 1;
          },
          unvote_keep_file: () => {
            currentFile = { ...currentFile, keep_votes: [] };
            return 0;
          },
        },
      });

      render(<App />);

      // Vote delete
      fireEvent.click(
        await screen.findByRole('button', { name: 'Actions for classmate-slides.pdf' })
      );
      fireEvent.click(screen.getByRole('menuitem', { name: /Vote to Delete/i }));
      await screen.findByRole('alertdialog', { name: /Vote to Delete File/i });
      fireEvent.click(screen.getByRole('button', { name: /^Vote to Delete$/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('vote_delete_file', {
          hash: COMMUNITY_FILE.hash,
        });
      });

      // Retract delete vote
      fireEvent.click(screen.getByRole('button', { name: 'Actions for classmate-slides.pdf' }));
      fireEvent.click(await screen.findByRole('menuitem', { name: /Retract Delete Vote/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('unvote_delete_file', {
          hash: COMMUNITY_FILE.hash,
        });
      });

      // Vote keep
      fireEvent.click(screen.getByRole('button', { name: 'Actions for classmate-slides.pdf' }));
      fireEvent.click(await screen.findByRole('menuitem', { name: /Defend \/ Vote to Keep/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('vote_keep_file', {
          hash: COMMUNITY_FILE.hash,
        });
      });

      // Retract keep vote
      fireEvent.click(screen.getByRole('button', { name: 'Actions for classmate-slides.pdf' }));
      fireEvent.click(await screen.findByRole('menuitem', { name: /Retract Keep Vote/i }));

      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('unvote_keep_file', {
          hash: COMMUNITY_FILE.hash,
        });
      });
    });
  });

  describe('Single-file mutation, rating, starring, and moderation handlers', () => {
    it('handles pin, unpin, save-as, open-external, rate, star, report, block, and single delete', async () => {
      const { invokeMock } = setupTauriMock({
        nodeId: MY_NODE_ID,
        files: [OWNED_FILE, COMMUNITY_FILE],
        handlers: {
          pick_file_save_dialog: () => '/tmp/exported-notes.pdf',
          open_file_with_default_app: () => '/tmp/my-notes.pdf',
        },
      });

      render(<App />);

      // Pin OWNED_FILE (currently cached)
      fireEvent.click(await screen.findByRole('button', { name: 'Actions for my-notes.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Keep Offline (Pin)' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('pin_file', { hash: OWNED_FILE.hash });
      });

      // Unpin COMMUNITY_FILE (currently pinned)
      fireEvent.click(screen.getByRole('button', { name: 'Actions for classmate-slides.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Unpin from Offline' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('unpin_file', { hash: COMMUNITY_FILE.hash });
      });

      // Save As
      fireEvent.click(screen.getByRole('button', { name: 'Actions for my-notes.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Save As...' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('pick_file_save_dialog', {
          defaultName: 'my-notes.pdf',
        });
        expect(invokeMock).toHaveBeenCalledWith('export_file', {
          hash: OWNED_FILE.hash,
          destPath: '/tmp/exported-notes.pdf',
        });
      });
      expect(await screen.findByText('Saved a copy to /tmp/exported-notes.pdf')).toBeInTheDocument();

      // Open External
      fireEvent.click(screen.getByRole('button', { name: 'Actions for my-notes.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Open with System Viewer' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('open_file_with_default_app', {
          hash: OWNED_FILE.hash,
          fileName: 'my-notes.pdf',
        });
      });

      // Rate +1 and -1
      fireEvent.click(screen.getByRole('button', { name: 'Rate my-notes.pdf helpful (+1)' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('rate_file', {
          hash: OWNED_FILE.hash,
          rating: 1,
        });
      });

      fireEvent.click(screen.getByRole('button', { name: 'Rate my-notes.pdf low quality (-1)' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('rate_file', {
          hash: OWNED_FILE.hash,
          rating: -1,
        });
      });

      // Star
      fireEvent.click(screen.getByRole('button', { name: 'Star my-notes.pdf' }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('toggle_star', { hash: OWNED_FILE.hash });
      });

      // Report Dangerous
      fireEvent.click(screen.getByRole('button', { name: 'Actions for classmate-slides.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Report Dangerous / Malicious' }));
      const reportInput = await screen.findByLabelText('Security report reason');
      fireEvent.change(reportInput, { target: { value: 'suspicious macro' } });
      fireEvent.click(screen.getByRole('button', { name: /^Submit Report$/i }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('report_dangerous', {
          hash: COMMUNITY_FILE.hash,
          reason: 'suspicious macro',
        });
      });
      expect(await screen.findByText(/Security report submitted/i)).toBeInTheDocument();

      // Block File
      fireEvent.click(screen.getByRole('button', { name: 'Actions for classmate-slides.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Block & Purge Locally' }));
      await screen.findByRole('alertdialog', { name: /Block & Purge File Locally/i });
      fireEvent.click(screen.getByRole('button', { name: /^Block & Purge$/i }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('block_file', {
          hash: COMMUNITY_FILE.hash,
          reason: 'user_blocked',
        });
      });
      expect(
        await screen.findByText('File has been blocked locally and purged from your computer.')
      ).toBeInTheDocument();

      // Single-file Delete (owned)
      fireEvent.click(screen.getByRole('button', { name: 'Actions for my-notes.pdf' }));
      fireEvent.click(screen.getByRole('menuitem', { name: 'Delete My File' }));
      await screen.findByRole('alertdialog', { name: /Delete File/i });
      fireEvent.click(screen.getByRole('button', { name: /^Delete File$/i }));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith('delete_file', { hash: OWNED_FILE.hash });
      });
    });
  });
});
