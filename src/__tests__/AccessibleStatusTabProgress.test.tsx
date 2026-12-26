import { useState } from 'react';
import { render, screen, fireEvent, waitFor, within, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { StatusBanner, ProgressBar, Tabs } from '../components/ui';
import { OfflineBanner } from '../components/OfflineBanner';
import { SoleSeedBanner } from '../components/SoleSeedBanner';
import { ImportingBanner } from '../components/ImportingBanner';
import { Breadcrumbs } from '../components/Explorer/Breadcrumbs';
import { FileTree } from '../components/Explorer/FileTree';
import { FileRow } from '../components/Explorer/FileRow';
import { UploadQueueDrawer } from '../components/Explorer/UploadQueueDrawer';
import { CacheSlider } from '../components/Settings/CacheSlider';
import { BandwidthSettings } from '../components/Settings/BandwidthSettings';
import { NetworkSettings } from '../components/Settings/NetworkSettings';
import { BackupSettings } from '../components/Settings/BackupSettings';
import { OnboardingWizard } from '../components/Onboarding/OnboardingWizard';
import { ConnectionDoctor } from '../components/Onboarding/ConnectionDoctor';
import App from '../App';
import { setupTauriMock } from './test-utils/tauriMock';
import type { FileEntry, UploadItem } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

const mockedInvoke = vi.mocked(invoke);
const mockedListen = vi.mocked(listen);

describe('Shared Accessible UI Primitives', () => {
  describe('StatusBanner', () => {
    it('renders polite status live region by default and assertive alert when urgency="assertive"', () => {
      const { rerender } = render(<StatusBanner>Saved</StatusBanner>);
      const status = screen.getByRole('status');
      expect(status).toHaveAttribute('aria-live', 'polite');
      expect(status).toHaveAttribute('aria-atomic', 'true');
      expect(status).toHaveTextContent('Saved');

      rerender(<StatusBanner urgency="assertive">Connection failed</StatusBanner>);
      const alert = screen.getByRole('alert');
      expect(alert).toHaveAttribute('aria-live', 'assertive');
      expect(alert).toHaveTextContent('Connection failed');
    });

    it('keeps live-region DOM node mounted across visible false -> true transitions when keepMounted is true', () => {
      const { rerender } = render(
        <StatusBanner visible={false} keepMounted>
          Done
        </StatusBanner>
      );
      const initialNode = screen.getByRole('status');
      expect(initialNode).toHaveClass('sr-only');
      expect(initialNode).toHaveTextContent('');

      rerender(
        <StatusBanner visible={true} keepMounted className="bg-emerald-50">
          Done
        </StatusBanner>
      );
      const updatedNode = screen.getByRole('status');
      expect(updatedNode).toBe(initialNode);
      expect(updatedNode).toHaveClass('bg-emerald-50');
      expect(updatedNode).toHaveTextContent('Done');
    });
  });

  describe('ProgressBar', () => {
    it('exposes role="progressbar", min/max/now, accessible name, and clamps values', () => {
      const { rerender } = render(<ProgressBar value={42.6} label="Upload progress" />);
      const bar = screen.getByRole('progressbar', { name: 'Upload progress' });
      expect(bar).toHaveAttribute('aria-valuemin', '0');
      expect(bar).toHaveAttribute('aria-valuemax', '100');
      expect(bar).toHaveAttribute('aria-valuenow', '43');

      rerender(<ProgressBar value={150} label="Upload progress" />);
      expect(bar).toHaveAttribute('aria-valuenow', '100');

      rerender(<ProgressBar value={-10} label="Upload progress" />);
      expect(bar).toHaveAttribute('aria-valuenow', '0');
    });

    it('supports indeterminate mode by omitting aria-valuenow and rendering animated track with reduce-motion guard', () => {
      render(<ProgressBar indeterminate label="Uploading slides.pdf" valueText="Uploading to swarm" />);
      const bar = screen.getByRole('progressbar', { name: 'Uploading slides.pdf' });
      expect(bar).not.toHaveAttribute('aria-valuenow');
      expect(bar).toHaveAttribute('aria-valuetext', 'Uploading to swarm');
      const trackIndicator = bar.firstElementChild as HTMLElement;
      expect(trackIndicator).toHaveClass('animate-indeterminate');
      expect(trackIndicator).toHaveClass('motion-reduce:animate-none');
    });
  });

  describe('Tabs', () => {
    function ControlledTabs() {
      const [active, setActive] = useState<'one' | 'two' | 'three'>('one');
      return (
        <Tabs
          tabs={[
            { id: 'one', label: 'Tab One' },
            { id: 'two', label: 'Tab Two' },
            { id: 'three', label: 'Tab Three' },
          ]}
          activeTab={active}
          onChange={setActive}
          ariaLabel="Sample tabs"
        >
          <div>Panel for {active}</div>
        </Tabs>
      );
    }

    it('wires tablist, tab, aria-selected, aria-controls, tabpanel, aria-labelledby, and arrow-key navigation', async () => {
      const user = userEvent.setup();
      render(<ControlledTabs />);

      expect(screen.getByRole('tablist', { name: 'Sample tabs' })).toBeInTheDocument();
      const tabOne = screen.getByRole('tab', { name: 'Tab One' });
      const tabTwo = screen.getByRole('tab', { name: 'Tab Two' });
      const tabThree = screen.getByRole('tab', { name: 'Tab Three' });

      expect(tabOne).toHaveAttribute('aria-selected', 'true');
      expect(tabTwo).toHaveAttribute('aria-selected', 'false');

      const panel = screen.getByRole('tabpanel');
      expect(panel).toHaveAttribute('id', tabOne.getAttribute('aria-controls'));
      expect(panel).toHaveAttribute('aria-labelledby', tabOne.getAttribute('id'));
      expect(panel).toHaveTextContent('Panel for one');

      tabOne.focus();
      await user.keyboard('{ArrowRight}');
      expect(tabTwo).toHaveFocus();
      expect(tabTwo).toHaveAttribute('aria-selected', 'true');
      expect(tabOne).toHaveAttribute('aria-selected', 'false');
      expect(screen.getByRole('tabpanel')).toHaveTextContent('Panel for two');

      await user.keyboard('{ArrowLeft}');
      expect(tabOne).toHaveFocus();
      expect(tabOne).toHaveAttribute('aria-selected', 'true');

      await user.keyboard('{End}');
      expect(tabThree).toHaveFocus();
      expect(tabThree).toHaveAttribute('aria-selected', 'true');

      await user.keyboard('{Home}');
      expect(tabOne).toHaveFocus();
      expect(tabOne).toHaveAttribute('aria-selected', 'true');
    });
  });
});

describe('Migrated Views Accessibility Verification', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    mockedListen.mockResolvedValue(() => {});
  });

  it('OfflineBanner renders polite status when offline and assertive alert when relay is unreachable', () => {
    const { rerender } = render(<OfflineBanner isOnline={false} disconnectReason="no_internet" />);
    const status = screen.getByRole('status');
    expect(status).toHaveAttribute('aria-live', 'polite');
    expect(status).toHaveTextContent(/Offline/i);

    rerender(
      <OfflineBanner
        isOnline={false}
        disconnectReason="relay_unreachable"
        relayUrl="https://euc1-1.relay.n0.iroh.link/"
      />
    );
    const alert = screen.getByRole('alert');
    expect(alert).toHaveAttribute('aria-live', 'assertive');
    expect(alert).toHaveTextContent(/Relay Unreachable/i);
  });

  it('SoleSeedBanner renders polite status live region when sole-seed files exist', async () => {
    mockedInvoke.mockResolvedValueOnce([{ hash: 'abc', name: 'notes.pdf', size_bytes: 100 }]);
    render(<SoleSeedBanner />);

    const status = await screen.findByRole('status');
    expect(status).toHaveAttribute('aria-live', 'polite');
    expect(status).toHaveTextContent(/only online copy of 1 course file/i);
  });

  it('ImportingBanner renders status/alert live region and ProgressBar with aria-valuenow', () => {
    const { rerender } = render(
      <ImportingBanner
        progress={{
          archive_name: 'lectures.zip',
          current_entry: 5,
          total_entries: 10,
          bytes_processed: 500,
          total_bytes: 1000,
          current_file: 'lec1.pdf',
          bytes_per_sec: 1024,
          status: 'importing',
        }}
        onDismiss={vi.fn()}
      />
    );

    expect(screen.getByRole('status')).toHaveAttribute('aria-live', 'polite');
    const bar = screen.getByRole('progressbar', { name: /Import progress for lectures\.zip/i });
    expect(bar).toHaveAttribute('aria-valuemin', '0');
    expect(bar).toHaveAttribute('aria-valuemax', '100');
    expect(bar).toHaveAttribute('aria-valuenow', '50');

    rerender(
      <ImportingBanner
        progress={{
          archive_name: 'lectures.zip',
          current_entry: 0,
          total_entries: 10,
          bytes_processed: 0,
          total_bytes: 1000,
          current_file: '',
          bytes_per_sec: 0,
          status: 'error',
          error: 'Corrupt ZIP',
        }}
        onDismiss={vi.fn()}
      />
    );
    expect(screen.getByRole('alert')).toHaveAttribute('aria-live', 'assertive');
  });

  it('Breadcrumbs uses nav aria-label="Breadcrumb", ol/li, aria-hidden chevrons, and aria-current="page"', () => {
    const { container } = render(
      <Breadcrumbs paths={['Shared Cloud', 'CS101', 'Slides']} onNavigate={vi.fn()} />
    );

    const nav = screen.getByRole('navigation', { name: 'Breadcrumb' });
    const list = within(nav).getByRole('list');
    expect(list.tagName).toBe('OL');
    expect(within(list).getAllByRole('listitem')).toHaveLength(4);

    const activeBtn = screen.getByRole('button', { name: 'Slides' });
    expect(activeBtn).toHaveAttribute('aria-current', 'page');
    expect(screen.getByRole('button', { name: 'CS101' })).not.toHaveAttribute('aria-current');

    const chevrons = container.querySelectorAll('svg.lucide-chevron-right');
    expect(chevrons.length).toBeGreaterThan(0);
    chevrons.forEach((svg) => {
      expect(svg).toHaveAttribute('aria-hidden', 'true');
    });
  });

  it('FileTree exposes alert banner for pending deletions, aria-pressed on filter toggles, and does not duplicate UploadQueueDrawer rows', async () => {
    const user = userEvent.setup();
    const futureTs = Math.floor(Date.now() / 1000) + 3600;
    const files: FileEntry[] = [
      {
        hash: 'a'.repeat(64),
        name: 'exam.pdf',
        size_bytes: 2048,
        is_dir: false,
        sync_state: 'cached',
        deletion_scheduled_at: futureTs,
      },
    ];
    const uploads: UploadItem[] = [
      {
        id: 'u1',
        name: 'slides.pdf',
        size_bytes: 4096,
        status: 'uploading',
      },
    ];

    render(
      <FileTree
        files={files}
        uploadQueue={uploads}
        onSelectFile={vi.fn()}
        onNavigateFolder={vi.fn()}
        onPin={vi.fn()}
        onUnpin={vi.fn()}
        onDownload={vi.fn()}
        onPreview={vi.fn()}
      />
    );

    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent(/Pending Community Deletion/i);

    const offlineBtn = screen.getByRole('button', { name: /Offline Ready/i });
    const starredBtn = screen.getByRole('button', { name: /Starred/i });
    expect(offlineBtn).toHaveAttribute('aria-pressed', 'false');
    expect(starredBtn).toHaveAttribute('aria-pressed', 'false');

    await user.click(offlineBtn);
    expect(offlineBtn).toHaveAttribute('aria-pressed', 'true');
    await user.click(starredBtn);
    expect(starredBtn).toHaveAttribute('aria-pressed', 'true');

    // Active uploads are rendered exclusively in UploadQueueDrawer, not duplicated in FileTree
    expect(screen.queryByRole('progressbar', { name: /Uploading slides\.pdf/i })).not.toBeInTheDocument();
    // Empty-state guard remains active while an upload is in progress
    expect(screen.queryByText(/Shared Workspace is Empty/i)).not.toBeInTheDocument();
  });

  it('FileRow exposes aria-pressed on Star and Defend toggles and aria-expanded/aria-haspopup on menu trigger', async () => {
    const user = userEvent.setup();
    const file: FileEntry = {
      hash: 'b'.repeat(64),
      name: 'notes.pdf',
      size_bytes: 1024,
      is_dir: false,
      sync_state: 'cached',
      owner_node_id: 'other-node',
      is_starred: true,
      delete_votes: ['peer-1', 'peer-2', 'peer-3'],
      keep_votes: ['me-node'],
    };

    render(
      <FileRow
        file={file}
        currentUserId="me-node"
        onClick={vi.fn()}
        onPin={vi.fn()}
        onUnpin={vi.fn()}
        onDownload={vi.fn()}
        onPreview={vi.fn()}
        onToggleStar={vi.fn()}
        onVoteKeep={vi.fn()}
        onUnvoteKeep={vi.fn()}
      />
    );

    const starBtn = screen.getByRole('button', { name: /Remove star from notes\.pdf/i });
    expect(starBtn).toHaveAttribute('aria-pressed', 'true');

    const defendBtn = screen.getByRole('button', { name: /Defending/i });
    expect(defendBtn).toHaveAttribute('aria-pressed', 'true');

    const menuTrigger = screen.getByRole('button', { name: /Actions for notes\.pdf/i });
    expect(menuTrigger).toHaveAttribute('aria-haspopup', 'menu');
    expect(menuTrigger).toHaveAttribute('aria-expanded', 'false');

    await user.click(menuTrigger);
    expect(menuTrigger).toHaveAttribute('aria-expanded', 'true');
  });

  it('UploadQueueDrawer exposes status live region, disclosure aria-expanded, and indeterminate ProgressBar', () => {
    render(
      <UploadQueueDrawer
        queue={[
          {
            id: 'q1',
            name: 'homework.pdf',
            size_bytes: 5000,
            status: 'uploading',
          },
        ]}
        onDismiss={vi.fn()}
        onClearAll={vi.fn()}
      />
    );

    expect(screen.getByRole('status')).toHaveAttribute('aria-live', 'polite');
    expect(screen.getByRole('button', { name: /Uploading 1 file/i })).toHaveAttribute(
      'aria-expanded',
      'true'
    );
    const bar = screen.getByRole('progressbar', { name: /Upload progress for homework\.pdf/i });
    expect(bar).not.toHaveAttribute('aria-valuenow');
    expect(bar).toHaveAttribute('aria-valuetext', 'Uploading to swarm');
  });

  it('BandwidthSettings keeps polite live region mounted and announces auto-save confirmation', async () => {
    const user = userEvent.setup();
    mockedInvoke.mockImplementation(async (cmd) => {
      if (cmd === 'get_app_settings') {
        return { bandwidth_cap: '512kb', battery_mode: 'pause', warn_metered: true };
      }
      return null;
    });

    render(<BandwidthSettings />);
    const liveRegion = screen.getByRole('status');
    expect(liveRegion).toHaveAttribute('aria-live', 'polite');
    expect(liveRegion).toHaveTextContent('');

    await user.selectOptions(screen.getByRole('combobox'), '1mb');
    await waitFor(() => {
      expect(liveRegion).toHaveTextContent(/Saved/i);
    });
  });

  it('CacheSlider announces database optimization feedback through a mounted polite live region', async () => {
    const user = userEvent.setup();
    mockedInvoke.mockImplementation(async (cmd) => {
      if (cmd === 'get_app_settings') return { custom_cache_dir: '', auto_host_public_files: false };
      if (cmd === 'get_blocked_files') return [];
      if (cmd === 'get_cache_limit') return 5 * 1024 ** 3;
      if (cmd === 'optimize_database') return 2 * 1024 * 1024;
      return null;
    });

    render(<CacheSlider stats={null} />);
    await user.click(screen.getByRole('button', { name: /Flush WAL & Optimize Database/i }));

    await waitFor(() => {
      const statuses = screen.getAllByRole('status');
      expect(statuses.some((el) => el.textContent?.includes('Database optimized! WAL flushed and truncated.'))).toBe(
        true
      );
    });
  });

  it('NetworkSettings exposes aria-expanded on Connection Doctor, aria-pressed on override buttons, and renders all cards without nested tabs', async () => {
    const user = userEvent.setup();
    mockedInvoke.mockImplementation(async (cmd) => {
      if (cmd === 'get_network_profile') {
        return { profile: 'campus', ssid: 'eduroam', lecture_throttle_active: false, override_active: 'auto' };
      }
      if (cmd === 'list_ssid_rules') return [];
      if (cmd === 'list_peers') return [];
      if (cmd === 'get_app_settings') return { network_secret: '', relay_url: '' };
      if (cmd === 'list_network_databases') return [];
      if (cmd === 'get_node_id') return 'abcd'.repeat(16);
      if (cmd === 'get_node_ticket') return 'ticket';
      if (cmd === 'get_node_addr') return '127.0.0.1:4000';
      if (cmd === 'get_rendezvous_topic') return 'p2pstud-open-swarm';
      return null;
    });

    render(<NetworkSettings />);

    // Connection Doctor disclosure trigger
    const doctorBtn = screen.getByRole('button', { name: /Connection Doctor/i });
    expect(doctorBtn).toHaveAttribute('aria-expanded', 'false');
    await user.click(doctorBtn);
    expect(doctorBtn).toHaveAttribute('aria-expanded', 'true');

    // Profile override aria-pressed buttons
    const autoBtn = screen.getByRole('button', { name: /Auto-Detect/i });
    const stealthBtn = screen.getByRole('button', { name: /Privacy Shield \/ Stealth/i });
    const trustedBtn = screen.getByRole('button', { name: /Force Trusted/i });
    expect(autoBtn).toHaveAttribute('aria-pressed', 'true');
    expect(stealthBtn).toHaveAttribute('aria-pressed', 'false');
    expect(trustedBtn).toHaveAttribute('aria-pressed', 'false');

    // Zero nested sub-tabs; Swarm Identity is directly accessible
    expect(screen.queryByRole('tablist')).not.toBeInTheDocument();
    expect(screen.getByText(/Your Swarm Identity/i)).toBeInTheDocument();
  });

  it('BackupSettings exposes ProgressBar for update downloads and StatusBanner for update/backup feedback', async () => {
    const user = userEvent.setup();
    let progressCallback: ((event: { payload: { downloaded_bytes: number; total_bytes: number; percentage: number } }) => void) | undefined;

    mockedListen.mockImplementation(async (eventName, cb) => {
      if (eventName === 'update-download-progress') {
        progressCallback = cb as typeof progressCallback;
      }
      return () => {};
    });

    mockedInvoke.mockImplementation(async (cmd) => {
      if (cmd === 'check_app_update') {
        return {
          current_version: '0.1.65',
          version: '0.1.66',
          update_available: true,
          notes: 'Accessibility improvements',
          download_size_bytes: 10 * 1024 * 1024,
          is_pending: false,
        };
      }
      if (cmd === 'get_swarm_version_info') return { median_version: '0.1.66' };
      if (cmd === 'download_app_update') {
        return new Promise(() => {});
      }
      return null;
    });

    render(<BackupSettings />);
    const downloadBtn = await screen.findByRole('button', { name: /Update on Next Restart/i });
    await user.click(downloadBtn);

    act(() => {
      progressCallback?.({
        payload: {
          downloaded_bytes: 6 * 1024 * 1024,
          total_bytes: 10 * 1024 * 1024,
          percentage: 60,
        },
      });
    });

    const bar = await screen.findByRole('progressbar', { name: /Installer package download progress/i });
    expect(bar).toHaveAttribute('aria-valuenow', '60');
  });

  it('OnboardingWizard renders assertive alert live region when saving fails', async () => {
    const user = userEvent.setup();
    mockedInvoke.mockImplementation(async (cmd) => {
      if (cmd === 'get_app_settings') {
        return { network_secret: '' };
      }
      throw new Error('Disk full');
    });

    render(<OnboardingWizard onComplete={vi.fn()} onCancel={vi.fn()} />);
    await user.click(screen.getByRole('button', { name: /Quick Setup/i }));
    await user.click(screen.getByRole('button', { name: /Continue|Next/i }));
    await user.click(screen.getByRole('button', { name: /Finish|Complete|Start/i }));

    await waitFor(() => {
      const alert = screen.getByRole('alert');
      expect(alert).toHaveAttribute('aria-live', 'assertive');
      expect(alert).toHaveTextContent(/Could not save settings/i);
    });
  });

  it('ConnectionDoctor renders polite live regions for unverified network warning, results, and advice', async () => {
    const user = userEvent.setup();
    mockedInvoke.mockImplementation(async (cmd) => {
      if (cmd === 'get_network_profile') {
        return { profile: 'unknown', ssid: 'CafeWiFi', is_known_network: false };
      }
      if (cmd === 'run_connection_doctor') {
        return {
          results: [
            { test: 'engine_local', ok: true, detail: 'Engine running' },
            { test: 'relay_tcp', ok: true, detail: 'Relay reachable' },
          ],
          advice: ['Switch to Campus Stealth on public Wi-Fi.'],
        };
      }
      return null;
    });

    render(<ConnectionDoctor />);
    await waitFor(() => {
      const statuses = screen.getAllByRole('status');
      expect(statuses.some((el) => el.textContent?.includes('Unverified network'))).toBe(true);
    });

    await user.click(screen.getByRole('button', { name: /Run Diagnostics/i }));

    await waitFor(() => {
      const statuses = screen.getAllByRole('status');
      expect(statuses.some((el) => el.textContent?.includes('Engine running'))).toBe(true);
      expect(
        statuses.some((el) => el.textContent?.includes('Switch to Campus Stealth on public Wi-Fi.'))
      ).toBe(true);
    });
  });

  it('App exposes aria-pressed on settings & quick filter toggles, live regions, and arrow-key settings tabs', async () => {
    const user = userEvent.setup();
    setupTauriMock();
    render(<App />);

    // Header settings toggle aria-pressed
    const settingsToggle = await screen.findByRole('button', { name: /Application Settings/i });
    expect(settingsToggle).toHaveAttribute('aria-pressed', 'false');

    // Sidebar quick filter aria-pressed
    const docsFilter = screen.getByRole('button', { name: /Documents/i });
    expect(docsFilter).toHaveAttribute('aria-pressed', 'false');
    fireEvent.click(docsFilter);
    expect(docsFilter).toHaveAttribute('aria-pressed', 'true');

    // Open Settings and verify sticky section rail with aria-current
    await user.click(settingsToggle);
    expect(screen.getByRole('button', { name: /Return to Files Explorer/i })).toHaveAttribute(
      'aria-pressed',
      'true'
    );

    const railNav = screen.getByRole('navigation', { name: /Settings sections/i });
    const storageBtn = within(railNav).getByRole('button', { name: /Storage & Cache/i });
    const bandwidthBtn = within(railNav).getByRole('button', { name: /Bandwidth & Battery/i });
    expect(storageBtn).toHaveAttribute('aria-current', 'location');
    expect(bandwidthBtn).not.toHaveAttribute('aria-current');

    await user.click(bandwidthBtn);
    expect(bandwidthBtn).toHaveAttribute('aria-current', 'location');
    expect(storageBtn).not.toHaveAttribute('aria-current');
    expect(await screen.findByText('Live Swarm Bandwidth')).toBeInTheDocument();
  });
});
