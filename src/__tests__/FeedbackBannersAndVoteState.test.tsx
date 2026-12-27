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

const MY_NODE_ID = 'a'.repeat(64);

const BASE_FILE: MockBlobRecord = {
  hash: '3'.repeat(64),
  name: 'algorithms-summary.pdf',
  size_bytes: 4096,
  last_accessed_at: 1700000100,
  is_pinned: false,
  owner_node_id: MY_NODE_ID,
  seed_count: 2,
  is_cached: true,
  is_quarantined: false,
  upvotes: 2,
  downvotes: 0,
  net_rating: 2,
  user_rating: 0,
  is_starred: false,
};

describe('Unified feedback banners, catalog retry, optimistic rollback, and persisted vote state', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('displays an assertive inline explorer StatusBanner with Retry when loadWorkspaceFiles fails and clears on retry', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    let shouldFail = true;

    setupTauriMock({
      nodeId: MY_NODE_ID,
      files: [BASE_FILE],
      handlers: {
        list_files: () => {
          if (shouldFail) {
            return Promise.reject(new Error('SQLite busy'));
          }
          return [BASE_FILE];
        },
      },
    });

    render(<App />);

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent(/Could not load workspace files/i);
    const retryButton = within(alert).getByRole('button', { name: 'Retry' });

    shouldFail = false;
    fireEvent.click(retryButton);

    expect(await screen.findByText('algorithms-summary.pdf')).toBeInTheDocument();
    await waitFor(() => {
      expect(screen.queryByText(/Could not load workspace files/i)).not.toBeInTheDocument();
    });

    warnSpy.mockRestore();
  });

  it('optimistically updates pin/unpin and rolls back with an assertive error banner when IPC fails', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    let rejectPin!: (reason?: unknown) => void;
    let rejectUnpin!: (reason?: unknown) => void;

    const pinnedFile: MockBlobRecord = {
      ...BASE_FILE,
      hash: '4'.repeat(64),
      name: 'pinned-notes.pdf',
      is_pinned: true,
    };

    setupTauriMock({
      nodeId: MY_NODE_ID,
      files: [BASE_FILE, pinnedFile],
      handlers: {
        pin_file: () => new Promise((_, reject) => { rejectPin = reject; }),
        unpin_file: () => new Promise((_, reject) => { rejectUnpin = reject; }),
      },
    });

    render(<App />);
    expect(await screen.findByText('algorithms-summary.pdf')).toBeInTheDocument();
    expect(screen.getByText('Seeding')).toBeInTheDocument();

    // Pin -> optimistically shows Pinned before IPC resolves
    fireEvent.click(screen.getByRole('button', { name: 'Actions for algorithms-summary.pdf' }));
    fireEvent.click(screen.getByRole('menuitem', { name: /Keep Offline \(Pin\)/i }));

    await waitFor(() => {
      expect(screen.getAllByText('Pinned')).toHaveLength(2);
    });

    // Reject pin -> reverts to Seeding and shows assertive error banner
    rejectPin(new Error('Disk full'));
    const pinAlert = await screen.findByRole('alert');
    expect(pinAlert).toHaveTextContent(/Could not pin "algorithms-summary\.pdf"/i);
    await waitFor(() => {
      expect(screen.getAllByText('Pinned')).toHaveLength(1);
      expect(screen.getByText('Seeding')).toBeInTheDocument();
    });

    // Unpin -> optimistically shows Seeding, then reverts on error
    fireEvent.click(screen.getByRole('button', { name: 'Actions for pinned-notes.pdf' }));
    fireEvent.click(screen.getByRole('menuitem', { name: /Unpin from Offline/i }));

    await waitFor(() => {
      expect(screen.getAllByText('Seeding')).toHaveLength(2);
    });

    rejectUnpin(new Error('DB locked'));
    await waitFor(() => {
      const alerts = screen.getAllByRole('alert');
      expect(alerts.some((el) => /Could not unpin "pinned-notes\.pdf"/i.test(el.textContent ?? ''))).toBe(true);
    });
    await waitFor(() => {
      expect(screen.getByText('Pinned')).toBeInTheDocument();
    });

    errSpy.mockRestore();
  });

  it('optimistically updates star toggle and rolls back with an assertive error banner when IPC fails', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    let rejectStar!: (reason?: unknown) => void;

    setupTauriMock({
      nodeId: MY_NODE_ID,
      files: [BASE_FILE],
      handlers: {
        toggle_star: () => new Promise((_, reject) => { rejectStar = reject; }),
      },
    });

    render(<App />);
    const starBtn = await screen.findByRole('button', { name: /Star algorithms-summary\.pdf/i });
    fireEvent.click(starBtn);

    // Optimistically starred
    expect(await screen.findByRole('button', { name: /Remove star from algorithms-summary\.pdf/i })).toBeInTheDocument();

    // Reject -> reverts back to unstarred and shows assertive error banner
    rejectStar(new Error('Write failed'));
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent(/Could not update favorite status for "algorithms-summary\.pdf"/i);
    expect(await screen.findByRole('button', { name: /Star algorithms-summary\.pdf/i })).toBeInTheDocument();

    warnSpy.mockRestore();
  });

  it('optimistically updates rating, clears on second click with rating 0, persists backend user_rating, and rolls back on failure', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    let currentRating: -1 | 0 | 1 = 0;
    let currentNet = 2;
    let failNextRate = false;

    const { invokeMock } = setupTauriMock({
      nodeId: MY_NODE_ID,
      files: [BASE_FILE],
      handlers: {
        list_files: () => [
          {
            ...BASE_FILE,
            user_rating: currentRating,
            net_rating: currentNet,
          },
        ],
        rate_file: (args) => {
          if (failNextRate) {
            return Promise.reject(new Error('Network offline'));
          }
          const next = (args?.rating as -1 | 0 | 1) ?? 0;
          currentNet += next - currentRating;
          currentRating = next;
          return undefined;
        },
      },
    });

    render(<App />);
    const upBtn = await screen.findByRole('button', { name: /Rate algorithms-summary\.pdf helpful \(\+1\)/i });
    expect(upBtn).toHaveAttribute('aria-pressed', 'false');

    // First click votes +1
    fireEvent.click(upBtn);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith('rate_file', { hash: BASE_FILE.hash, rating: 1 });
    });
    const activeUpBtn = await screen.findByRole('button', { name: /Remove helpful rating for algorithms-summary\.pdf/i });
    expect(activeUpBtn).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('+3')).toBeInTheDocument();

    // Second click sends 0 to clear the vote
    fireEvent.click(activeUpBtn);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith('rate_file', { hash: BASE_FILE.hash, rating: 0 });
    });
    const clearedUpBtn = await screen.findByRole('button', { name: /Rate algorithms-summary\.pdf helpful \(\+1\)/i });
    expect(clearedUpBtn).toHaveAttribute('aria-pressed', 'false');
    expect(screen.getByText('+2')).toBeInTheDocument();

    // Failing vote rolls back and shows assertive error banner
    failNextRate = true;
    fireEvent.click(clearedUpBtn);
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent(/Could not update rating for "algorithms-summary\.pdf"/i);
    await waitFor(() => {
      const revertedBtn = screen.getByRole('button', { name: /Rate algorithms-summary\.pdf helpful \(\+1\)/i });
      expect(revertedBtn).toHaveAttribute('aria-pressed', 'false');
      expect(screen.getByText('+2')).toBeInTheDocument();
    });

    warnSpy.mockRestore();
  });

  it('surfaces Copy Hash success and error notifications via the top-level StatusBanner', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const writeText = vi
      .fn()
      .mockResolvedValueOnce(undefined)
      .mockRejectedValueOnce(new Error('Permission denied'));
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText },
      configurable: true,
    });

    setupTauriMock({
      nodeId: MY_NODE_ID,
      files: [BASE_FILE],
    });

    render(<App />);
    expect(await screen.findByText('algorithms-summary.pdf')).toBeInTheDocument();

    // Success copy
    fireEvent.click(screen.getByRole('button', { name: 'Actions for algorithms-summary.pdf' }));
    fireEvent.click(screen.getByRole('menuitem', { name: /Copy Hash/i }));

    await waitFor(() => {
      expect(screen.getByText('Copied hash for "algorithms-summary.pdf" to clipboard.')).toBeInTheDocument();
    });

    // Failing copy shows assertive alert banner
    fireEvent.click(screen.getByRole('button', { name: 'Actions for algorithms-summary.pdf' }));
    fireEvent.click(screen.getByRole('menuitem', { name: /Copy Hash/i }));

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('Could not copy hash for "algorithms-summary.pdf" to clipboard.');

    warnSpy.mockRestore();
  });
});
