import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import App from '../App';
import { BannerRail, BannerRailItem } from '../components/BannerRail';
import { OverlayStack } from '../components/OverlayStack';
import { StatusBanner } from '../components/ui';
import { setupTauriMock } from './test-utils/tauriMock';
import type { ToastItem } from '../hooks/useToastQueue';
import type { UploadItem, UpdateInfo } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

describe('BannerRail and OverlayStack', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  it('renders only the highest-priority banner plus an overflow switcher pill when all 5 system alerts are active simultaneously', async () => {
    const user = userEvent.setup();
    const futureTs = Math.floor(Date.now() / 1000) + 3600;

    const mock = setupTauriMock({
      handlers: {
        get_connection_status: () => ({
          is_online: false,
          relay_connected: false,
          disconnect_reason: 'no_internet',
          relay_url: null,
        }),
        get_network_profile: () => ({
          ssid: 'Campus-Guest-5G',
          profile: 'campus',
          is_known_network: false,
        }),
        get_sole_seed_files: () => [
          { hash: 'a'.repeat(64), name: 'Lecture_04_Notes.pdf', size_bytes: 2048 },
        ],
        list_files: () => [
          {
            hash: 'b'.repeat(64),
            name: 'Deprecated_Exam.pdf',
            size_bytes: 1024,
            last_accessed_at: 0,
            is_pinned: false,
            owner_node_id: 'other-node',
            deletion_scheduled_at: futureTs,
            is_cached: true,
          },
        ],
      },
    });

    render(<App />);

    // Emit active ZIP import progress so all 5 banners are active simultaneously
    await mock.emitEvent('import-progress', {
      archive_name: 'CS301_Archive.zip',
      current_entry: 3,
      total_entries: 10,
      current_file: 'notes.pdf',
      bytes_processed: 512000,
      total_bytes: 2048000,
      bytes_per_sec: 102400,
      status: 'importing',
    });

    const rail = await screen.findByTestId('banner-rail');

    await waitFor(() => {
      // Highest-priority banner (#1: Offline / Relay Unreachable) is displayed
      expect(
        within(rail).getByText(/P2P Swarm Disconnected \(Relay Unreachable\)/i)
      ).toBeInTheDocument();
      // Overflow pill reports the other 4 queued alerts
      expect(
        within(rail).getByRole('button', { name: /View 4 more alerts/i })
      ).toHaveTextContent('+4 more alerts');
    });

    // Only ONE status/alert live region is rendered inside BannerRail at a time
    const railStatuses = [
      ...within(rail).queryAllByRole('status'),
      ...within(rail).queryAllByRole('alert'),
    ];
    expect(railStatuses).toHaveLength(1);

    // Pending Community Deletion is lifted into BannerRail and NOT duplicated inside FileTree
    expect(screen.queryByText(/Pending Community Deletion/i)).not.toBeInTheDocument();

    // No persistent status banner uses animate-bounce or animate-pulse
    expect(rail.innerHTML).not.toContain('animate-bounce');
    expect(rail.innerHTML).not.toContain('animate-pulse');

    // Open the overflow switcher pill and switch to Pending Community Deletion (#2)
    await user.click(within(rail).getByRole('button', { name: /View 4 more alerts/i }));
    const menu = screen.getByRole('menu', { name: /Active system alerts/i });
    const menuItems = within(menu).getAllByRole('menuitemradio');
    expect(menuItems.map((el) => el.textContent)).toEqual([
      expect.stringContaining('Relay Unreachable'),
      expect.stringContaining('Pending Community Deletion'),
      expect.stringContaining('New Wi-Fi Detected'),
      expect.stringContaining('Sole-Seed Warning'),
      expect.stringContaining('ZIP Import Progress'),
    ]);

    // Click New Wi-Fi Detected to inspect/act on it without losing sight of the file list
    await user.click(within(menu).getByRole('menuitemradio', { name: /New Wi-Fi Detected/i }));
    expect(within(rail).getByText(/Campus-Guest-5G/i)).toBeInTheDocument();
    expect(within(rail).getByRole('button', { name: /Campus Stealth/i })).toBeInTheDocument();

    // Switch to Pending Community Deletion and verify assertive alert role without animate-bounce
    await user.click(within(rail).getByRole('button', { name: /View 4 more alerts/i }));
    await user.click(
      screen.getByRole('menuitemradio', { name: /Pending Community Deletion/i })
    );
    const deletionAlert = within(rail).getByRole('alert');
    expect(deletionAlert).toHaveTextContent(/Pending Community Deletion/i);
    expect(deletionAlert.innerHTML).not.toContain('animate-bounce');

    // Switch to Sole-Seed Warning and verify no animate-pulse
    await user.click(within(rail).getByRole('button', { name: /View 4 more alerts/i }));
    await user.click(screen.getByRole('menuitemradio', { name: /Sole-Seed Warning/i }));
    expect(within(rail).getByText(/only online copy of 1 course file/i)).toBeInTheDocument();
    expect(rail.innerHTML).not.toContain('animate-pulse');
  });

  it('falls back to highest-priority remaining alert when a manually selected banner is dismissed', async () => {
    const user = userEvent.setup();
    const banners: BannerRailItem[] = [
      {
        id: 'offline',
        priority: 1,
        label: 'Offline Mode',
        summary: 'Viewing cached files only.',
        render: (switcher) => (
          <StatusBanner urgency="polite">
            <span>Offline banner content</span>
            {switcher}
          </StatusBanner>
        ),
      },
      {
        id: 'sole-seed',
        priority: 4,
        label: 'Sole-Seed Warning',
        summary: '1 file at risk.',
        render: (switcher) => (
          <StatusBanner urgency="polite">
            <span>Sole-seed banner content</span>
            {switcher}
          </StatusBanner>
        ),
      },
    ];

    const { rerender } = render(<BannerRail banners={banners} />);
    expect(screen.getByText('Offline banner content')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /View 1 more alert/i }));
    await user.click(screen.getByRole('menuitemradio', { name: /Sole-Seed Warning/i }));
    expect(screen.getByText('Sole-seed banner content')).toBeInTheDocument();

    // Remove sole-seed banner -> falls back to Offline
    rerender(<BannerRail banners={[banners[0]]} />);
    expect(screen.getByText('Offline banner content')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /more alert/i })).not.toBeInTheDocument();
  });

  it('stacks up to two active toasts, update-available card, and UploadQueueDrawer inside one non-overlapping bottom-right flex container', () => {
    const toasts: ToastItem[] = [
      {
        id: 't1',
        message: 'Copied share link for Lecture_04_Notes.pdf',
        variant: 'info',
        durationMs: 4000,
        urgency: 'polite',
        createdAt: 1,
      },
      {
        id: 't2',
        message: 'Highlighted 2 rare/sole-seeded file(s) across your workspace.',
        variant: 'success',
        durationMs: 4000,
        urgency: 'polite',
        createdAt: 2,
      },
    ];

    const availableUpdate: UpdateInfo = {
      version: '0.3.2',
      current_version: '0.3.1',
      notes: 'Includes faster Iroh swarm peer discovery and offline cache stability fixes.',
      download_size_bytes: 12_500_000,
      is_pending: false,
      update_available: true,
    };

    const uploadQueue: UploadItem[] = [
      {
        id: 'u1',
        name: 'Lecture_04_Notes.pdf',
        size_bytes: 4_200_000,
        status: 'uploading',
      },
    ];

    render(
      <OverlayStack
        visibleToasts={toasts}
        queuedToastCount={1}
        onDismissToast={vi.fn()}
        onPauseToast={vi.fn()}
        onResumeToast={vi.fn()}
        availableUpdate={availableUpdate}
        downloadProgress={null}
        isUpdatingNow={false}
        onUpdateAndRestartNow={vi.fn()}
        onApplyUpdateOnRestart={vi.fn()}
        onDismissUpdateToast={vi.fn()}
        uploadQueue={uploadQueue}
        onDismissUpload={vi.fn()}
        onRetryUpload={vi.fn()}
        onClearUploadQueue={vi.fn()}
      />
    );

    const stack = screen.getByTestId('overlay-stack');
    expect(stack).toHaveClass(
      'fixed',
      'bottom-12',
      'right-4',
      'sm:right-6',
      'md:absolute',
      'md:bottom-4',
      'z-40',
      'flex',
      'flex-col',
      'gap-3',
      'pointer-events-none'
    );
    expect(stack).not.toHaveClass('absolute');
    expect(stack).not.toHaveClass('bottom-4');

    // All three surfaces are rendered inside the same vertical flex stack
    expect(within(stack).getByText('Copied share link for Lecture_04_Notes.pdf')).toBeInTheDocument();
    expect(
      within(stack).getByText('Highlighted 2 rare/sole-seeded file(s) across your workspace.')
    ).toBeInTheDocument();
    expect(within(stack).getByText('+1 more notification queued')).toBeInTheDocument();
    expect(within(stack).getByText('Update Available: v0.3.2')).toBeInTheDocument();
    expect(within(stack).getByText('Lecture_04_Notes.pdf')).toBeInTheDocument();

    // Neither the update card nor UploadQueueDrawer uses independent `fixed` positioning
    const statusNodes = within(stack).getAllByRole('status');
    expect(statusNodes).toHaveLength(4); // 2 toasts + update card + upload drawer
    for (const node of statusNodes) {
      expect(node.className).not.toMatch(/\bfixed\b/);
    }
  });
});
