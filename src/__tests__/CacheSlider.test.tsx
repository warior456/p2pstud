import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { CacheSlider } from '../components/Settings/CacheSlider';
import { StorageStats } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

describe('CacheSlider Component', () => {
  const mockStats: StorageStats = {
    used_bytes: 2147483648, // 2 GB
    quota_bytes: 5368709120, // 5 GB
    pinned_bytes: 536870912, // 512 MB
    peer_count: 2,
    full_mirror: false,
    upload_bytes_per_sec: 0,
    download_bytes_per_sec: 0,
  };

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(invoke).mockImplementation(async (cmd) => {
      switch (cmd) {
        case 'is_autostart_enabled':
          return false;
        case 'get_setting':
          return 'false';
        case 'get_cache_directory':
          return '/tmp/cache';
        case 'list_blocked_files_detailed':
          return [];
        default:
          return undefined;
      }
    });
  });

  async function renderAndWaitForMount() {
    render(<CacheSlider stats={mockStats} />);
    await waitFor(() => {
      expect(screen.getByDisplayValue('/tmp/cache')).toBeInTheDocument();
    });
  }

  it('renders quota and used storage correctly', async () => {
    await renderAndWaitForMount();

    expect(screen.getByText(/Host-to-Play Cache Allocation/i)).toBeInTheDocument();
    expect(screen.getByText(/2.00 GB/i)).toBeInTheDocument();
    expect(screen.getAllByText(/5 GB/i).length).toBeGreaterThan(0);
  });

  it('triggers set_cache_limit on slider adjustment', async () => {
    await renderAndWaitForMount();

    const slider = screen.getByRole('slider');
    fireEvent.change(slider, { target: { value: '10' } });

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith('set_cache_limit', {
        bytes: 10 * 1024 * 1024 * 1024,
        fullMirror: false,
      });
      expect(slider).not.toBeDisabled();
    });
  });

  it('toggles Full Mirror mode correctly', async () => {
    await renderAndWaitForMount();

    const checkbox = screen.getByLabelText(/Enable Full Mirror Mode/i);
    fireEvent.click(checkbox);

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith('set_cache_limit', {
        bytes: null,
        fullMirror: true,
      });
      expect(checkbox).not.toBeDisabled();
    });
  });

  it('toggles start on system boot autostart setting', async () => {
    await renderAndWaitForMount();

    const autostartCheckbox = screen.getByLabelText(/Start on System Boot/i);
    expect(autostartCheckbox).toBeInTheDocument();
    fireEvent.click(autostartCheckbox);

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith('set_autostart_enabled', {
        enabled: true,
      });
      expect(autostartCheckbox).toBeChecked();
      expect(autostartCheckbox).not.toBeDisabled();
    });
  });
});
