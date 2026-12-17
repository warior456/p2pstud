import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, waitFor, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createTauriIpcHarness, type TauriIpcHarness } from './helpers/tauriIpcHarness';
import type { StorageStats } from '../types';

const { invokeMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: invokeMock,
}));

import { BandwidthSettings } from '../components/Settings/BandwidthSettings';

describe('BandwidthSettings workflows', () => {
  let harness: TauriIpcHarness;

  beforeEach(() => {
    harness = createTauriIpcHarness({
      settings: {
        bandwidth_cap: '1mb',
        battery_mode: 'eco',
        pause_on_battery: false,
        warn_metered: false,
      },
    });
    harness.bind(invokeMock);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('loads initial bandwidth, battery mode, and metered settings from get_app_settings', async () => {
    render(<BandwidthSettings />);

    await waitFor(() => {
      expect((screen.getByRole('combobox') as HTMLSelectElement).value).toBe('1mb');
    });

    expect(screen.getByDisplayValue('eco')).toBeChecked();
    expect(screen.getByLabelText(/Warn on Mobile Hotspots/i)).not.toBeChecked();
  });

  it('migrates legacy pause_on_battery flag when battery_mode is absent', async () => {
    // Legacy pause_on_battery: false -> migrates to 'normal'
    harness = createTauriIpcHarness({
      settings: {
        bandwidth_cap: '512kb',
        battery_mode: undefined,
        pause_on_battery: false,
        warn_metered: true,
      },
    });
    harness.bind(invokeMock);

    const { unmount } = render(<BandwidthSettings />);

    await waitFor(() => {
      expect(screen.getByDisplayValue('normal')).toBeChecked();
    });
    unmount();

    // Legacy pause_on_battery: true -> migrates to 'pause'
    harness = createTauriIpcHarness({
      settings: {
        bandwidth_cap: '128kb',
        battery_mode: undefined,
        pause_on_battery: true,
        warn_metered: true,
      },
    });
    harness.bind(invokeMock);

    render(<BandwidthSettings />);

    await waitFor(() => {
      expect(screen.getByDisplayValue('pause')).toBeChecked();
      expect((screen.getByRole('combobox') as HTMLSelectElement).value).toBe('128kb');
    });
  });

  it('formats live upload and download speeds across zero, KB/s, and MB/s ranges', async () => {
    const stats: StorageStats = {
      used_bytes: 1024,
      quota_bytes: 1024 * 1024,
      pinned_bytes: 0,
      peer_count: 3,
      full_mirror: false,
      upload_bytes_per_sec: 512 * 1024, // 512.0 KB/s
      download_bytes_per_sec: 2.5 * 1024 * 1024, // 2.50 MB/s
    };

    const { rerender } = render(<BandwidthSettings stats={stats} />);

    expect(screen.getByText('512.0 KB/s')).toBeInTheDocument();
    expect(screen.getByText('2.50 MB/s')).toBeInTheDocument();

    rerender(
      <BandwidthSettings
        stats={{
          ...stats,
          upload_bytes_per_sec: 0,
          download_bytes_per_sec: 0,
        }}
      />
    );

    expect(screen.getAllByText('0.0 KB/s')).toHaveLength(2);

    await waitFor(() => {
      expect(harness.getCalls('get_app_settings')).toHaveLength(1);
    });
  });

  it('saves bandwidth_cap, battery_mode, and warn_metered and clears the success toast after 3s', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });

    render(<BandwidthSettings />);

    await waitFor(() => {
      expect((screen.getByRole('combobox') as HTMLSelectElement).value).toBe('1mb');
    });

    await user.selectOptions(screen.getByRole('combobox'), '2mb');
    await user.click(screen.getByDisplayValue('normal'));
    await user.click(screen.getByLabelText(/Warn on Mobile Hotspots/i));

    await user.click(screen.getByRole('button', { name: /Save Bandwidth & Battery Settings/i }));

    await waitFor(() => {
      expect(screen.getByText(/Settings saved successfully!/i)).toBeInTheDocument();
    });

    expect(harness.state.settings.bandwidth_cap).toBe('2mb');
    expect(harness.state.settings.battery_mode).toBe('normal');
    expect(harness.state.settings.warn_metered).toBe(true);

    act(() => {
      vi.advanceTimersByTime(3000);
    });

    expect(screen.queryByText(/Settings saved successfully!/i)).not.toBeInTheDocument();
  });

  it('alerts the user when saving bandwidth settings fails', async () => {
    const user = userEvent.setup();
    const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});

    harness.failNext('set_battery_mode', 'Battery daemon unavailable');

    render(<BandwidthSettings />);

    await waitFor(() => {
      expect((screen.getByRole('combobox') as HTMLSelectElement).value).toBe('1mb');
    });

    await user.click(screen.getByRole('button', { name: /Save Bandwidth & Battery Settings/i }));

    await waitFor(() => {
      expect(alertSpy).toHaveBeenCalledWith(
        expect.stringMatching(/Failed to save settings:.*Battery daemon unavailable/i)
      );
    });

    expect(screen.queryByText(/Settings saved successfully!/i)).not.toBeInTheDocument();
  });
});
