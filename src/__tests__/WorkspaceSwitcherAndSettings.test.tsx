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
    display_name: 'Private Workspace #cs301',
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
    display_name: 'Private Workspace #lab26',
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
      expect(within(nav).getByText('Private Workspace #cs301')).toBeInTheDocument();
    });

    expect(within(nav).getByText('Default Network (Open Swarm)')).toBeInTheDocument();
    expect(within(nav).getByText('Private Workspace #lab26')).toBeInTheDocument();
    expect(within(nav).getByText('14 files')).toBeInTheDocument();
    expect(within(nav).getByText('8 files')).toBeInTheDocument();
    expect(within(nav).getByText('5 files')).toBeInTheDocument();
    expect(within(nav).getAllByText('Private')).toHaveLength(2);
    expect(within(nav).getByText('Public')).toBeInTheDocument();

    // Active breadcrumb shows active workspace name + Private badge
    const breadcrumbNav = screen.getByRole('navigation', { name: 'Breadcrumb' });
    expect(within(breadcrumbNav).getByText('Private Workspace #cs301')).toBeInTheDocument();
    expect(within(breadcrumbNav).getByText('Private')).toBeInTheDocument();

    // TelemetryBar shows active workspace pill
    expect(
      screen.getByRole('button', { name: /Workspace: Private Workspace #cs301 \(Private\)/i })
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
      expect(within(nav).getByText('Private Workspace #cs301')).toBeInTheDocument();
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
      name: /Workspace: Private Workspace #cs301 \(Private\)/i,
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
        paths={['Private Workspace #cs301', 'Lectures']}
        onNavigate={onNavigate}
        workspaceMode="private"
      />
    );
    expect(screen.getByText('Private Workspace #cs301')).toBeInTheDocument();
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
      name: /Workspace: Private Workspace #cs301 \(Private\)/i,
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
      expect(within(nav).getByText('Private Workspace #cs301')).toBeInTheDocument();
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

    const inactiveBtn = within(nav).getByRole('button', { name: /Private Workspace #lab26/i });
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
      expect(within(nav).getByText('Private Workspace #lab26')).toBeInTheDocument();
    });

    // Initially only 1 workspace is syncing so the multi-sync pill is hidden
    expect(within(nav).queryByText(/syncing/i)).not.toBeInTheDocument();

    const syncToggle = within(nav).getByRole('switch', {
      name: /Enable background sync for Private Workspace #lab26/i,
    });
    expect(syncToggle).toHaveAttribute('aria-checked', 'false');

    await user.click(syncToggle);

    expect(syncCalls).toEqual([{ secret: 'lab-project-2026', enabled: true }]);
    await waitFor(() => {
      expect(within(nav).getByText('2 syncing')).toBeInTheDocument();
      expect(
        within(nav).getByRole('switch', {
          name: /Pause background sync for Private Workspace #lab26/i,
        })
      ).toHaveAttribute('aria-checked', 'true');
    });
    expect(
      screen.getByText(/Background sync enabled for Private Workspace #lab26/i)
    ).toBeInTheDocument();

    // Pause background sync again
    await user.click(
      within(nav).getByRole('switch', {
        name: /Pause background sync for Private Workspace #lab26/i,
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
      expect(within(workspacesSection).getByText('Private Workspace #lab26')).toBeInTheDocument();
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

  it('blocks workspace switching during both preparing and uploading stages (F-01)', async () => {
    let resolveArrayBuffer!: (buf: ArrayBuffer) => void;
    let resolveUpload!: (hash: string) => void;
    const switchCalls: Array<Record<string, unknown> | undefined> = [];

    setupTauriMock({
      handlers: {
        list_network_databases: () => SAMPLE_WORKSPACES,
        switch_network_database: (args) => {
          switchCalls.push(args);
        },
        upload_file_bytes: () =>
          new Promise<string>((resolve) => {
            resolveUpload = resolve;
          }),
      },
    });

    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('Private Workspace #cs301')).toBeInTheDocument();
    });

    // Drop a file whose arrayBuffer() stays pending so the upload stays in 'preparing'
    const dropTarget = screen.getByText(/Private Workspace #cs301 is Empty/i);
    const file = new File(['hello'], 'notes.md', { type: 'text/markdown' });
    Object.defineProperty(file, 'arrayBuffer', {
      value: () =>
        new Promise<ArrayBuffer>((resolve) => {
          resolveArrayBuffer = resolve;
        }),
    });
    fireEvent.drop(dropTarget, { dataTransfer: { files: [file] } });

    expect(await screen.findByText('Preparing file')).toBeInTheDocument();

    // Attempt switch during 'preparing' -> blocked!
    const targetWsBtn = within(nav).getByRole('button', { name: /Private Workspace #lab26/i });
    fireEvent.click(targetWsBtn);
    expect(switchCalls).toHaveLength(0);
    expect(
      await screen.findByText(/Cannot switch workspaces while an upload or import is in progress/i)
    ).toBeInTheDocument();

    // Resolve arrayBuffer -> transitions to 'uploading'
    resolveArrayBuffer(new TextEncoder().encode('hello').buffer);
    expect(await screen.findByText('Uploading to swarm')).toBeInTheDocument();

    // Attempt switch during 'uploading' -> still blocked!
    fireEvent.click(targetWsBtn);
    expect(switchCalls).toHaveLength(0);

    // Finish upload -> switching is now permitted
    resolveUpload('hash-ok');
    expect(await screen.findByText('Uploaded')).toBeInTheDocument();
  });

  it('clears failed upload queue, closes ZipImportModal, and refreshes SoleSeedBanner on workspace switch (F-02)', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    let activeSecret = 'cs-301-study-group';
    let soleSeedCalls = 0;

    const mock = setupTauriMock({
      handlers: {
        list_network_databases: () =>
          SAMPLE_WORKSPACES.map((w) => ({
            ...w,
            is_active: w.network_secret === activeSecret,
          })),
        upload_file_bytes: () => Promise.reject(new Error('Quota exceeded')),
        get_sole_seed_files: () => {
          soleSeedCalls += 1;
          return [];
        },
      },
    });

    render(<App />);
    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('Private Workspace #cs301')).toBeInTheDocument();
    });

    // Trigger a failed upload so a failed item sits in UploadQueueDrawer
    const dropTarget = screen.getByText(/Private Workspace #cs301 is Empty/i);
    const file = new File(['secret-notes'], 'private-exam.pdf', { type: 'application/pdf' });
    Object.defineProperty(file, 'arrayBuffer', {
      value: async () => new TextEncoder().encode('secret-notes').buffer,
    });
    fireEvent.drop(dropTarget, { dataTransfer: { files: [file] } });

    expect(await screen.findByText(/Quota exceeded/i)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Retry private-exam\.pdf/i })).toBeInTheDocument();

    const soleCallsBeforeSwitch = soleSeedCalls;

    // Emit network-database-switched to public workspace
    activeSecret = '';
    await mock.emitEvent('network-database-switched', null);

    await waitFor(() => {
      // Failed upload item must be cleared so it cannot be retried into the new workspace
      expect(screen.queryByRole('button', { name: /Retry private-exam\.pdf/i })).not.toBeInTheDocument();
      expect(soleSeedCalls).toBeGreaterThan(soleCallsBeforeSwitch);
    });
    errorSpy.mockRestore();
  });

  it('masks plaintext private passphrases across sidebar, breadcrumbs, and TelemetryBar when display_name === network_secret (F-03)', async () => {
    const leakyWorkspaces: NetworkDatabaseInfo[] = [
      {
        network_secret: 'my-raw-passphrase-2026',
        display_name: 'my-raw-passphrase-2026',
        db_file: 'p2pstud_leaky.db',
        file_count: 3,
        seedable_file_count: 2,
        is_active: true,
      },
      {
        network_secret: '',
        display_name: 'Default Open Network',
        db_file: 'p2pstud.db',
        file_count: 1,
        seedable_file_count: 1,
        is_active: false,
      },
    ];

    setupTauriMock({
      handlers: {
        list_network_databases: () => leakyWorkspaces,
      },
    });

    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('Private Workspace')).toBeInTheDocument();
    });

    // Plaintext secret must NEVER appear anywhere in the DOM or attributes
    expect(screen.queryByText(/my-raw-passphrase-2026/)).not.toBeInTheDocument();
    expect(document.body.innerHTML).not.toContain('my-raw-passphrase-2026');

    const breadcrumbNav = screen.getByRole('navigation', { name: 'Breadcrumb' });
    expect(within(breadcrumbNav).getByText('Private Workspace')).toBeInTheDocument();

    expect(
      screen.getByRole('button', { name: /Workspace: Private Workspace \(Private\)/i })
    ).toBeInTheDocument();
  });

  it('blocks Settings workspace switching and secret saving when hasActiveTransfer is true (F-04)', async () => {
    const user = userEvent.setup();

    const harness = createTauriIpcHarness({
      databases: SAMPLE_WORKSPACES,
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
        hasActiveTransfer={true}
      />
    );

    const workspacesSection = container.querySelector('section#workspaces') as HTMLElement;
    await waitFor(() => {
      expect(within(workspacesSection).getByText('Private Workspace #lab26')).toBeInTheDocument();
    });

    // Clicking Switch Network is blocked with clear inline guard banner
    const switchButtons = within(workspacesSection).getAllByRole('button', {
      name: /Switch Network/i,
    });
    await user.click(switchButtons[0]);
    expect(harness.getCalls('switch_network_database')).toHaveLength(0);
    await waitFor(() => {
      expect(
        within(workspacesSection).getAllByText(
          /Cannot switch workspaces while an upload or import is in progress/i
        ).length
      ).toBeGreaterThanOrEqual(1);
    });

    // Submitting Save Network Secret is also blocked
    await user.click(
      within(workspacesSection).getByRole('button', { name: /Save Network Secret/i })
    );
    expect(harness.getCalls('set_network_secret')).toHaveLength(0);
    await waitFor(() => {
      expect(
        within(workspacesSection).getAllByText(
          /Cannot switch workspaces or change network secret/i
        ).length
      ).toBeGreaterThanOrEqual(1);
    });
  });

  it('does not enable background sync on the previous workspace when switching to a background-synced workspace', async () => {
    const user = userEvent.setup();
    const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});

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
      expect(within(workspacesSection).getByText('Private Workspace #lab26')).toBeInTheDocument();
    });

    // Enable background sync on Private Workspace #lab26 (while cs-301-study-group is active)
    const switchesBefore = within(workspacesSection).getAllByRole('switch');
    await user.click(switchesBefore[1]);
    await waitFor(() => {
      expect(switchesBefore[1]).toHaveAttribute('aria-checked', 'true');
    });

    // Switch active workspace to Private Workspace #lab26
    const switchButtons = within(workspacesSection).getAllByRole('button', {
      name: /Switch Network/i,
    });
    await user.click(switchButtons[1]);

    // The workspace we just left (cs-301-study-group) must NOT have background sync enabled
    await waitFor(() => {
      const switchesAfter = within(workspacesSection).getAllByRole('switch');
      expect(switchesAfter).toHaveLength(2);
      expect(switchesAfter[0]).toHaveAttribute('aria-checked', 'false');
      expect(switchesAfter[0]).toHaveTextContent('Background Sync: Off');
      expect(switchesAfter[1]).toHaveAttribute('aria-checked', 'false');
      expect(switchesAfter[1]).toHaveTextContent('Background Sync: Off');
    });
    expect(within(workspacesSection).queryByText('SYNCING')).not.toBeInTheDocument();
    alertSpy.mockRestore();
  });

  it('assigns a name when joining a private workspace and renames/resets private workspaces in Settings', async () => {
    const user = userEvent.setup();
    const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});

    const harness = createTauriIpcHarness({
      databases: SAMPLE_WORKSPACES.map((w) => ({
        ...w,
        custom_name: null,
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
      expect(within(workspacesSection).getByText('Private Workspace #lab26')).toBeInTheDocument();
    });

    // Public open swarm must NOT have a Rename button
    expect(
      within(workspacesSection).queryByRole('button', {
        name: /Rename Default Network \(Open Swarm\)/i,
      })
    ).not.toBeInTheDocument();

    // Rename Private Workspace #lab26 inline
    await user.click(
      within(workspacesSection).getByRole('button', { name: /Rename Private Workspace #lab26/i })
    );
    const renameInput = within(workspacesSection).getByRole('textbox', { name: /^Workspace name$/i });

    // Reject matching passphrase with inline alert (AUDIT-57)
    fireEvent.change(renameInput, { target: { value: 'lab-project-2026' } });
    await user.click(within(workspacesSection).getByRole('button', { name: /^Save$/i }));
    expect(
      await within(workspacesSection).findByRole('alert')
    ).toHaveTextContent(/cannot match the secret passphrase/i);

    // Save a valid custom name
    fireEvent.change(renameInput, { target: { value: 'Physics Lab Team' } });
    await user.click(within(workspacesSection).getByRole('button', { name: /^Save$/i }));

    await waitFor(() => {
      expect(within(workspacesSection).getByText('Physics Lab Team')).toBeInTheDocument();
    });
    expect(harness.getCalls('set_workspace_name')).toContainEqual({
      command: 'set_workspace_name',
      args: { secret: 'lab-project-2026', name: 'Physics Lab Team' },
    });

    // Clear the custom name back to default
    await user.click(
      within(workspacesSection).getByRole('button', { name: /Rename Physics Lab Team/i })
    );
    const resetInput = within(workspacesSection).getByRole('textbox', { name: /^Workspace name$/i });
    fireEvent.change(resetInput, { target: { value: '' } });
    await user.click(within(workspacesSection).getByRole('button', { name: /^Save$/i }));
    await waitFor(() => {
      expect(within(workspacesSection).queryByText('Physics Lab Team')).not.toBeInTheDocument();
    });

    // Join a new private workspace with an assigned name via NetworkSecretCard
    const secretInput = within(workspacesSection).getByPlaceholderText(/Enter secret passphrase/i);
    fireEvent.change(secretInput, { target: { value: 'discrete-math-2026' } });
    const nameInput = within(workspacesSection).getByLabelText(/Workspace Name \(Optional\)/i);
    fireEvent.change(nameInput, { target: { value: 'Discrete Math' } });
    await user.click(within(workspacesSection).getByRole('button', { name: /Save Network Secret/i }));

    await waitFor(() => {
      expect(within(workspacesSection).getByText('Discrete Math')).toBeInTheDocument();
    });
    expect(harness.getCalls('set_network_secret')).toContainEqual({
      command: 'set_network_secret',
      args: { secret: 'discrete-math-2026', name: 'Discrete Math' },
    });
    alertSpy.mockRestore();
  });

  it('renames a private workspace inline from the sidebar and updates breadcrumbs and TelemetryBar', async () => {
    const user = userEvent.setup();
    let workspaceState: NetworkDatabaseInfo[] = SAMPLE_WORKSPACES.map((w) => ({
      ...w,
      custom_name: null,
      sync_enabled: w.is_active,
    }));
    const renameCalls: Array<Record<string, unknown> | undefined> = [];

    setupTauriMock({
      handlers: {
        list_network_databases: () => workspaceState,
        set_workspace_name: (args) => {
          renameCalls.push(args);
          const secret = String(args?.secret ?? '');
          const name = String(args?.name ?? '').trim();
          workspaceState = workspaceState.map((w) =>
            w.network_secret === secret
              ? {
                  ...w,
                  custom_name: name || null,
                  display_name: name || 'Private Workspace #cs301',
                }
              : w
          );
          return workspaceState;
        },
      },
    });

    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('Private Workspace #cs301')).toBeInTheDocument();
    });

    const renameButtons = within(nav).getAllByRole('button', { name: /^Rename workspace$/i });
    // Two private workspaces have rename buttons; public open swarm does not
    expect(renameButtons).toHaveLength(2);

    await user.click(renameButtons[0]);
    const input = within(nav).getByRole('textbox', { name: /Workspace name/i });
    await user.type(input, 'Algorithms CS301');
    await user.click(within(nav).getByRole('button', { name: /Save workspace name/i }));

    expect(renameCalls).toEqual([{ secret: 'cs-301-study-group', name: 'Algorithms CS301' }]);
    await waitFor(() => {
      expect(within(nav).getByText('Algorithms CS301')).toBeInTheDocument();
      const breadcrumbNav = screen.getByRole('navigation', { name: 'Breadcrumb' });
      expect(within(breadcrumbNav).getByText('Algorithms CS301')).toBeInTheDocument();
      expect(
        screen.getByRole('button', { name: /Workspace: Algorithms CS301 \(Private\)/i })
      ).toBeInTheDocument();
    });
  });

  function bindAppWithHarness(options: Parameters<typeof createTauriIpcHarness>[0]) {
    const harness = createTauriIpcHarness(options);
    harness.bind(vi.mocked(invoke), vi.mocked(listen));
    const baseImpl = vi.mocked(invoke).getMockImplementation();
    vi.mocked(invoke).mockImplementation((async (cmd: string, args?: Record<string, unknown>) => {
      switch (cmd) {
        case 'list_files':
          return [];
        case 'list_folders':
          return [];
        case 'get_storage_stats':
          return {
            used_bytes: 0,
            quota_bytes: 5_368_709_120,
            pinned_bytes: 0,
            peer_count: 0,
            full_mirror: false,
            upload_bytes_per_sec: 0,
            download_bytes_per_sec: 0,
          };
        case 'get_connection_status':
          return {
            status: 'connected',
            peer_count: 0,
            relay_url: 'https://euc1-1.relay.n0.iroh.link/',
          };
        case 'get_sole_seed_files':
          return [];
        case 'is_autostart_enabled':
          return false;
        case 'get_cache_directory':
          return '/tmp/p2pstud-cache';
        case 'list_blocked_files_detailed':
          return [];
        case 'get_setting':
          return args?.key === 'onboarding_complete' ? 'true' : null;
        default:
          return baseImpl ? baseImpl(cmd, args) : undefined;
      }
    }) as typeof invoke);
    return harness;
  }

  it('removes a deleted non-syncing workspace from the live sidebar via workspace-sync-updated and skips emit on error', async () => {
    const user = userEvent.setup();
    const confirmSpy = vi.spyOn(window, 'confirm').mockReturnValue(true);
    const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});
    Element.prototype.scrollIntoView = vi.fn();

    const harness = bindAppWithHarness({
      settings: { network_secret: '' },
      databases: [
        {
          network_secret: '',
          display_name: 'Default Network (Open Swarm)',
          db_file: 'p2pstud.db',
          file_count: 8,
          seedable_file_count: 5,
          is_active: true,
          sync_enabled: true,
        },
        {
          network_secret: 'lab-project-2026',
          display_name: 'Private Workspace #lab26',
          db_file: 'p2pstud_lab2026.db',
          file_count: 5,
          seedable_file_count: 3,
          is_active: false,
          sync_enabled: false,
        },
      ],
    });

    const syncEvents: number[] = [];
    await harness.listen('workspace-sync-updated', (e) => syncEvents.push(e.id));

    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('Private Workspace #lab26')).toBeInTheDocument();
    });

    // Open Settings -> Workspaces
    await user.click(screen.getByRole('button', { name: /Join or create workspace/i }));
    await waitFor(() => {
      expect(screen.getByText('Application Settings')).toBeInTheDocument();
    });

    // First simulate a failing delete: workspace-sync-updated must NOT be emitted
    harness.failNext('delete_network_database', 'Simulated delete failure');
    const labCard = screen
      .getAllByText('Private Workspace #lab26')
      .map((el) => el.closest('.rounded-xl'))
      .find(
        (el): el is HTMLElement =>
          el instanceof HTMLElement && Boolean(within(el).queryByRole('button', { name: /Delete/i }))
      )!;
    await user.click(within(labCard).getByRole('button', { name: /Delete/i }));
    const errDlg = await screen.findByRole('alertdialog', { name: /Delete Workspace Database/i });
    await user.click(within(errDlg).getByRole('button', { name: /^Delete Database$/i }));

    await waitFor(() => {
      expect(screen.getAllByText(/Failed to delete database/i).length).toBeGreaterThanOrEqual(1);
    });
    expect(syncEvents).toHaveLength(0);

    // Now delete succeeds: workspace-sync-updated fires and sidebar updates without refresh
    await user.click(within(labCard).getByRole('button', { name: /Delete/i }));
    const okDlg = await screen.findByRole('alertdialog', { name: /Delete Workspace Database/i });
    await user.click(within(okDlg).getByRole('button', { name: /^Delete Database$/i }));

    await waitFor(() => {
      expect(syncEvents).toHaveLength(1);
    });

    // Return to explorer and verify live sidebar removed the workspace immediately
    await user.click(screen.getByRole('button', { name: /Back to Files/i }));
    const navAfter = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(navAfter).queryByText('Private Workspace #lab26')).not.toBeInTheDocument();
    });
    expect(within(navAfter).getByText('Default Network (Open Swarm)')).toBeInTheDocument();

    confirmSpy.mockRestore();
    alertSpy.mockRestore();
  });

  it('refreshes the live sidebar via workspace-sync-updated after transferring files to a new passphrase and an existing workspace', async () => {
    const user = userEvent.setup();
    const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});
    Element.prototype.scrollIntoView = vi.fn();

    const harness = bindAppWithHarness({
      settings: { network_secret: '' },
      databases: [
        {
          network_secret: '',
          display_name: 'Default Network (Open Swarm)',
          db_file: 'p2pstud.db',
          file_count: 6,
          seedable_file_count: 4,
          is_active: true,
          sync_enabled: true,
        },
        {
          network_secret: 'existing-study-group',
          display_name: 'Existing Study Group',
          custom_name: 'Existing Study Group',
          db_file: 'p2pstud_existing.db',
          file_count: 2,
          seedable_file_count: 2,
          is_active: false,
          sync_enabled: false,
        },
      ],
    });

    const syncEvents: number[] = [];
    await harness.listen('workspace-sync-updated', (e) => syncEvents.push(e.id));

    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(nav).getByText('Existing Study Group')).toBeInTheDocument();
      expect(within(nav).getByText('2 files')).toBeInTheDocument();
    });

    // Open Settings -> Workspaces
    await user.click(screen.getByRole('button', { name: /Join or create workspace/i }));
    await waitFor(() => {
      expect(screen.getByText('Application Settings')).toBeInTheDocument();
    });

    // 1. Transfer to a brand-new manual passphrase
    const openCard = screen
      .getAllByText('Default Network (Open Swarm)')
      .map((el) => el.closest('.rounded-xl'))
      .find(
        (el): el is HTMLElement =>
          el instanceof HTMLElement &&
          Boolean(within(el).queryByRole('button', { name: /Transfer Files\.\.\./i }))
      )!;
    await user.click(within(openCard).getByRole('button', { name: /Transfer Files\.\.\./i }));

    const destSelect = screen.getByLabelText(/Destination Workspace/i) as HTMLSelectElement;
    await user.selectOptions(destSelect, '__manual__');
    const targetInput = screen.getByPlaceholderText(/Enter target network secret/i);
    await user.type(targetInput, 'fresh-cohort-2027');

    // First verify failed transfer does not emit workspace-sync-updated
    harness.failNext('transfer_network_files', 'Simulated transfer failure');
    await user.click(screen.getByRole('button', { name: /Execute Seedable File Transfer/i }));
    await waitFor(() => {
      expect(screen.getAllByText(/Transfer failed/i).length).toBeGreaterThanOrEqual(1);
    });
    expect(syncEvents).toHaveLength(0);

    // Retry transfer to new passphrase -> succeeds and emits workspace-sync-updated
    await user.click(screen.getByRole('button', { name: /Execute Seedable File Transfer/i }));
    await waitFor(() => {
      expect(screen.getByText(/Transfer Completed!/i)).toBeInTheDocument();
      expect(syncEvents).toHaveLength(1);
    });

    // 2. Transfer to an existing workspace -> updates destination file count (2 + 4 = 6 files)
    await user.click(within(openCard).getByRole('button', { name: /Transfer Files\.\.\./i }));
    const destSelect2 = screen.getByLabelText(/Destination Workspace/i) as HTMLSelectElement;
    await user.selectOptions(destSelect2, 'p2pstud_existing.db');
    await user.click(screen.getByRole('button', { name: /Execute Seedable File Transfer/i }));
    await waitFor(() => {
      expect(syncEvents).toHaveLength(2);
    });

    // Return to explorer and confirm live sidebar shows both the newly registered passphrase and updated existing count
    await user.click(screen.getByRole('button', { name: /Back to Files/i }));
    const navAfter = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    await waitFor(() => {
      expect(within(navAfter).getByText('Private Workspace (fresh-...)')).toBeInTheDocument();
      expect(within(navAfter).getByText('4 files')).toBeInTheDocument();
      const existingBtn = within(navAfter).getByRole('button', { name: /Existing Study Group/i });
      expect(within(existingBtn).getByText('6 files')).toBeInTheDocument();
    });

    alertSpy.mockRestore();
  });
});
