import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { setupTauriMock, type MockBlobRecord } from './test-utils/tauriMock';
import { createTauriIpcHarness } from './helpers/tauriIpcHarness';
import type { NetworkDatabaseInfo, StorageStats } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import App from '../App';
import { Breadcrumbs } from '../components/Explorer/Breadcrumbs';
import { TelemetryBar } from '../components/Footer/TelemetryBar';
import { SettingsWorkbench } from '../components/Settings/SettingsWorkbench';

const SAMPLE_WORKSPACES: NetworkDatabaseInfo[] = [
  {
    network_secret: 'cs-301-study-group',
    display_name: 'cs-301-study-group',
    db_file: 'p2pstud_cs301.db',
    file_count: 14,
    seedable_file_count: 10,
    is_active: true,
  },
  {
    network_secret: '',
    display_name: 'Default Network (Open Swarm)',
    db_file: 'p2pstud.db',
    file_count: 8,
    seedable_file_count: 5,
    is_active: false,
  },
  {
    network_secret: 'lab-project-2026',
    display_name: 'lab-project-2026',
    db_file: 'p2pstud_lab2026.db',
    file_count: 5,
    seedable_file_count: 3,
    is_active: false,
  },
];

const NESTED_FILES: MockBlobRecord[] = [
  {
    hash: 'b1'.repeat(32),
    name: 'Week1/lecture1.pdf',
    size_bytes: 2048,
    last_accessed_at: 1700000001,
    is_pinned: false,
    owner_node_id: null,
    is_cached: true,
  },
];

describe('Live Sidebar Workspace Switcher & Unified Workspaces Settings', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('lists all workspaces from list_network_databases with badges and file counts, and updates breadcrumbs and TelemetryBar', async () => {
    setupTauriMock({
      handlers: {
        list_network_databases: () => SAMPLE_WORKSPACES,
      },
    });

    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('cs-301-study-group')).toBeInTheDocument();
    });

    expect(within(nav).getByText('Default Network (Open Swarm)')).toBeInTheDocument();
    expect(within(nav).getByText('lab-project-2026')).toBeInTheDocument();
    expect(within(nav).getByText('14 files')).toBeInTheDocument();
    expect(within(nav).getByText('8 files')).toBeInTheDocument();
    expect(within(nav).getByText('5 files')).toBeInTheDocument();
    expect(within(nav).getAllByText('Private')).toHaveLength(2);
    expect(within(nav).getByText('Public')).toBeInTheDocument();

    // Active breadcrumb shows active workspace name + Private badge
    const breadcrumbNav = screen.getByRole('navigation', { name: 'Breadcrumb' });
    expect(within(breadcrumbNav).getByText('cs-301-study-group')).toBeInTheDocument();
    expect(within(breadcrumbNav).getByText('Private')).toBeInTheDocument();

    // TelemetryBar shows active workspace pill
    expect(
      screen.getByRole('button', { name: /Workspace: cs-301-study-group \(Private\)/i })
    ).toBeInTheDocument();
  });

  it('switches workspace on sidebar click, prevents duplicate concurrent clicks, and resets stale explorer state on network-database-switched', async () => {
    let activeSecret = 'cs-301-study-group';
    let resolveSwitch: (() => void) | undefined;
    const switchCalls: Array<Record<string, unknown> | undefined> = [];

    const mock = setupTauriMock({
      files: NESTED_FILES,
      folders: ['Week1'],
      handlers: {
        list_network_databases: () =>
          SAMPLE_WORKSPACES.map((w) => ({
            ...w,
            is_active: w.network_secret === activeSecret,
          })),
        switch_network_database: (args) => {
          switchCalls.push(args);
          return new Promise<void>((resolve) => {
            resolveSwitch = () => {
              activeSecret = String(args?.secret ?? '');
              resolve();
            };
          });
        },
      },
    });

    render(<App />);

    // Wait for workspace list and folder to load
    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('cs-301-study-group')).toBeInTheDocument();
    });

    // Navigate into nested folder, type search text, activate a quick filter
    const folderRow = await screen.findByText('Week1');
    fireEvent.click(folderRow);
    await waitFor(() => {
      const breadcrumbNav = screen.getByRole('navigation', { name: 'Breadcrumb' });
      expect(within(breadcrumbNav).getByText('Week1')).toBeInTheDocument();
    });

    const searchInput = screen.getByPlaceholderText(/Search workspace files/i) as HTMLInputElement;
    fireEvent.change(searchInput, { target: { value: 'lecture' } });
    expect(searchInput.value).toBe('lecture');

    fireEvent.click(screen.getByRole('button', { name: /^Documents$/i }));
    expect(screen.getByText(/Active filter:/i)).toBeInTheDocument();

    // Click inactive workspace (Default Network) twice rapidly while in-flight
    const defaultWsBtn = within(nav).getByRole('button', {
      name: /Default Network \(Open Swarm\)/i,
    });
    fireEvent.click(defaultWsBtn);
    fireEvent.click(defaultWsBtn);

    // Duplicate click guard ensures only one IPC invocation and shows pending state
    expect(switchCalls).toHaveLength(1);
    expect(switchCalls[0]).toEqual({ secret: '' });
    expect(within(nav).getByText('Switching...')).toBeInTheDocument();

    // Resolve the switch and emit network-database-switched
    if (resolveSwitch) {
      (resolveSwitch as () => void)();
    }
    await mock.emitEvent('network-database-switched', null);

    // Explorer state is completely reset and new workspace is active
    await waitFor(() => {
      expect(searchInput.value).toBe('');
      expect(screen.queryByText(/Active filter:/i)).not.toBeInTheDocument();
      const breadcrumbNav = screen.getByRole('navigation', { name: 'Breadcrumb' });
      expect(within(breadcrumbNav).getByText('Default Network (Open Swarm)')).toBeInTheDocument();
      expect(within(breadcrumbNav).getByText('Public')).toBeInTheDocument();
      expect(within(breadcrumbNav).queryByText('Week1')).not.toBeInTheDocument();
      expect(
        screen.getByRole('button', {
          name: /Workspace: Default Network \(Open Swarm\) \(Public\)/i,
        })
      ).toBeInTheDocument();
      expect(
        screen.getByText(/Switched workspace to Default Network \(Open Swarm\) \(Public\)/i)
      ).toBeInTheDocument();
    });
  });

  it('opens Settings to workspaces when clicking + Join in sidebar or the TelemetryBar workspace pill', async () => {
    const user = userEvent.setup();
    const scrollSpy = vi.fn();
    Element.prototype.scrollIntoView = scrollSpy;

    setupTauriMock({
      handlers: {
        list_network_databases: () => SAMPLE_WORKSPACES,
      },
    });

    render(<App />);

    const joinBtn = await screen.findByRole('button', { name: /Join or create workspace/i });
    await user.click(joinBtn);

    await waitFor(() => {
      expect(screen.getByText('Application Settings')).toBeInTheDocument();
    });

    // Return to explorer and test TelemetryBar pill
    await user.click(screen.getByRole('button', { name: /Back to Files/i }));
    const pill = await screen.findByRole('button', {
      name: /Workspace: cs-301-study-group \(Private\)/i,
    });
    await user.click(pill);

    await waitFor(() => {
      expect(screen.getByText('Application Settings')).toBeInTheDocument();
    });
  });

  it('unifies NetworkSecretCard above WorkspacesCard in workspaces section, removes network-secret from network-peers, and focuses passphrase form from empty state', async () => {
    const user = userEvent.setup();
    const harness = createTauriIpcHarness({
      databases: [],
      settings: {
        network_secret: '',
        relay_url: 'https://euc1-1.relay.n0.iroh.link/',
      },
    });
    harness.bind(vi.mocked(invoke), vi.mocked(listen));
    const baseImpl = vi.mocked(invoke).getMockImplementation();
    vi.mocked(invoke).mockImplementation((async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'is_autostart_enabled') return false;
      if (cmd === 'get_cache_directory') return '/tmp/p2pstud-cache';
      if (cmd === 'list_blocked_files_detailed') return [];
      if (cmd === 'get_setting') return 'false';
      return baseImpl ? baseImpl(cmd, args) : undefined;
    }) as typeof invoke);

    const stats: StorageStats = {
      used_bytes: 0,
      quota_bytes: 5_368_709_120,
      pinned_bytes: 0,
      peer_count: 0,
      full_mirror: false,
      upload_bytes_per_sec: 0,
      download_bytes_per_sec: 0,
    };

    const { container } = render(
      <SettingsWorkbench
        stats={stats}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
        targetSection="workspaces"
      />
    );

    const networkPeersSection = container.querySelector('section#network-peers') as HTMLElement;
    const workspacesSection = container.querySelector('section#workspaces') as HTMLElement;

    expect(networkPeersSection).toBeTruthy();
    expect(workspacesSection).toBeTruthy();

    // network-peers must no longer contain NetworkSecretCard
    expect(
      within(networkPeersSection).queryByText(/P2P Network Passphrase \/ Swarm Secret/i)
    ).not.toBeInTheDocument();

    // workspaces must contain both NetworkSecretCard and WorkspacesCard, with NetworkSecretCard first
    const secretHeading = within(workspacesSection).getByText(
      /P2P Network Passphrase \/ Swarm Secret/i
    );
    const managerHeading = within(workspacesSection).getByText(/Network Databases & Workspaces/i);
    expect(
      secretHeading.compareDocumentPosition(managerHeading) & Node.DOCUMENT_POSITION_FOLLOWING
    ).toBeTruthy();

    // Empty state button focuses the passphrase input
    const joinBtn = within(workspacesSection).getByRole('button', {
      name: /Join or Create Workspace/i,
    });
    await user.click(joinBtn);

    const secretInput = within(workspacesSection).getByPlaceholderText(
      /Enter secret passphrase/i
    );
    expect(secretInput).toHaveFocus();
  });

  it('renders Breadcrumbs Public/Private badge and TelemetryBar workspace badge cleanly in isolation', () => {
    const onNavigate = vi.fn();
    render(
      <Breadcrumbs
        paths={['cs-301-study-group', 'Lectures']}
        onNavigate={onNavigate}
        workspaceMode="private"
      />
    );
    expect(screen.getByText('cs-301-study-group')).toBeInTheDocument();
    expect(screen.getByText('Private')).toBeInTheDocument();

    const onOpenWorkspaces = vi.fn();
    render(
      <TelemetryBar
        stats={{
          used_bytes: 0,
          quota_bytes: 5_368_709_120,
          pinned_bytes: 0,
          peer_count: 1,
          full_mirror: false,
          upload_bytes_per_sec: 0,
          download_bytes_per_sec: 0,
        }}
        activeWorkspace={SAMPLE_WORKSPACES[0]}
        onOpenWorkspacesSettings={onOpenWorkspaces}
      />
    );

    const wsPill = screen.getByRole('button', {
      name: /Workspace: cs-301-study-group \(Private\)/i,
    });
    fireEvent.click(wsPill);
    expect(onOpenWorkspaces).toHaveBeenCalledTimes(1);
  });

  it('blocks workspace switching when a ZIP import is actively in progress', async () => {
    const switchCalls: Array<Record<string, unknown> | undefined> = [];
    const mock = setupTauriMock({
      handlers: {
        list_network_databases: () => SAMPLE_WORKSPACES,
        switch_network_database: (args) => {
          switchCalls.push(args);
        },
      },
    });

    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('cs-301-study-group')).toBeInTheDocument();
    });

    // Simulate active import in progress
    await mock.emitEvent('import-progress', {
      archive_name: 'notes.zip',
      current_entry: 1,
      total_entries: 10,
      bytes_processed: 1024,
      total_bytes: 10240,
      current_file: 'notes/ch1.pdf',
      bytes_per_sec: 1024,
      status: 'importing',
    });

    const inactiveBtn = within(nav).getByRole('button', { name: /lab-project-2026/i });
    fireEvent.click(inactiveBtn);

    expect(switchCalls).toHaveLength(0);
    expect(
      await screen.findByText(/Cannot switch workspaces while an upload or import is in progress/i)
    ).toBeInTheDocument();
  });

  it('toggles simultaneous background sync on inactive workspaces from the sidebar', async () => {
    const user = userEvent.setup();
    let workspaceState = SAMPLE_WORKSPACES.map((w) => ({
      ...w,
      sync_enabled: w.is_active,
    }));
    const syncCalls: Array<Record<string, unknown> | undefined> = [];

    setupTauriMock({
      handlers: {
        list_network_databases: () => workspaceState,
        set_workspace_sync_enabled: (args) => {
          syncCalls.push(args);
          const secret = String(args?.secret ?? '');
          const enabled = Boolean(args?.enabled);
          workspaceState = workspaceState.map((w) =>
            w.network_secret === secret ? { ...w, sync_enabled: enabled } : w
          );
          return workspaceState;
        },
      },
    });

    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('lab-project-2026')).toBeInTheDocument();
    });

    // Initially only 1 workspace is syncing so the multi-sync pill is hidden
    expect(within(nav).queryByText(/syncing/i)).not.toBeInTheDocument();

    const syncToggle = within(nav).getByRole('switch', {
      name: /Enable background sync for lab-project-2026/i,
    });
    expect(syncToggle).toHaveAttribute('aria-checked', 'false');

    await user.click(syncToggle);

    expect(syncCalls).toEqual([{ secret: 'lab-project-2026', enabled: true }]);
    await waitFor(() => {
      expect(within(nav).getByText('2 syncing')).toBeInTheDocument();
      expect(
        within(nav).getByRole('switch', {
          name: /Pause background sync for lab-project-2026/i,
        })
      ).toHaveAttribute('aria-checked', 'true');
    });
    expect(
      screen.getByText(/Background sync enabled for lab-project-2026/i)
    ).toBeInTheDocument();

    // Pause background sync again
    await user.click(
      within(nav).getByRole('switch', {
        name: /Pause background sync for lab-project-2026/i,
      })
    );
    expect(syncCalls).toEqual([
      { secret: 'lab-project-2026', enabled: true },
      { secret: 'lab-project-2026', enabled: false },
    ]);
    await waitFor(() => {
      expect(within(nav).queryByText('2 syncing')).not.toBeInTheDocument();
    });
  });

  it('toggles background sync for inactive workspaces in Settings WorkspacesCard', async () => {
    const user = userEvent.setup();
    const harness = createTauriIpcHarness({
      databases: SAMPLE_WORKSPACES.map((w) => ({
        ...w,
        sync_enabled: w.is_active,
      })),
      settings: {
        network_secret: 'cs-301-study-group',
        relay_url: 'https://euc1-1.relay.n0.iroh.link/',
      },
    });
    harness.bind(vi.mocked(invoke), vi.mocked(listen));
    const baseImpl = vi.mocked(invoke).getMockImplementation();
    vi.mocked(invoke).mockImplementation((async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'is_autostart_enabled') return false;
      if (cmd === 'get_cache_directory') return '/tmp/p2pstud-cache';
      if (cmd === 'list_blocked_files_detailed') return [];
      if (cmd === 'get_setting') return 'false';
      return baseImpl ? baseImpl(cmd, args) : undefined;
    }) as typeof invoke);

    const stats: StorageStats = {
      used_bytes: 0,
      quota_bytes: 5_368_709_120,
      pinned_bytes: 0,
      peer_count: 1,
      full_mirror: false,
      upload_bytes_per_sec: 0,
      download_bytes_per_sec: 0,
    };

    const { container } = render(
      <SettingsWorkbench
        stats={stats}
        onBackToFiles={vi.fn()}
        onRerunOnboarding={vi.fn()}
        targetSection="workspaces"
      />
    );

    const workspacesSection = container.querySelector('section#workspaces') as HTMLElement;
    await waitFor(() => {
      expect(within(workspacesSection).getByText('lab-project-2026')).toBeInTheDocument();
    });

    const switches = within(workspacesSection).getAllByRole('switch');
    expect(switches).toHaveLength(2); // 2 inactive workspaces
    expect(switches[1]).toHaveTextContent('Background Sync: Off');

    await user.click(switches[1]);

    await waitFor(() => {
      expect(within(workspacesSection).getByText('SYNCING')).toBeInTheDocument();
      expect(switches[1]).toHaveTextContent('Background Sync: On');
      expect(switches[1]).toHaveAttribute('aria-checked', 'true');
    });

    expect(harness.getCalls('set_workspace_sync_enabled')).toEqual([
      {
        command: 'set_workspace_sync_enabled',
        args: { secret: 'lab-project-2026', enabled: true },
      },
    ]);
  });
});
