import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, waitFor, within, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createTauriIpcHarness, type TauriIpcHarness } from './helpers/tauriIpcHarness';
import type { StorageStats } from '../types';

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

import { SettingsWorkbench } from '../components/Settings/SettingsWorkbench';

const MOCK_STATS: StorageStats = {
  used_bytes: 2 * 1024 * 1024 * 1024,
  quota_bytes: 5 * 1024 * 1024 * 1024,
  pinned_bytes: 512 * 1024 * 1024,
  peer_count: 0,
  full_mirror: false,
  upload_bytes_per_sec: 0,
  download_bytes_per_sec: 0,
  is_online: true,
  relay_connected: false,
};

describe('SettingsWorkbench', () => {
  let harness: TauriIpcHarness;

  beforeEach(() => {
    harness = createTauriIpcHarness({
      databases: [],
      settings: {
        bandwidth_cap: '512kb',
        battery_mode: 'pause',
        warn_metered: true,
        network_secret: '',
        relay_url: 'https://euc1-1.relay.n0.iroh.link/',
      },
    });
    harness.bind(invokeMock, listenMock);
    const baseImpl = invokeMock.getMockImplementation();
    let autostartEnabled = false;
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'is_autostart_enabled') return autostartEnabled;
      if (cmd === 'set_autostart_enabled') {
        autostartEnabled = Boolean(args?.enabled);
        return null;
      }
      if (cmd === 'get_cache_directory') return '/tmp/p2pstud-cache';
      if (cmd === 'list_blocked_files_detailed') return [];
      if (cmd === 'get_setting') return 'false';
      return baseImpl ? baseImpl(cmd, args) : undefined;
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('renders all 5 rail anchor groups with zero tablists and filters cards live by search keyword', async () => {
    const user = userEvent.setup();

    render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
      />
    );

    expect(screen.queryByRole('tablist')).not.toBeInTheDocument();

    const rail = screen.getByRole('navigation', { name: /Settings sections/i });
    expect(within(rail).getByRole('button', { name: /Storage & Cache/i })).toBeInTheDocument();
    expect(within(rail).getByRole('button', { name: /Bandwidth & Battery/i })).toBeInTheDocument();
    expect(within(rail).getByRole('button', { name: /Network & Peers/i })).toBeInTheDocument();
    expect(within(rail).getByRole('button', { name: /Workspaces/i })).toBeInTheDocument();
    expect(within(rail).getByRole('button', { name: /System & Backups/i })).toBeInTheDocument();

    // Type "boot" -> filters down to System Startup card only
    const searchInput = screen.getByLabelText(/Search settings/i);
    await user.type(searchInput, 'boot');

    expect(screen.getByText('System Startup')).toBeInTheDocument();
    expect(screen.queryByText('Host-to-Play Cache Allocation')).not.toBeInTheDocument();
    expect(screen.queryByText('Live Swarm Bandwidth')).not.toBeInTheDocument();
    expect(screen.queryByText('Network Databases & Workspaces')).not.toBeInTheDocument();

    // Toggle Start on System Boot and see inline Saved badge
    const bootToggle = screen.getByRole('checkbox', { name: /Start on System Boot/i });
    await user.click(bootToggle);

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith('set_autostart_enabled', { enabled: true });
      expect(screen.getByText(/^Saved$/i)).toBeInTheDocument();
    });

    // Clear search -> restores all 5 sections
    await user.click(screen.getByRole('button', { name: /Clear settings search/i }));
    expect(screen.getByText('Host-to-Play Cache Allocation')).toBeInTheDocument();
    expect(screen.getByText('Live Swarm Bandwidth')).toBeInTheDocument();
    expect(screen.getByText('Network Databases & Workspaces')).toBeInTheDocument();
  });

  it('shows a clear No matching settings state when search matches zero cards', async () => {
    const user = userEvent.setup();

    render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
      />
    );

    const searchInput = screen.getByLabelText(/Search settings/i);
    await user.type(searchInput, 'zzzznonexistent');

    expect(screen.getByText('No matching settings')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /Clear search/i }));
    expect(screen.queryByText('No matching settings')).not.toBeInTheDocument();
    expect(screen.getByText('Host-to-Play Cache Allocation')).toBeInTheDocument();
  });

  it('jumps to Workspaces via the rail and shows a guided empty state with Refresh when databases is empty', async () => {
    const user = userEvent.setup();
    const scrollSpy = vi.fn();
    Element.prototype.scrollIntoView = scrollSpy;

    render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
      />
    );

    const rail = screen.getByRole('navigation', { name: /Settings sections/i });
    const workspacesRailBtn = within(rail).getByRole('button', { name: /Workspaces/i });
    await user.click(workspacesRailBtn);

    expect(workspacesRailBtn).toHaveAttribute('aria-current', 'location');
    expect(scrollSpy).toHaveBeenCalled();

    expect(screen.getByText('No isolated workspaces found')).toBeInTheDocument();

    const callsBefore = harness.getCalls('list_network_databases').length;
    await user.click(screen.getByRole('button', { name: /^Refresh$/i }));

    await waitFor(() => {
      expect(harness.getCalls('list_network_databases').length).toBeGreaterThan(callsBefore);
    });
  });

  it('debounces cache quota slider drags by 300ms and rolls back with inline error on failure', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });

    render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
      />
    );

    const slider = screen.getByLabelText(/Cache Quota Limit/i) as HTMLInputElement;

    // Rapid drags should debounce into a single set_cache_limit IPC call
    fireEvent.change(slider, { target: { value: '8' } });
    fireEvent.change(slider, { target: { value: '12' } });
    fireEvent.change(slider, { target: { value: '16' } });

    expect(harness.getCalls('set_cache_limit')).toHaveLength(0);

    await act(async () => {
      vi.advanceTimersByTime(300);
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(harness.getCalls('set_cache_limit')).toHaveLength(1);
    });
    expect(harness.getCalls('set_cache_limit')[0].args).toEqual({
      bytes: 16 * 1024 * 1024 * 1024,
      fullMirror: false,
    });
    expect(screen.getByText(/^Saved$/i)).toBeInTheDocument();

    // Now simulate failure on next drag -> should roll back to 16 and render inline error alert
    harness.failNext('set_cache_limit', 'Disk quota write failed');
    fireEvent.change(slider, { target: { value: '24' } });

    await act(async () => {
      vi.advanceTimersByTime(300);
      await Promise.resolve();
    });

    await waitFor(() => {
      const alerts = screen.getAllByRole('alert');
      expect(alerts.some((el) => /Disk quota write failed/i.test(el.textContent || ''))).toBe(true);
    });
    expect(slider.value).toBe('16');
  });

  it('synchronizes active rail state with keyboard focus inside a section', async () => {
    render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
      />
    );

    await waitFor(() => {
      expect(screen.getByDisplayValue('/tmp/p2pstud-cache')).toBeInTheDocument();
    });

    const rail = screen.getByRole('navigation', { name: /Settings sections/i });
    const systemRailBtn = within(rail).getByRole('button', { name: /System & Backups/i });
    expect(systemRailBtn).not.toHaveAttribute('aria-current');

    const bootToggle = screen.getByRole('checkbox', { name: /Start on System Boot/i });
    fireEvent.focus(bootToggle);

    expect(systemRailBtn).toHaveAttribute('aria-current', 'location');
  });

  it('clears active search filter and scrolls to a hidden target section once it remounts', async () => {
    const user = userEvent.setup();
    const scrolledSections: string[] = [];
    const scrollSpy = vi.fn(function (this: Element) {
      scrolledSections.push(this.id);
    });
    Element.prototype.scrollIntoView = scrollSpy;

    const onBackToFiles = vi.fn();
    const onRerunOnboarding = vi.fn();

    const { rerender } = render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={onBackToFiles}
        onRerunOnboarding={onRerunOnboarding}
        targetSection="storage-cache"
        targetSectionNonce={0}
      />
    );

    // Filter down to System Startup only, unmounting Network & Peers
    const searchInput = screen.getByLabelText(/Search settings/i) as HTMLInputElement;
    await user.type(searchInput, 'autostart');
    expect(searchInput.value).toBe('autostart');
    expect(document.getElementById('network-peers')).toBeNull();

    scrollSpy.mockClear();
    scrolledSections.length = 0;

    // Trigger an external jump (e.g. OfflineBanner / TelemetryBar) to the hidden section
    rerender(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={onBackToFiles}
        onRerunOnboarding={onRerunOnboarding}
        targetSection="network-peers"
        targetSectionNonce={1}
      />
    );

    await waitFor(() => {
      expect(searchInput.value).toBe('');
      expect(document.getElementById('network-peers')).not.toBeNull();
      expect(scrollSpy).toHaveBeenCalledTimes(1);
    });

    expect(scrolledSections).toEqual(['network-peers']);
    const rail = screen.getByRole('navigation', { name: /Settings sections/i });
    const networkRailBtn = within(rail).getByRole('button', { name: /Network & Peers/i });
    expect(networkRailBtn).toHaveAttribute('aria-current', 'location');
  });

  it('waits for search to clear before scrolling when target section is already visible during search, and supports repeated unfiltered jumps', async () => {
    const user = userEvent.setup();
    const scrollObservations: Array<{ id: string; mountedSectionCount: number }> = [];
    const scrollSpy = vi.fn(function (this: Element) {
      scrollObservations.push({
        id: this.id,
        mountedSectionCount: document.querySelectorAll('section[id]').length,
      });
    });
    Element.prototype.scrollIntoView = scrollSpy;

    const onBackToFiles = vi.fn();
    const onRerunOnboarding = vi.fn();

    const { rerender } = render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={onBackToFiles}
        onRerunOnboarding={onRerunOnboarding}
        targetSection="storage-cache"
        targetSectionNonce={0}
      />
    );

    // Filter to "autostart" so system-backups is currently visible while sections above it are unmounted
    const searchInput = screen.getByLabelText(/Search settings/i) as HTMLInputElement;
    await user.type(searchInput, 'autostart');
    expect(document.querySelectorAll('section[id]').length).toBe(1);
    expect(document.getElementById('system-backups')).not.toBeNull();

    scrollSpy.mockClear();
    scrollObservations.length = 0;

    // Jump to system-backups while filtered -> must wait until all 5 sections remount
    rerender(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={onBackToFiles}
        onRerunOnboarding={onRerunOnboarding}
        targetSection="system-backups"
        targetSectionNonce={1}
      />
    );

    await waitFor(() => {
      expect(searchInput.value).toBe('');
      expect(scrollSpy).toHaveBeenCalledTimes(1);
    });

    expect(scrollObservations).toEqual([{ id: 'system-backups', mountedSectionCount: 5 }]);

    // Repeated jump to the same section while unfiltered must still scroll
    rerender(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={onBackToFiles}
        onRerunOnboarding={onRerunOnboarding}
        targetSection="system-backups"
        targetSectionNonce={2}
      />
    );

    await waitFor(() => {
      expect(scrollSpy).toHaveBeenCalledTimes(2);
    });
    expect(scrollObservations[1]).toEqual({ id: 'system-backups', mountedSectionCount: 5 });
  });

  it('gates 3-second list_peers polling to only when activeSection is network-peers', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });

    render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
        targetSection="storage-cache"
      />
    );

    await waitFor(() => {
      expect(harness.getCalls('list_peers').length).toBeGreaterThanOrEqual(1);
    });

    // While on storage-cache, advancing timers must NOT poll list_peers
    const countOnStorage = harness.getCalls('list_peers').length;
    await act(async () => {
      vi.advanceTimersByTime(6500);
      await Promise.resolve();
    });
    expect(harness.getCalls('list_peers').length).toBe(countOnStorage);

    // Switch to network-peers -> polls every 3000ms
    const rail = screen.getByRole('navigation', { name: /Settings sections/i });
    fireEvent.click(within(rail).getByRole('button', { name: /Network & Peers/i }));

    const countBeforePoll = harness.getCalls('list_peers').length;
    await act(async () => {
      vi.advanceTimersByTime(3000);
      await Promise.resolve();
    });
    expect(harness.getCalls('list_peers').length).toBe(countBeforePoll + 1);

    await act(async () => {
      vi.advanceTimersByTime(3000);
      await Promise.resolve();
    });
    expect(harness.getCalls('list_peers').length).toBe(countBeforePoll + 2);

    // Switch back to storage-cache -> polling stops again
    fireEvent.click(within(rail).getByRole('button', { name: /Storage & Cache/i }));
    const countAfterLeaving = harness.getCalls('list_peers').length;

    await act(async () => {
      vi.advanceTimersByTime(6500);
      await Promise.resolve();
    });
    expect(harness.getCalls('list_peers').length).toBe(countAfterLeaving);
  });

  it('flushes a pending debounced cache quota slider save when live search unmounts CacheAllocationCard', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });

    render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
      />
    );

    await waitFor(() => {
      expect(screen.getByDisplayValue('/tmp/p2pstud-cache')).toBeInTheDocument();
    });

    const slider = screen.getByLabelText(/Cache Quota Limit/i) as HTMLInputElement;
    fireEvent.change(slider, { target: { value: '20' } });

    // Still within 300ms debounce window
    expect(harness.getCalls('set_cache_limit')).toHaveLength(0);

    // Filter settings so CacheAllocationCard immediately unmounts before 300ms
    const searchInput = screen.getByLabelText(/Search settings/i);
    fireEvent.change(searchInput, { target: { value: 'boot' } });

    expect(screen.queryByLabelText(/Cache Quota Limit/i)).not.toBeInTheDocument();

    // Unmount cleanup must flush the pending debounced save once
    await waitFor(() => {
      expect(harness.getCalls('set_cache_limit')).toHaveLength(1);
    });
    expect(harness.getCalls('set_cache_limit')[0].args).toEqual({
      bytes: 20 * 1024 * 1024 * 1024,
      fullMirror: false,
    });

    // Advancing past debounce window must NOT double-save
    await act(async () => {
      vi.advanceTimersByTime(500);
      await Promise.resolve();
    });
    expect(harness.getCalls('set_cache_limit')).toHaveLength(1);
  });

  it('leaves zero active update-download-progress listeners when SoftwareUpdatesCard unmounts before listen() resolves', async () => {
    let resolveUpdateListen!: () => void;
    const baseListen = listenMock.getMockImplementation();

    listenMock.mockImplementation((event: string, cb: (evt: unknown) => void) => {
      if (event === 'update-download-progress') {
        return new Promise<() => void>((resolve) => {
          resolveUpdateListen = () => {
            void harness.listen(event, cb).then(resolve);
          };
        });
      }
      return baseListen ? baseListen(event, cb) : harness.listen(event, cb);
    });

    render(
      <SettingsWorkbench
        stats={MOCK_STATS}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
      />
    );

    expect(screen.getByText('Software Updates')).toBeInTheDocument();
    expect(harness.listenerCount('update-download-progress')).toBe(0);

    // Unmount SoftwareUpdatesCard via search filter BEFORE listen() resolves
    const searchInput = screen.getByLabelText(/Search settings/i);
    fireEvent.change(searchInput, { target: { value: 'cache' } });

    expect(screen.queryByText('Software Updates')).not.toBeInTheDocument();

    // Now resolve the pending listen() promise -> unlisten must be called immediately
    await act(async () => {
      resolveUpdateListen();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(harness.listenerCount('update-download-progress')).toBe(0);
  });
});
