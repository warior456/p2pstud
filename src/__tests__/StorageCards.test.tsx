import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, waitFor, fireEvent, act } from '@testing-library/react';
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

import { CacheAllocationCard, CacheLocationCard } from '../components/Settings/StorageCards';

const MOCK_STATS: StorageStats = {
  used_bytes: 2 * 1024 * 1024 * 1024,
  quota_bytes: 5 * 1024 * 1024 * 1024,
  pinned_bytes: 512 * 1024 * 1024,
  peer_count: 1,
  full_mirror: false,
  upload_bytes_per_sec: 0,
  download_bytes_per_sec: 0,
};

describe('StorageCards workflows', () => {
  let harness: TauriIpcHarness;
  let cacheDir: string;
  let pickedDirQueue: Array<string | null>;

  beforeEach(() => {
    cacheDir = '/var/lib/p2pstud/cache';
    pickedDirQueue = [];

    harness = createTauriIpcHarness({
      settings: {
        auto_host_public_files: false,
      },
    });
    harness.bind(invokeMock, listenMock);

    harness.setCommandHandler('get_setting', (args, state) => {
      if (args.key === 'auto_host_public_files') {
        return state.settings.auto_host_public_files ? 'true' : 'false';
      }
      return null;
    });
    harness.setCommandHandler('set_auto_host_public_files', (args, state) => {
      state.settings.auto_host_public_files = Boolean(args.enabled);
      return null;
    });
    harness.setCommandHandler('purge_unpinned_cache', () => 128 * 1024 * 1024);
    harness.setCommandHandler('open_data_dir', () => null);
    harness.setCommandHandler('get_cache_directory', () => cacheDir);
    harness.setCommandHandler('pick_cache_directory', () =>
      pickedDirQueue.length > 0 ? pickedDirQueue.shift() ?? null : null
    );
    harness.setCommandHandler('set_cache_directory', (args) => {
      const nextPath = String(args.path ?? '');
      cacheDir = nextPath || '/default/appdata/p2pstud/cache';
      return cacheDir;
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('handles purge_unpinned_cache cancel, confirm, and error paths', async () => {
    const user = userEvent.setup();
    const onStatsUpdated = vi.fn();

    render(<CacheAllocationCard stats={MOCK_STATS} onStatsUpdated={onStatsUpdated} />);

    await waitFor(() => {
      expect(harness.getCalls('get_setting')).toHaveLength(1);
    });

    const purgeBtn = screen.getByRole('button', { name: /Purge Unpinned Cache/i });

    // Cancel confirmation -> does not invoke purge_unpinned_cache
    await user.click(purgeBtn);
    expect(await screen.findByRole('alertdialog', { name: /Purge Unpinned Cache/i })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /^Cancel$/i }));

    expect(harness.getCalls('purge_unpinned_cache')).toHaveLength(0);
    expect(onStatsUpdated).not.toHaveBeenCalled();

    // Confirm -> invokes purge_unpinned_cache, displays freed MB, and triggers onStatsUpdated
    await user.click(purgeBtn);
    await user.click(await screen.findByRole('button', { name: /^Purge Cache$/i }));

    await waitFor(() => {
      expect(screen.getByText(/Purged unpinned cache! Freed 128\.0 MB\./i)).toBeInTheDocument();
    });
    expect(harness.getCalls('purge_unpinned_cache')).toHaveLength(1);
    expect(onStatsUpdated).toHaveBeenCalledTimes(1);

    // Error -> renders assertive error banner
    harness.failNext('purge_unpinned_cache', 'Cache directory busy');
    await user.click(purgeBtn);
    await user.click(await screen.findByRole('button', { name: /^Purge Cache$/i }));

    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent(/Failed to purge cache:.*Cache directory busy/i);
    });
    expect(harness.getCalls('purge_unpinned_cache')).toHaveLength(2);
    expect(onStatsUpdated).toHaveBeenCalledTimes(1);
  });

  it('handles open_data_dir success and error paths', async () => {
    const user = userEvent.setup();

    render(<CacheAllocationCard stats={MOCK_STATS} />);

    await waitFor(() => {
      expect(harness.getCalls('get_setting')).toHaveLength(1);
    });

    const openBtn = screen.getByRole('button', { name: /Open Data Folder/i });

    // Success
    await user.click(openBtn);
    await waitFor(() => {
      expect(harness.getCalls('open_data_dir')).toHaveLength(1);
    });
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();

    // Error
    harness.failNext('open_data_dir', 'File manager unavailable');
    await user.click(openBtn);

    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent(
        /Failed to open data directory:.*File manager unavailable/i
      );
    });
    expect(harness.getCalls('open_data_dir')).toHaveLength(2);
  });

  it('syncs and saves set_auto_host_public_files and rolls back on error', async () => {
    const user = userEvent.setup();

    render(<CacheAllocationCard stats={MOCK_STATS} />);

    await waitFor(() => {
      expect(harness.getCalls('get_setting')).toHaveLength(1);
    });

    const autoHostCheckbox = screen.getByLabelText(/Auto-Seed Public Swarm Files/i) as HTMLInputElement;
    expect(autoHostCheckbox.checked).toBe(false);

    // Toggle on -> saves enabled: true
    await user.click(autoHostCheckbox);

    await waitFor(() => {
      expect(harness.getCalls('set_auto_host_public_files')).toHaveLength(1);
      expect(screen.getByText(/^Saved$/i)).toBeInTheDocument();
    });
    expect(harness.getCalls('set_auto_host_public_files')[0].args).toEqual({ enabled: true });
    expect(autoHostCheckbox.checked).toBe(true);

    // Toggle off fails -> rolls back to true and shows error alert
    harness.failNext('set_auto_host_public_files', 'Settings DB read-only');
    await user.click(autoHostCheckbox);

    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent(
        /Failed to update public auto-hosting:.*Settings DB read-only/i
      );
    });
    expect(autoHostCheckbox.checked).toBe(true);
  });

  it('handles pick_cache_directory cancel, folder selection, set_cache_directory reset default, and errors', async () => {
    const user = userEvent.setup();

    render(<CacheLocationCard />);

    const pathInput = screen.getByLabelText(/Cache Storage Location/i) as HTMLInputElement;
    await waitFor(() => {
      expect(pathInput.value).toBe('/var/lib/p2pstud/cache');
    });

    const chooseBtn = screen.getByRole('button', { name: /Choose Folder\.\.\./i });
    const resetBtn = screen.getByRole('button', { name: /Reset Default/i });

    // Cancel picker -> returns null, never calls set_cache_directory
    pickedDirQueue.push(null);
    await user.click(chooseBtn);

    await waitFor(() => {
      expect(harness.getCalls('pick_cache_directory')).toHaveLength(1);
    });
    expect(harness.getCalls('set_cache_directory')).toHaveLength(0);
    expect(pathInput.value).toBe('/var/lib/p2pstud/cache');

    // Select a custom folder -> invokes set_cache_directory and updates displayed path
    pickedDirQueue.push('/mnt/external-ssd/p2pstud-cache');
    await user.click(chooseBtn);

    await waitFor(() => {
      expect(pathInput.value).toBe('/mnt/external-ssd/p2pstud-cache');
      expect(
        screen.getByText(
          /Storage location updated to: \/mnt\/external-ssd\/p2pstud-cache\. Restart app to apply\./i
        )
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('pick_cache_directory')).toHaveLength(2);
    expect(harness.getCalls('set_cache_directory')).toHaveLength(1);
    expect(harness.getCalls('set_cache_directory')[0].args).toEqual({
      path: '/mnt/external-ssd/p2pstud-cache',
    });

    // Reset default -> invokes set_cache_directory with empty string
    await user.click(resetBtn);

    await waitFor(() => {
      expect(pathInput.value).toBe('/default/appdata/p2pstud/cache');
      expect(
        screen.getByText(/Reset to default location\. Restart app to apply\./i)
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('set_cache_directory')).toHaveLength(2);
    expect(harness.getCalls('set_cache_directory')[1].args).toEqual({ path: '' });

    // Error on set_cache_directory -> renders assertive error banner
    pickedDirQueue.push('/readonly/path');
    harness.failNext('set_cache_directory', 'Permission denied');
    await user.click(chooseBtn);

    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent(
        /Failed to update location:.*Permission denied/i
      );
    });
  });

  it('renders Restart Now button after cache location change and handles restart_app success and fallback error', async () => {
    const user = userEvent.setup();
    harness.setCommandHandler('restart_app', () => undefined);

    render(<CacheLocationCard />);

    await waitFor(() => {
      expect(
        (screen.getByLabelText(/Cache Storage Location/i) as HTMLInputElement).value
      ).toBe('/var/lib/p2pstud/cache');
    });

    // Update cache location -> shows Restart Now button
    pickedDirQueue.push('/mnt/secondary/p2pstud-cache');
    await user.click(screen.getByRole('button', { name: /Choose Folder\.\.\./i }));

    const restartBtn = await screen.findByRole('button', { name: /Restart Now/i });
    await user.click(restartBtn);
    await waitFor(() => {
      expect(harness.getCalls('restart_app')).toHaveLength(1);
    });

    // Reset default -> shows Restart Now button; if restart_app rejects, renders assertive fallback message
    await user.click(screen.getByRole('button', { name: /Reset Default/i }));
    const resetRestartBtn = await screen.findByRole('button', { name: /Restart Now/i });

    harness.failNext('restart_app', 'Platform restart blocked');
    await user.click(resetRestartBtn);

    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent(
        /Could not restart automatically.*Platform restart blocked.*manually/i
      );
    });
    expect(harness.getCalls('restart_app')).toHaveLength(2);
  });

  it('cancels a pending 300ms debounced cache slider save when Full Mirror Mode is enabled within the debounce window', async () => {
    vi.useFakeTimers();
    const onStatsUpdated = vi.fn();

    render(<CacheAllocationCard stats={MOCK_STATS} onStatsUpdated={onStatsUpdated} />);

    // Flush initial get_setting effect
    await act(async () => {
      await Promise.resolve();
    });
    expect(harness.getCalls('get_setting')).toHaveLength(1);

    const slider = screen.getByLabelText(/Cache Quota Limit/i) as HTMLInputElement;
    const fullMirrorCheckbox = screen.getByLabelText(/Enable Full Mirror Mode/i) as HTMLInputElement;
    expect(fullMirrorCheckbox.checked).toBe(false);

    // Drag cache slider -> starts 300ms debounce
    act(() => {
      fireEvent.change(slider, { target: { value: '20' } });
    });
    expect(harness.getCalls('set_cache_limit')).toHaveLength(0);

    // Within 300ms, enable Full Mirror Mode -> cancels pending slider debounce and sends only fullMirror: true
    await act(async () => {
      vi.advanceTimersByTime(150);
      fireEvent.click(fullMirrorCheckbox);
      await Promise.resolve();
    });

    expect(harness.getCalls('set_cache_limit')).toHaveLength(1);
    expect(harness.getCalls('set_cache_limit')[0].args).toEqual({
      bytes: null,
      fullMirror: true,
    });
    expect(fullMirrorCheckbox.checked).toBe(true);
    expect(slider).toBeDisabled();

    // Advance well past the original 300ms debounce window -> stale slider save must NOT fire
    await act(async () => {
      vi.advanceTimersByTime(500);
      await Promise.resolve();
    });

    expect(harness.getCalls('set_cache_limit')).toHaveLength(1);
    expect(harness.getCalls('set_cache_limit')[0].args).toEqual({
      bytes: null,
      fullMirror: true,
    });
    expect(onStatsUpdated).toHaveBeenCalledTimes(1);
  });
});
