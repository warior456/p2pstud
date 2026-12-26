import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, waitFor, within } from '@testing-library/react';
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

  it('alerts with a safe label rather than raw passphrase when switching networks', async () => {
    const user = userEvent.setup();
    const alertSpy = vi.spyOn(window, 'alert').mockImplementation(() => {});

    render(<NetworkSettings />);

    await waitFor(() => {
      expect(screen.getByText('CS Cohort 2026')).toBeInTheDocument();
    });

    // Switch to the private database
    await user.click(screen.getByRole('button', { name: /Switch Network/i }));

    await waitFor(() => {
      expect(alertSpy).toHaveBeenCalledWith('Switched active network to: Private Network');
    });

    // Ensure raw secret was never exposed in any alert call
    for (const [msg] of alertSpy.mock.calls) {
      expect(String(msg)).not.toContain('super-secret-cohort-2026');
    }

    // Switch back to Default Open Network
    await user.click(screen.getByRole('button', { name: /Switch Network/i }));

    await waitFor(() => {
      expect(alertSpy).toHaveBeenLastCalledWith('Switched active network to: Default Open Network');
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
    const confirmSpy = vi.spyOn(window, 'confirm').mockReturnValue(false);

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

    expect(confirmSpy).toHaveBeenCalledTimes(1);
    expect(confirmSpy.mock.calls[0][0]).toContain('Private Workspace');
    expect(confirmSpy.mock.calls[0][0]).not.toContain('ultra-secret-passphrase-99');
  });
});
