import { render, screen, fireEvent, waitFor, within } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import App from '../App';
import { setupTauriMock, MockBlobRecord } from './test-utils/tauriMock';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

const COURSE_FILES: MockBlobRecord[] = [
  {
    hash: '11'.repeat(32),
    name: 'Algorithms/sorting-slides.pdf',
    size_bytes: 2048,
    last_accessed_at: 1700000001,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
  {
    hash: '22'.repeat(32),
    name: 'Algorithms/graph-notes.md',
    size_bytes: 1024,
    last_accessed_at: 1700000002,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
  {
    hash: '33'.repeat(32),
    name: 'Physics/quantum-notes.pdf',
    size_bytes: 4096,
    last_accessed_at: 1700000003,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
];

describe('Explorer Command Toolbar, Folder-Scoped Search, Loading & Empty States', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('keeps the global header free of explorer-only search, Import ZIP, and Upload File controls across Explorer, Settings, PDF, and Markdown views', async () => {
    setupTauriMock({
      files: COURSE_FILES,
      handlers: {
        read_file_bytes: () => new TextEncoder().encode('# Graph Notes').buffer,
      },
    });
    render(<App />);

    expect(await screen.findByText('Algorithms')).toBeInTheDocument();

    const header = document.querySelector('header')!;
    expect(header).toBeTruthy();

    // Global header has zero explorer-only controls in Explorer view
    expect(within(header).queryByPlaceholderText(/Search workspace files/i)).not.toBeInTheDocument();
    expect(within(header).queryByRole('button', { name: /Import ZIP/i })).not.toBeInTheDocument();
    expect(within(header).queryByRole('button', { name: /Upload File/i })).not.toBeInTheDocument();
    // Global utility icons remain in header
    expect(within(header).getByRole('button', { name: /Refresh Swarm Catalog/i })).toBeInTheDocument();
    expect(within(header).getByRole('button', { name: /Application Settings/i })).toBeInTheDocument();
    expect(within(header).getByRole('button', { name: /Quit or Minimize P2P Workspace/i })).toBeInTheDocument();

    // Explorer Command Toolbar lives below Breadcrumbs with a single Upload File button and single New Folder button
    const toolbar = screen.getByTestId('explorer-command-toolbar');
    expect(within(toolbar).getByPlaceholderText(/Search workspace files/i)).toBeInTheDocument();
    expect(within(toolbar).getByRole('button', { name: 'This Folder' })).toBeInTheDocument();
    expect(within(toolbar).getByRole('button', { name: 'All Folders' })).toBeInTheDocument();
    expect(within(toolbar).getByRole('button', { name: /New Folder/i })).toBeInTheDocument();
    expect(within(toolbar).getByRole('button', { name: /Import ZIP/i })).toBeInTheDocument();
    expect(within(toolbar).getByRole('button', { name: /Upload File/i })).toBeInTheDocument();

    // No duplicate Upload File or New Folder buttons in FileTree toolbar when files exist
    expect(screen.getAllByRole('button', { name: /Upload File/i })).toHaveLength(1);
    expect(screen.getAllByRole('button', { name: /New Folder/i })).toHaveLength(1);

    // Switch to Settings view -> Explorer Command Toolbar disappears and header stays clean
    fireEvent.click(within(header).getByRole('button', { name: /Application Settings/i }));
    expect(await screen.findByText('Host-to-Play Cache Allocation')).toBeInTheDocument();
    expect(screen.queryByTestId('explorer-command-toolbar')).not.toBeInTheDocument();
    expect(screen.queryByPlaceholderText(/Search workspace files/i)).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Import ZIP/i })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Upload File/i })).not.toBeInTheDocument();

    // Return to Explorer and open Markdown note -> Explorer Command Toolbar hidden and header stays clean
    fireEvent.click(within(header).getByRole('button', { name: /Return to Files Explorer/i }));
    fireEvent.click(await screen.findByText('Algorithms'));
    fireEvent.click(await screen.findByText('graph-notes.md'));
    await waitFor(() => {
      expect(screen.queryByTestId('explorer-command-toolbar')).not.toBeInTheDocument();
    });
    expect(within(header).queryByPlaceholderText(/Search workspace files/i)).not.toBeInTheDocument();
    expect(within(header).queryByRole('button', { name: /Import ZIP/i })).not.toBeInTheDocument();
    expect(within(header).queryByRole('button', { name: /Upload File/i })).not.toBeInTheDocument();
  });

  it('scopes search to the active subfolder by default, renders zero-match recovery actions, and expands to All Folders with dimmed breadcrumbs', async () => {
    setupTauriMock({ files: COURSE_FILES });
    render(<App />);

    // Enter Algorithms subfolder
    fireEvent.click(await screen.findByText('Algorithms'));
    expect(await screen.findByText('sorting-slides.pdf')).toBeInTheDocument();
    expect(screen.getByText('graph-notes.md')).toBeInTheDocument();
    expect(screen.queryByText(/quantum-notes\.pdf/i)).not.toBeInTheDocument();

    const toolbar = screen.getByTestId('explorer-command-toolbar');
    const thisFolderBtn = within(toolbar).getByRole('button', { name: 'This Folder' });
    const allFoldersBtn = within(toolbar).getByRole('button', { name: 'All Folders' });
    expect(thisFolderBtn).toHaveAttribute('aria-pressed', 'true');
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'false');

    // Search for a file that only exists in Physics/
    const searchInput = within(toolbar).getByPlaceholderText(/Search workspace files/i);
    fireEvent.change(searchInput, { target: { value: 'quantum-notes.pdf' } });

    // Breadcrumbs stay accurate and undimmed during folder-scoped search
    const breadcrumbNav = screen.getByRole('navigation', { name: 'Breadcrumb' });
    expect(within(breadcrumbNav).getByText('Algorithms')).toBeInTheDocument();
    expect(screen.queryByTestId('breadcrumbs-global-scope-pill')).not.toBeInTheDocument();

    // Zero-match empty state appears with accurate copy and recovery buttons, never Delete This Empty Folder or Shared Workspace is Empty
    expect(screen.getByText('No matching files in Algorithms')).toBeInTheDocument();
    expect(screen.getByText(/No files in this folder match "quantum-notes\.pdf"/i)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Search All Folders' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Clear Filters' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Delete This Empty Folder/i })).not.toBeInTheDocument();
    expect(screen.queryByText(/Shared Workspace is Empty/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/This Folder is Empty/i)).not.toBeInTheDocument();

    // Click "Search All Folders" -> switches scope toggle, dims breadcrumbs with All Folders pill, and finds Physics/quantum-notes.pdf
    fireEvent.click(screen.getByRole('button', { name: 'Search All Folders' }));

    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'true');
    expect(thisFolderBtn).toHaveAttribute('aria-pressed', 'false');
    expect(screen.getByTestId('breadcrumbs-global-scope-pill')).toHaveTextContent('All Folders');
    expect(breadcrumbNav.querySelector('ol')).toHaveClass('opacity-50');
    expect(screen.getByText('Physics/quantum-notes.pdf')).toBeInTheDocument();

    // Navigating via Breadcrumbs resets searchScope back to 'folder'
    fireEvent.click(within(breadcrumbNav).getByRole('button', { name: 'Algorithms' }));
    expect(thisFolderBtn).toHaveAttribute('aria-pressed', 'true');
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByTestId('breadcrumbs-global-scope-pill')).not.toBeInTheDocument();
    expect(screen.getByText('No matching files in Algorithms')).toBeInTheDocument();

    // Click "Clear Filters" -> clears search query and restores folder listing
    fireEvent.click(screen.getByRole('button', { name: 'Clear Filters' }));
    expect((searchInput as HTMLInputElement).value).toBe('');
    expect(screen.getByText('sorting-slides.pdf')).toBeInTheDocument();
    expect(screen.getByText('graph-notes.md')).toBeInTheDocument();
  });

  it('switches searchScope to All Folders and shows breadcrumb scope pill when a workspace-wide quick filter is activated', async () => {
    setupTauriMock({ files: COURSE_FILES });
    render(<App />);

    fireEvent.click(await screen.findByText('Algorithms'));
    expect(await screen.findByText('sorting-slides.pdf')).toBeInTheDocument();

    // Activate sidebar Documents quick filter
    fireEvent.click(screen.getByRole('button', { name: /^Documents$/i }));

    const toolbar = screen.getByTestId('explorer-command-toolbar');
    expect(within(toolbar).getByRole('button', { name: 'All Folders' })).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByTestId('breadcrumbs-global-scope-pill')).toHaveTextContent('All Folders');
    // Shows PDFs from both Algorithms and Physics
    expect(screen.getByText('Algorithms/sorting-slides.pdf')).toBeInTheDocument();
    expect(screen.getByText('Physics/quantum-notes.pdf')).toBeInTheDocument();
  });

  it('shows a 5-row skeleton loader on initial startup until list_files resolves instead of flashing Shared Workspace is Empty', async () => {
    let resolveFiles!: (records: MockBlobRecord[]) => void;
    const filesPromise = new Promise<MockBlobRecord[]>((resolve) => {
      resolveFiles = resolve;
    });

    setupTauriMock({
      handlers: {
        list_files: () => filesPromise,
      },
    });

    render(<App />);

    // While initial list_files is pending, 5-row skeleton is visible and empty state is NOT shown
    const skeleton = await screen.findByTestId('file-tree-skeleton');
    expect(skeleton).toBeInTheDocument();
    expect(screen.getAllByTestId('file-tree-skeleton-row')).toHaveLength(5);
    expect(screen.queryByText(/Shared Workspace is Empty/i)).not.toBeInTheDocument();

    // Once list_files resolves empty, skeleton disappears and empty workspace state renders
    resolveFiles([]);
    expect(await screen.findByText(/Shared Workspace is Empty/i)).toBeInTheDocument();
    expect(screen.queryByTestId('file-tree-skeleton')).not.toBeInTheDocument();
  });

  it('shows Delete This Empty Folder only for truly empty subfolders and hides it during zero-match search', async () => {
    setupTauriMock({
      files: [],
      folders: ['EmptyCourse'],
    });
    render(<App />);

    fireEvent.click(await screen.findByText('EmptyCourse'));
    expect(await screen.findByText('This Folder is Empty')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Delete This Empty Folder/i })).toBeInTheDocument();

    // Typing a search query hides Delete This Empty Folder and renders No matching files in EmptyCourse
    const searchInput = screen.getByPlaceholderText(/Search workspace files/i);
    fireEvent.change(searchInput, { target: { value: 'missing.pdf' } });

    expect(screen.getByText('No matching files in EmptyCourse')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Delete This Empty Folder/i })).not.toBeInTheDocument();
  });

  it('focuses the explorer search input when pressing "/" in the explorer view', async () => {
    setupTauriMock({ files: COURSE_FILES });
    render(<App />);

    await screen.findByText('Algorithms');
    const searchInput = screen.getByPlaceholderText(/Search workspace files/i);
    expect(searchInput).not.toHaveFocus();

    fireEvent.keyDown(window, { key: '/' });
    expect(searchInput).toHaveFocus();
  });

  it('restores searchScope to folder when toggling off a Quick Filter, clicking Clear Filter, or disabling All Favorites', async () => {
    const filesWithStar: MockBlobRecord[] = [
      { ...COURSE_FILES[0], is_starred: false },
      { ...COURSE_FILES[1], is_starred: false },
      { ...COURSE_FILES[2], is_starred: true },
    ];
    setupTauriMock({ files: filesWithStar });
    render(<App />);

    fireEvent.click(await screen.findByText('Algorithms'));
    expect(await screen.findByText('sorting-slides.pdf')).toBeInTheDocument();

    const toolbar = screen.getByTestId('explorer-command-toolbar');
    const thisFolderBtn = within(toolbar).getByRole('button', { name: 'This Folder' });
    const allFoldersBtn = within(toolbar).getByRole('button', { name: 'All Folders' });
    const docsFilterBtn = screen.getByRole('button', { name: /^Documents$/i });

    // 1. Activate Documents Quick Filter -> switches to All Folders; toggle off -> restores This Folder
    fireEvent.click(docsFilterBtn);
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByTestId('breadcrumbs-global-scope-pill')).toHaveTextContent('All Folders');

    fireEvent.click(docsFilterBtn);
    expect(thisFolderBtn).toHaveAttribute('aria-pressed', 'true');
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByTestId('breadcrumbs-global-scope-pill')).not.toBeInTheDocument();

    // 2. Activate Documents Quick Filter again -> click "✕ Clear Filter" -> restores This Folder
    fireEvent.click(docsFilterBtn);
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'true');

    fireEvent.click(screen.getByRole('button', { name: /Clear Filter/i }));
    expect(thisFolderBtn).toHaveAttribute('aria-pressed', 'true');
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByTestId('breadcrumbs-global-scope-pill')).not.toBeInTheDocument();

    // 3. Enable All Favorites -> switches to All Folders; disable All Favorites -> restores This Folder
    const allFavoritesBtn = screen.getByRole('button', { name: /All Favorites/i });
    fireEvent.click(allFavoritesBtn);
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('Physics/quantum-notes.pdf')).toBeInTheDocument();

    fireEvent.click(allFavoritesBtn);
    expect(thisFolderBtn).toHaveAttribute('aria-pressed', 'true');
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByTestId('breadcrumbs-global-scope-pill')).not.toBeInTheDocument();
  });

  it('clears showAllFavorites when switching searchScope back to This Folder', async () => {
    const filesWithStar: MockBlobRecord[] = [
      { ...COURSE_FILES[0], is_starred: false },
      { ...COURSE_FILES[1], is_starred: false },
      { ...COURSE_FILES[2], is_starred: true },
    ];
    setupTauriMock({ files: filesWithStar });
    render(<App />);

    expect(await screen.findByText('Algorithms')).toBeInTheDocument();

    const toolbar = screen.getByTestId('explorer-command-toolbar');
    const thisFolderBtn = within(toolbar).getByRole('button', { name: 'This Folder' });
    const allFoldersBtn = within(toolbar).getByRole('button', { name: 'All Folders' });
    const allFavoritesBtn = screen.getByRole('button', { name: /All Favorites/i });

    // Enable All Favorites -> only starred file is shown and scope is All Folders
    fireEvent.click(allFavoritesBtn);
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('Physics/quantum-notes.pdf')).toBeInTheDocument();
    expect(screen.queryByText('Algorithms')).not.toBeInTheDocument();

    // Switch scope to This Folder -> clears showAllFavorites and restores normal folder listing
    fireEvent.click(thisFolderBtn);
    expect(thisFolderBtn).toHaveAttribute('aria-pressed', 'true');
    expect(allFoldersBtn).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByTestId('breadcrumbs-global-scope-pill')).not.toBeInTheDocument();
    expect(screen.getByText('Algorithms')).toBeInTheDocument();
    expect(screen.getByText('Physics')).toBeInTheDocument();
  });
});
