import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, waitFor, within, act } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createTauriIpcHarness, type TauriIpcHarness } from './helpers/tauriIpcHarness';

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

import { NetworkSettings } from '../components/Settings/NetworkSettings';

describe('NetworkSettings workflows', () => {
  let harness: TauriIpcHarness;

  beforeEach(() => {
    harness = createTauriIpcHarness({
      settings: {
        network_secret: '',
        relay_url: 'https://euc1-1.relay.n0.iroh.link/',
      },
      databases: [
        {
          network_secret: '',
          display_name: 'Default Open Network',
          db_file: 'p2pstud.db',
          file_count: 6,
          seedable_file_count: 4,
          is_active: true,
        },
        {
          network_secret: 'super-secret-cohort-2026',
          display_name: 'CS Cohort 2026',
          db_file: 'p2pstud_cs2026.db',
          file_count: 5,
          seedable_file_count: 3,
          is_active: false,
        },
      ],
      ssidRules: [
        { ssid: 'eduroam', profile: 'campus', added_at: 1700000000 },
      ],
      networkProfile: {
        profile: 'campus',
        ssid: 'eduroam',
        lecture_throttle_active: false,
        override_active: null,
        background_cap_bps: 512 * 1024,
      },
    });
    harness.bind(invokeMock, listenMock);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('renders all modular network cards without nested sub-tabs and cleans up listener on unmount', async () => {
    const { unmount } = render(<NetworkSettings />);

    expect(screen.queryByRole('tablist')).not.toBeInTheDocument();
    expect(screen.getByText(/Network Profiles & Campus Stealth/i)).toBeInTheDocument();
    expect(screen.getByText(/Your Swarm Identity/i)).toBeInTheDocument();
    expect(screen.getByText(/Automated Swarm Rendezvous/i)).toBeInTheDocument();
    expect(screen.getByText(/Network Databases & Workspaces/i)).toBeInTheDocument();
    expect(screen.getByText(/P2P Network Passphrase \/ Swarm Secret/i)).toBeInTheDocument();
    expect(screen.getByText(/Encrypted Swarm Relay/i)).toBeInTheDocument();

    await waitFor(() => {
      expect(harness.listenerCount('iroh-node-ready')).toBe(1);
    });

    unmount();
    expect(harness.listenerCount('iroh-node-ready')).toBe(0);
  });

  it('updates profile overrides and supports SSID rule CRUD', async () => {
    const user = userEvent.setup();
    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText(/Privacy Shield \/ Stealth Active/i)).toBeInTheDocument();
    });

    // Switch override to Force Trusted
    await user.click(screen.getByRole('button', { name: /Force Trusted/i }));
    await waitFor(() => {
      expect(screen.getByText(/Trusted Network Active/i)).toBeInTheDocument();
    });
    expect(harness.state.networkProfile.override_active).toBe('trusted');

    // Switch override to Privacy Shield / Stealth
    await user.click(screen.getByRole('button', { name: /Privacy Shield \/ Stealth/i }));
    await waitFor(() => {
      expect(screen.getByText(/Privacy Shield \/ Stealth Active/i)).toBeInTheDocument();
    });
    expect(harness.state.networkProfile.override_active).toBe('campus');

    // Add a new SSID rule
    const ssidInput = screen.getByPlaceholderText(/Wi-Fi SSID name/i);
    await user.type(ssidInput, 'HomeFiber5G');
    await user.selectOptions(screen.getByRole('combobox'), 'trusted');
    await user.click(screen.getByRole('button', { name: /Add Rule/i }));

    await waitFor(() => {
      expect(screen.getByText('HomeFiber5G')).toBeInTheDocument();
    });
    expect(harness.state.ssidRules.some((r) => r.ssid === 'HomeFiber5G' && r.profile === 'trusted')).toBe(true);

    // Delete the newly added SSID rule
    const ruleRow = screen.getByText('HomeFiber5G').closest('div')!.parentElement!;
    const deleteButton = within(ruleRow).getByTitle('Delete rule');
    await user.click(deleteButton);

    await waitFor(() => {
      expect(screen.queryByText('HomeFiber5G')).not.toBeInTheDocument();
    });
    expect(harness.state.ssidRules.some((r) => r.ssid === 'HomeFiber5G')).toBe(false);
  });

  it('notifies with a safe label rather than raw passphrase when switching networks', async () => {
    const user = userEvent.setup();

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText('CS Cohort 2026')).toBeInTheDocument();
    });

    // Switch to the private database
    await user.click(screen.getByRole('button', { name: /Switch Network/i }));

    await waitFor(() => {
      expect(
        screen.getByText('Switched active network to: Private Network')
      ).toBeInTheDocument();
    });

    // Ensure raw secret was never exposed
    expect(screen.queryByText(/super-secret-cohort-2026/)).not.toBeInTheDocument();

    // Switch back to Default Open Network
    await user.click(screen.getByRole('button', { name: /Switch Network/i }));

    await waitFor(() => {
      expect(
        screen.getByText('Switched active network to: Default Open Network')
      ).toBeInTheDocument();
    });
  });

  it('supports selecting manual passphrase when transferring from a non-active database, toggles Show/Hide, and transfers successfully', async () => {
    const user = userEvent.setup();
    const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText('CS Cohort 2026')).toBeInTheDocument();
    });

    // Locate the non-active database card and click Transfer Files...
    const nonActiveCard = screen.getByText('CS Cohort 2026').closest('.rounded-xl') as HTMLElement;
    await user.click(within(nonActiveCard).getByRole('button', { name: /Transfer Files\.\.\./i }));

    // Destination selector lists known workspaces excluding source, plus manual passphrase option
    const destSelect = screen.getByLabelText(/Destination Workspace/i) as HTMLSelectElement;
    const optionTexts = Array.from(destSelect.options).map((o) => o.textContent || '');
    expect(optionTexts.some((t) => t.includes('Default Network (Open Swarm)'))).toBe(true);
    expect(optionTexts.some((t) => t.includes('CS Cohort 2026'))).toBe(false);
    expect(optionTexts.some((t) => t.includes('Enter a new passphrase'))).toBe(true);

    // Choose manual passphrase entry
    await user.selectOptions(destSelect, '__manual__');

    const targetInput = screen.getByPlaceholderText(
      /Enter target network secret/i
    ) as HTMLInputElement;

    // Regression check: transferTarget must be empty, NOT prefilled with db.network_secret,
    // and Execute must be disabled while blank so private files cannot silently dump into public "".
    expect(targetInput.value).toBe('');
    expect(targetInput.type).toBe('password');
    const executeBtn = screen.getByRole('button', { name: /Execute Seedable File Transfer/i });
    expect(executeBtn).toBeDisabled();

    // Verify Show / Hide button toggles only the transfer input (not NetworkSecretCard)
    const secretCardInput = screen.getByPlaceholderText(
      /Enter secret passphrase/i
    ) as HTMLInputElement;
    expect(secretCardInput.type).toBe('password');
    await user.click(screen.getByRole('button', { name: /^Show$/i }));
    expect(targetInput.type).toBe('text');
    expect(secretCardInput.type).toBe('password');
    await user.click(screen.getByRole('button', { name: /^Hide$/i }));
    expect(targetInput.type).toBe('password');

    // Enter a distinct destination passphrase and execute transfer
    await user.type(targetInput, 'target-cohort-2027');
    expect(executeBtn).toBeEnabled();
    await user.click(executeBtn);

    await waitFor(() => {
      expect(screen.getByText(/Transfer Completed!/i)).toBeInTheDocument();
    });

    expect(alertSpy).not.toHaveBeenCalled();
    expect(screen.getByText(/Skipped 2 cloud-only un-cached file\(s\)\./i)).toBeInTheDocument();
    expect(harness.getCalls('transfer_network_files')).toHaveLength(1);
    expect(harness.getCalls('transfer_network_files')[0].args).toEqual({
      sourceSecret: 'super-secret-cohort-2026',
      targetSecret: 'target-cohort-2027',
    });
  });

  it('transfers seedable files from an active database to a known workspace by stable db_file and disables blank manual passphrase', async () => {
    const user = userEvent.setup();

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText('Default Network (Open Swarm)')).toBeInTheDocument();
    });

    const activeCard = screen.getByText('Default Network (Open Swarm)').closest('.rounded-xl') as HTMLElement;
    await user.click(within(activeCard).getByRole('button', { name: /Transfer Files\.\.\./i }));

    const destSelect = screen.getByLabelText(/Destination Workspace/i) as HTMLSelectElement;
    const executeBtn = screen.getByRole('button', { name: /Execute Seedable File Transfer/i });

    // Selecting manual passphrase with blank value disables Execute
    await user.selectOptions(destSelect, '__manual__');
    expect(executeBtn).toBeDisabled();
    expect(harness.getCalls('transfer_network_files')).toHaveLength(0);

    // Selecting known workspace CS Cohort 2026 by stable db_file succeeds without retyping passphrase
    await user.selectOptions(destSelect, 'p2pstud_cs2026.db');
    expect(executeBtn).toBeEnabled();
    await user.click(executeBtn);

    await waitFor(() => {
      expect(screen.getByText(/Transfer Completed!/i)).toBeInTheDocument();
    });

    expect(harness.getCalls('transfer_network_files')).toHaveLength(1);
    expect(harness.getCalls('transfer_network_files')[0].args).toEqual({
      sourceSecret: '',
      targetSecret: 'super-secret-cohort-2026',
    });
  });

  it('masks plaintext private passphrases in WorkspacesCard and delete confirmation dialogs (AUDIT-57)', async () => {
    const user = userEvent.setup();

    harness = createTauriIpcHarness({
      settings: {
        network_secret: '',
        relay_url: 'https://euc1-1.relay.n0.iroh.link/',
      },
      databases: [
        {
          network_secret: '',
          display_name: 'Default Network (Open Swarm)',
          db_file: 'p2pstud.db',
          file_count: 2,
          seedable_file_count: 1,
          is_active: true,
        },
        {
          network_secret: 'ultra-secret-passphrase-99',
          display_name: 'ultra-secret-passphrase-99',
          db_file: 'p2pstud_ultra99.db',
          file_count: 3,
          seedable_file_count: 2,
          is_active: false,
        },
      ],
    });
    harness.bind(invokeMock, listenMock);

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText('Private Workspace')).toBeInTheDocument();
    });
    expect(screen.queryByText(/ultra-secret-passphrase-99/)).not.toBeInTheDocument();

    const deleteBtn = screen.getByRole('button', { name: /Delete Database/i });
    await user.click(deleteBtn);

    const dialog = await screen.findByRole('alertdialog', { name: /Delete Workspace Database/i });
    expect(dialog).toHaveTextContent('Private Workspace');
    expect(dialog.textContent).not.toContain('ultra-secret-passphrase-99');
    await user.click(screen.getByRole('button', { name: /^Cancel$/i }));
  });

  it('triggers swarm discovery on demand and displays both success and error feedback', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });

    render(<NetworkSettings />);

    const discoverBtn = screen.getByRole('button', { name: /Discover Peers Now/i });
    await waitFor(() => {
      expect(harness.getCalls('list_peers').length).toBeGreaterThanOrEqual(1);
    });

    // Success path
    await user.click(discoverBtn);

    await waitFor(() => {
      expect(
        screen.getByText(/Presence announced! Polling for swarm peers\.\.\./i)
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('trigger_swarm_discovery')).toHaveLength(1);

    // Advance past the 2000ms cooldown so button re-enables and follow-up poll runs
    await act(async () => {
      vi.advanceTimersByTime(2100);
      await Promise.resolve();
    });
    expect(discoverBtn).toBeEnabled();

    // Error path
    harness.failNext('trigger_swarm_discovery', 'Rendezvous server unreachable');
    await user.click(discoverBtn);

    await waitFor(() => {
      const alerts = screen.getAllByRole('alert');
      expect(
        alerts.some((el) => /Discovery trigger failed:.*Rendezvous server unreachable/i.test(el.textContent || ''))
      ).toBe(true);
    });
    expect(harness.getCalls('trigger_swarm_discovery')).toHaveLength(2);

    await act(async () => {
      vi.advanceTimersByTime(2100);
      await Promise.resolve();
    });
  });

  it('connects peers without relay URL, with relay URL, and surfaces connection errors', async () => {
    const user = userEvent.setup();

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText(/No peers currently connected/i)).toBeInTheDocument();
    });

    const peerInput = screen.getByLabelText(/Peer \/ Anchor Ticket or Node ID/i) as HTMLInputElement;
    const relayInput = screen.getByLabelText(/Relay URL \(Optional for raw Node ID\)/i) as HTMLInputElement;
    const connectBtn = screen.getByRole('button', { name: /Add Peer \/ Anchor to Swarm/i });

    // Connect without relay URL
    const peerOneId = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
    await user.click(peerInput);
    await user.paste(peerOneId);
    await user.click(connectBtn);

    await waitFor(() => {
      expect(screen.getByText(/Successfully connected and initiated sync!/i)).toBeInTheDocument();
    });
    expect(harness.getCalls('connect_peer')).toHaveLength(1);
    expect(harness.getCalls('connect_peer')[0].args).toEqual({
      nodeId: peerOneId,
      nodeAddrOrTicket: peerOneId,
      relayUrl: null,
    });
    expect(peerInput.value).toBe('');
    expect(relayInput.value).toBe('');

    // Connect with explicit relay URL
    const peerTwoId = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb';
    await user.click(peerInput);
    await user.paste(peerTwoId);
    await user.click(relayInput);
    await user.paste('https://custom-relay.example/');
    await user.click(connectBtn);

    await waitFor(() => {
      expect(harness.getCalls('connect_peer')).toHaveLength(2);
      expect(screen.getByText('https://custom-relay.example/')).toBeInTheDocument();
    });
    expect(harness.getCalls('connect_peer')[1].args).toEqual({
      nodeId: peerTwoId,
      nodeAddrOrTicket: peerTwoId,
      relayUrl: 'https://custom-relay.example/',
    });

    // Error path
    harness.failNext('connect_peer', 'Invalid peer ticket format');
    await user.type(peerInput, 'bad-ticket');
    await user.click(connectBtn);

    await waitFor(() => {
      const alerts = screen.getAllByRole('alert');
      expect(
        alerts.some((el) => /Invalid peer ticket format/i.test(el.textContent || ''))
      ).toBe(true);
    });
    expect(harness.getCalls('connect_peer')).toHaveLength(3);
  });

  it('saves network secrets with and without a workspace name and handles errors', async () => {
    const user = userEvent.setup();

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText('CS Cohort 2026')).toBeInTheDocument();
    });

    const secretInput = screen.getByLabelText(/Network Secret Passphrase/i) as HTMLInputElement;
    const workspaceNameInput = screen.getByLabelText(/Workspace Name \(Optional\)/i) as HTMLInputElement;
    const saveSecretBtn = screen.getByRole('button', { name: /Save Network Secret/i });

    // Save private secret with custom workspace name
    await user.type(secretInput, 'physics-lab-secret');
    await user.type(workspaceNameInput, 'Physics Lab 2026');
    await user.click(saveSecretBtn);

    await waitFor(() => {
      expect(
        screen.getByText('P2P Network Secret saved! Active workspace database switched.')
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('set_network_secret')).toHaveLength(1);
    expect(harness.getCalls('set_network_secret')[0].args).toEqual({
      secret: 'physics-lab-secret',
      name: 'Physics Lab 2026',
    });
    expect(screen.getByText('Physics Lab 2026')).toBeInTheDocument();

    // Save private secret without workspace name
    await user.clear(secretInput);
    await user.type(secretInput, 'math-study-group');
    await user.click(saveSecretBtn);

    await waitFor(() => {
      expect(harness.getCalls('set_network_secret')).toHaveLength(2);
    });
    expect(harness.getCalls('set_network_secret')[1].args).toEqual({
      secret: 'math-study-group',
    });

    // Error path
    harness.failNext('set_network_secret', 'Key derivation failed');
    await user.clear(secretInput);
    await user.type(secretInput, 'failing-secret');
    await user.click(saveSecretBtn);

    await waitFor(() => {
      expect(
        screen.getByText(/Failed to save network secret:.*Key derivation failed/i)
      ).toBeInTheDocument();
    });
  });

  it('handles delete_network_database cancel, confirm, and error paths', async () => {
    const user = userEvent.setup();

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText('CS Cohort 2026')).toBeInTheDocument();
    });

    const deleteBtn = screen.getByRole('button', { name: /Delete Database/i });

    // Cancel -> does not invoke delete_network_database
    await user.click(deleteBtn);
    await user.click(await screen.findByRole('button', { name: /^Cancel$/i }));

    expect(harness.getCalls('delete_network_database')).toHaveLength(0);
    expect(screen.getByText('CS Cohort 2026')).toBeInTheDocument();

    // Error -> notifies user and keeps database listed
    harness.failNext('delete_network_database', 'Database file in use');
    await user.click(deleteBtn);
    const errDialog = await screen.findByRole('alertdialog', { name: /Delete Workspace Database/i });
    await user.click(within(errDialog).getByRole('button', { name: /^Delete Database$/i }));

    await waitFor(() => {
      expect(
        screen.getByText(/Failed to delete database:.*Database file in use/i)
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('delete_network_database')).toHaveLength(1);
    expect(screen.getByText('CS Cohort 2026')).toBeInTheDocument();

    // Confirm -> deletes database and refreshes list
    await user.click(deleteBtn);
    const okDialog = await screen.findByRole('alertdialog', { name: /Delete Workspace Database/i });
    await user.click(within(okDialog).getByRole('button', { name: /^Delete Database$/i }));

    await waitFor(() => {
      expect(screen.queryByText('CS Cohort 2026')).not.toBeInTheDocument();
    });
    expect(harness.getCalls('delete_network_database')).toHaveLength(2);
    expect(harness.getCalls('delete_network_database')[1].args).toEqual({
      secret: 'super-secret-cohort-2026',
    });
  });

  it('handles clear_active_database cancel, confirm, and error paths', async () => {
    const user = userEvent.setup();

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText(/6 total file\(s\)/i)).toBeInTheDocument();
    });

    const clearBtn = screen.getByRole('button', { name: /Clear Database/i });

    // Cancel -> does not invoke clear_active_database
    await user.click(clearBtn);
    await user.click(await screen.findByRole('button', { name: /^Cancel$/i }));

    expect(harness.getCalls('clear_active_database')).toHaveLength(0);
    expect(screen.getByText(/6 total file\(s\)/i)).toBeInTheDocument();

    // Error -> notifies failure
    harness.failNext('clear_active_database', 'SQLite database busy');
    await user.click(clearBtn);
    const errDialog = await screen.findByRole('alertdialog', { name: /Clear Active Workspace Database/i });
    await user.click(within(errDialog).getByRole('button', { name: /^Clear Database$/i }));

    await waitFor(() => {
      expect(
        screen.getByText(/Failed to clear database:.*SQLite database busy/i)
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('clear_active_database')).toHaveLength(1);
    expect(screen.getByText(/6 total file\(s\)/i)).toBeInTheDocument();

    // Confirm -> clears active database and resets count to 0
    await user.click(clearBtn);
    const okDialog = await screen.findByRole('alertdialog', { name: /Clear Active Workspace Database/i });
    await user.click(within(okDialog).getByRole('button', { name: /^Clear Database$/i }));

    await waitFor(() => {
      expect(screen.getByText('Active network database has been cleared.')).toBeInTheDocument();
      expect(screen.getByText(/0 total file\(s\)/i)).toBeInTheDocument();
    });
    expect(harness.getCalls('clear_active_database')).toHaveLength(2);
  });

  it('saves custom relay URLs, supports preset reset, and surfaces set_relay_url errors', async () => {
    const user = userEvent.setup();

    render(<NetworkSettings />);

    const relayInput = screen.getByLabelText(/Relay Server URL/i) as HTMLInputElement;
    const saveRelayBtn = screen.getByRole('button', { name: /Save Relay Configuration/i });
    const resetPresetBtn = screen.getByRole('button', { name: /Reset to Official EU Relay/i });

    await waitFor(() => {
      expect(relayInput.value).toBe('https://euc1-1.relay.n0.iroh.link/');
    });

    // Save custom relay URL
    await user.clear(relayInput);
    await user.type(relayInput, 'https://custom-eu.relay.example/');
    await user.click(saveRelayBtn);

    await waitFor(() => {
      expect(
        screen.getByText('Relay URL saved. Active connection will use the new relay.')
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('set_relay_url')).toHaveLength(1);
    expect(harness.getCalls('set_relay_url')[0].args).toEqual({
      relayUrl: 'https://custom-eu.relay.example/',
    });
    expect(harness.state.settings.relay_url).toBe('https://custom-eu.relay.example/');

    // Preset button restores official EU relay URL
    await user.click(resetPresetBtn);
    expect(relayInput.value).toBe('https://euc1-1.relay.n0.iroh.link/');

    // Error path
    harness.failNext('set_relay_url', 'Invalid relay URL scheme');
    await user.click(saveRelayBtn);

    await waitFor(() => {
      expect(
        screen.getByText(/Failed to save relay URL:.*Invalid relay URL scheme/i)
      ).toBeInTheDocument();
    });
    expect(harness.getCalls('set_relay_url')).toHaveLength(2);
  });
});
