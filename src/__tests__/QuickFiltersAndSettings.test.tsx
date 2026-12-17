import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import App, { QuickFilter } from '../App';
import { setupTauriMock, MockBlobRecord } from './test-utils/tauriMock';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

const WORKSPACE_FILES: MockBlobRecord[] = [
  {
    hash: 'a1'.repeat(32),
    name: 'chapter1.pdf',
    size_bytes: 1024,
    last_accessed_at: 1700000001,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
  {
    hash: 'a2'.repeat(32),
    name: 'syllabus.docx',
    size_bytes: 2048,
    last_accessed_at: 1700000002,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
  {
    hash: 'a3'.repeat(32),
    name: 'meeting_notes.md',
    size_bytes: 512,
    last_accessed_at: 1700000003,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
  {
    hash: 'a4'.repeat(32),
    name: 'todo.txt',
    size_bytes: 256,
    last_accessed_at: 1700000004,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
  {
    hash: 'a5'.repeat(32),
    name: 'program.rs',
    size_bytes: 4096,
    last_accessed_at: 1700000005,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
  {
    hash: 'a6'.repeat(32),
    name: 'analysis.py',
    size_bytes: 1500,
    last_accessed_at: 1700000006,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
  {
    hash: 'a7'.repeat(32),
    name: 'lab.ipynb',
    size_bytes: 3000,
    last_accessed_at: 1700000007,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
];

describe('Quick Filters & Unified Settings (mounted App)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  it('filters the real workspace file list when default quick filters are toggled', async () => {
    setupTauriMock({ files: WORKSPACE_FILES });
    render(<App />);

    // Wait for workspace files to load
    expect(await screen.findByText('chapter1.pdf')).toBeInTheDocument();
    expect(screen.getByText('meeting_notes.md')).toBeInTheDocument();
    expect(screen.getByText('program.rs')).toBeInTheDocument();

    // Activate Documents filter
    fireEvent.click(screen.getByRole('button', { name: /Documents/i }));
    await waitFor(() => {
      expect(screen.getByText('chapter1.pdf')).toBeInTheDocument();
      expect(screen.getByText('syllabus.docx')).toBeInTheDocument();
      expect(screen.queryByText('meeting_notes.md')).not.toBeInTheDocument();
      expect(screen.queryByText('program.rs')).not.toBeInTheDocument();
    });

    // Switch to Notes filter
    fireEvent.click(screen.getByRole('button', { name: /Notes/i }));
    await waitFor(() => {
      expect(screen.getByText('meeting_notes.md')).toBeInTheDocument();
      expect(screen.getByText('todo.txt')).toBeInTheDocument();
      expect(screen.queryByText('chapter1.pdf')).not.toBeInTheDocument();
      expect(screen.queryByText('program.rs')).not.toBeInTheDocument();
    });

    // Clear filter via active filter banner
    fireEvent.click(screen.getByRole('button', { name: /Clear Filter/i }));
    await waitFor(() => {
      expect(screen.getByText('chapter1.pdf')).toBeInTheDocument();
      expect(screen.getByText('program.rs')).toBeInTheDocument();
    });
  });

  it('creates a custom quick filter, filters files with it, and persists to localStorage', async () => {
    setupTauriMock({ files: WORKSPACE_FILES });
    render(<App />);

    expect(await screen.findByText('analysis.py')).toBeInTheDocument();

    fireEvent.click(screen.getByTitle('Add custom file filter'));
    expect(screen.getByText('Add Custom Quick Filter')).toBeInTheDocument();

    fireEvent.change(screen.getByPlaceholderText(/Python Scripts, Datasets/i), {
      target: { value: 'Python Notebooks' },
    });
    fireEvent.change(screen.getByPlaceholderText(/\.py, \.ipynb/i), {
      target: { value: '.py, ipynb' },
    });

    fireEvent.click(screen.getByRole('button', { name: 'Create Filter' }));

    await waitFor(() => {
      expect(screen.getByText('analysis.py')).toBeInTheDocument();
      expect(screen.getByText('lab.ipynb')).toBeInTheDocument();
      expect(screen.queryByText('chapter1.pdf')).not.toBeInTheDocument();
      expect(screen.queryByText('program.rs')).not.toBeInTheDocument();
    });

    const saved = JSON.parse(localStorage.getItem('p2pstud_custom_quick_filters') || '[]');
    expect(saved).toHaveLength(1);
    expect(saved[0].name).toBe('Python Notebooks');
    expect(saved[0].extensions).toEqual(['.py', '.ipynb']);
  });

  it('renders and switches across all 4 unified settings tabs in App', async () => {
    setupTauriMock({ files: WORKSPACE_FILES });
    render(<App />);

    await screen.findByText('chapter1.pdf');

    // Tab 1: Cache & Quota (sidebar button)
    fireEvent.click(screen.getByTitle('Configure cache limits and eviction rules'));
    expect(await screen.findByText('Host-to-Play Cache Allocation')).toBeInTheDocument();

    // Tab 2: Bandwidth & Battery
    fireEvent.click(screen.getByTitle('Configure download/upload caps and battery eco mode'));
    expect(await screen.findByText('Live Swarm Bandwidth')).toBeInTheDocument();

    // Tab 3: Network & Stealth
    fireEvent.click(screen.getByTitle('Manage Wi-Fi network stealth and swarm peers'));
    expect(await screen.findByText('Network Profiles & Campus Stealth')).toBeInTheDocument();

    // Tab 4: Backups & Updates
    fireEvent.click(screen.getByTitle('Snapshot backups, restore, and update manager'));
    expect(await screen.findByText('Software Updates')).toBeInTheDocument();
  });

  describe('Custom Quick Filter Keyboard Accessibility', () => {
    it('reveals custom quick filter delete button on keyboard focus and deletes filter via Enter', async () => {
      setupTauriMock();
      const user = userEvent.setup();
      const customFilter: QuickFilter = {
        id: 'custom-notebooks',
        name: 'Lab Notebooks',
        extensions: ['.ipynb', '.py'],
        isCustom: true,
      };
      localStorage.setItem('p2pstud_custom_quick_filters', JSON.stringify([customFilter]));

      render(<App />);

      const filterBtn = await screen.findByRole('button', { name: /^Lab Notebooks$/i });
      const deleteBtn = screen.getByRole('button', {
        name: /Delete custom filter Lab Notebooks/i,
      });

      expect(deleteBtn).toHaveClass('focus-visible:opacity-100');
      expect(deleteBtn).toHaveClass('group-focus-within:opacity-100');
      expect(deleteBtn).toHaveClass('focus-visible:ring-2');

      filterBtn.focus();
      await user.tab();
      expect(deleteBtn).toHaveFocus();

      await user.keyboard('{Enter}');

      await waitFor(() => {
        expect(screen.queryByRole('button', { name: /^Lab Notebooks$/i })).not.toBeInTheDocument();
      });
      expect(JSON.parse(localStorage.getItem('p2pstud_custom_quick_filters') || '[]')).toEqual([]);
    });
  });
});
