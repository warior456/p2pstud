import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, waitFor, fireEvent } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { createTauriIpcHarness, type TauriIpcHarness } from './helpers/tauriIpcHarness';

const { invokeMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: invokeMock,
}));

import { OnboardingWizard } from '../components/Onboarding/OnboardingWizard';

describe('OnboardingWizard workflows', () => {
  let harness: TauriIpcHarness;

  beforeEach(() => {
    harness = createTauriIpcHarness({
      settings: {
        onboarding_complete: 'false',
        network_secret: '',
      },
    });
    harness.bind(invokeMock);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('completes Quick Setup, persists battery_mode as pause in one update_app_settings call, and calls onComplete', async () => {
    const user = userEvent.setup();
    const onComplete = vi.fn();
    render(<OnboardingWizard onComplete={onComplete} />);

    // Mode selection screen
    expect(screen.getByText(/Welcome to P2P Campus Workspace/i)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /Quick Setup/i }));

    // CredentialsStep: initially shows Public Swarm warning when blank
    expect(screen.getByText(/Public Swarm Transparency & Safety/i)).toBeInTheDocument();

    const passphraseInput = screen.getByPlaceholderText(/e\.g\. compsci-2026-fall/i) as HTMLInputElement;
    expect(passphraseInput.type).toBe('password');

    // Show / Hide toggle works on CredentialsStep
    await user.click(screen.getByRole('button', { name: /^Show$/i }));
    expect(passphraseInput.type).toBe('text');
    await user.click(screen.getByRole('button', { name: /^Hide$/i }));
    expect(passphraseInput.type).toBe('password');

    // Entering passphrase switches banner to Private Cohort Swarm
    await user.type(passphraseInput, '  cs101-fall-2026  ');
    expect(screen.getByText(/Private Cohort Swarm/i)).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /Continue/i }));

    // OnboardingSimple: Storage Quota step
    expect(screen.getByText(/Cooperative Storage Quota/i)).toBeInTheDocument();
    const slider = screen.getByRole('slider');
    fireEvent.change(slider, { target: { value: '12' } });
    expect(screen.getByText('12 GB')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

    await waitFor(() => {
      expect(onComplete).toHaveBeenCalledTimes(1);
    });

    expect(harness.getCalls('set_battery_mode')).toHaveLength(0);
    expect(harness.getCalls('update_app_settings')).toHaveLength(1);
    expect(harness.state.settings.network_secret).toBe('cs101-fall-2026');
    expect(harness.state.settings.cache_limit_bytes).toBe(12 * 1024 * 1024 * 1024);
    expect(harness.state.settings.full_mirror).toBe(false);
    expect(harness.state.settings.battery_mode).toBe('pause');
    expect(harness.state.settings.onboarding_complete).toBe('true');
  });

  it('supports Full Mirror Mode in Quick Setup and hides the quota slider', async () => {
    const user = userEvent.setup();
    const onComplete = vi.fn();
    render(<OnboardingWizard onComplete={onComplete} />);

    await user.click(screen.getByRole('button', { name: /Quick Setup/i }));
    await user.click(screen.getByRole('button', { name: /Continue/i }));

    expect(screen.getByRole('slider')).toBeInTheDocument();
    await user.click(screen.getByLabelText(/Full Mirror Mode/i));

    expect(screen.queryByRole('slider')).not.toBeInTheDocument();
    expect(screen.getByText(/Full Mirror \(Download All Files\)/i)).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

    await waitFor(() => {
      expect(onComplete).toHaveBeenCalledTimes(1);
    });

    expect(harness.state.settings.full_mirror).toBe(true);
    expect(harness.state.settings.onboarding_complete).toBe('true');
  });

  it('completes the 5-step Advanced Setup flow and persists battery_mode as normal when unchecked', async () => {
    const user = userEvent.setup();
    const onComplete = vi.fn();
    render(<OnboardingWizard onComplete={onComplete} />);

    await user.click(screen.getByRole('button', { name: /Custom \/ Advanced Setup/i }));

    // Step 1: Swarm Security
    expect(screen.getByText(/Step 1 of 5: Advanced Setup/i)).toBeInTheDocument();
    const passphraseInput = screen.getByPlaceholderText(/e\.g\. compsci-2026-fall/i);
    await user.type(passphraseInput, 'physics-lab-secret');
    await user.click(screen.getByRole('button', { name: /Continue/i }));

    // Step 2: Storage Quota
    expect(screen.getByText(/Step 2 of 5: Advanced Setup/i)).toBeInTheDocument();
    fireEvent.change(screen.getByRole('slider'), { target: { value: '20' } });
    expect(screen.getByText('20 GB')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /^Next$/i }));

    // Step 3: Network Profile
    expect(screen.getByText(/Step 3 of 5: Advanced Setup/i)).toBeInTheDocument();
    const campusCheckbox = screen.getByLabelText(/Enable Campus Stealth Mode/i);
    const meteredCheckbox = screen.getByLabelText(/Warn on Mobile Hotspots/i);
    expect(campusCheckbox).toBeChecked();
    expect(meteredCheckbox).toBeChecked();
    await user.click(meteredCheckbox); // disable warnMetered
    await user.click(screen.getByRole('button', { name: /^Next$/i }));

    // Step 4: Bandwidth Controls
    expect(screen.getByText(/Step 4 of 5: Advanced Setup/i)).toBeInTheDocument();
    await user.selectOptions(screen.getByRole('combobox'), '2mb');
    const batteryCheckbox = screen.getByLabelText(/Pause background seeding when running on battery/i);
    await user.click(batteryCheckbox); // disable pauseOnBattery -> battery_mode: 'normal'
    await user.click(screen.getByRole('button', { name: /^Next$/i }));

    // Step 5: Relay Server
    expect(screen.getByText(/Step 5 of 5: Advanced Setup/i)).toBeInTheDocument();
    const relayInput = screen.getByPlaceholderText(/https:\/\/euc1-1\.relay\.n0\.iroh\.link\//i);
    await user.clear(relayInput);
    await user.type(relayInput, 'https://relay.campus.example.edu/');
    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

    await waitFor(() => {
      expect(onComplete).toHaveBeenCalledTimes(1);
    });

    expect(harness.getCalls('set_battery_mode')).toEqual([
      { command: 'set_battery_mode', args: { mode: 'normal' } },
    ]);
    expect(harness.state.settings.network_secret).toBe('physics-lab-secret');
    expect(harness.state.settings.cache_limit_bytes).toBe(20 * 1024 * 1024 * 1024);
    expect(harness.state.networkProfile.override_active).toBe('campus');
    expect(harness.state.settings.bandwidth_cap).toBe('2mb');
    expect(harness.state.settings.battery_mode).toBe('normal');
    expect(harness.state.settings.warn_metered).toBe(false);
    expect(harness.state.settings.relay_url).toBe('https://relay.campus.example.edu/');
    expect(harness.state.settings.onboarding_complete).toBe('true');
  });

  it('calls set_battery_mode and update_app_settings with pause when Advanced Setup checkbox remains checked', async () => {
    const user = userEvent.setup();
    const onComplete = vi.fn();
    render(<OnboardingWizard onComplete={onComplete} />);

    await user.click(screen.getByRole('button', { name: /Custom \/ Advanced Setup/i }));
    // Step 1: Credentials
    await user.click(screen.getByRole('button', { name: /Continue/i }));
    // Step 2: Storage Quota
    await user.click(screen.getByRole('button', { name: /^Next$/i }));
    // Step 3: Network Profile
    await user.click(screen.getByRole('button', { name: /^Next$/i }));
    // Step 4: Bandwidth & Battery Defense (checkbox is checked by default)
    const batteryCheckbox = screen.getByLabelText(/Pause background seeding when running on battery/i);
    expect(batteryCheckbox).toBeChecked();
    await user.click(screen.getByRole('button', { name: /^Next$/i }));
    // Step 5: Relay Server
    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

    await waitFor(() => {
      expect(onComplete).toHaveBeenCalledTimes(1);
    });

    expect(harness.getCalls('set_battery_mode')).toEqual([
      { command: 'set_battery_mode', args: { mode: 'pause' } },
    ]);
    expect(harness.state.settings.battery_mode).toBe('pause');
    expect(harness.state.settings.onboarding_complete).toBe('true');
  });

  it('keeps the wizard open and displays an error banner when update_app_settings rejects', async () => {
    const user = userEvent.setup();
    const onComplete = vi.fn();
    vi.spyOn(console, 'error').mockImplementation(() => {});

    harness.failNext('update_app_settings', 'Invalid relay URL');

    render(<OnboardingWizard onComplete={onComplete} />);

    await user.click(screen.getByRole('button', { name: /Quick Setup/i }));
    await user.type(screen.getByPlaceholderText(/e\.g\. compsci-2026-fall/i), 'study-group-1');
    await user.click(screen.getByRole('button', { name: /Continue/i }));
    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

    await waitFor(() => {
      expect(screen.getByText(/Could not save settings:.*Invalid relay URL/i)).toBeInTheDocument();
    });

    expect(onComplete).not.toHaveBeenCalled();
    // Wizard stays open on the final step so the user can retry
    expect(screen.getByRole('button', { name: /Complete Setup/i })).toBeInTheDocument();

    // Retrying succeeds and clears the error banner
    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));
    await waitFor(() => {
      expect(onComplete).toHaveBeenCalledTimes(1);
    });
    expect(screen.queryByText(/Could not save settings/i)).not.toBeInTheDocument();
  });

  it('pre-populates and preserves an active private network_secret in Quick Setup when completed without edits', async () => {
    const user = userEvent.setup();
    const onComplete = vi.fn();

    harness = createTauriIpcHarness({
      settings: {
        onboarding_complete: 'true',
        network_secret: 'private-study-cohort-98',
      },
    });
    harness.bind(invokeMock);

    render(<OnboardingWizard onComplete={onComplete} onCancel={vi.fn()} />);

    await user.click(screen.getByRole('button', { name: /Quick Setup/i }));

    const passphraseInput = screen.getByPlaceholderText(/e\.g\. compsci-2026-fall/i) as HTMLInputElement;
    await waitFor(() => {
      expect(passphraseInput.value).toBe('private-study-cohort-98');
    });
    expect(screen.getByText(/Private Cohort Swarm/i)).toBeInTheDocument();

    // Continue without editing the passphrase
    await user.click(screen.getByRole('button', { name: /Continue/i }));
    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

    await waitFor(() => {
      expect(onComplete).toHaveBeenCalledTimes(1);
    });

    const updateCalls = harness.getCalls('update_app_settings');
    expect(updateCalls).toHaveLength(1);
    expect((updateCalls[0].args.settings as { network_secret: string }).network_secret).toBe(
      'private-study-cohort-98'
    );
    expect(harness.state.settings.network_secret).toBe('private-study-cohort-98');
    expect(harness.state.settings.onboarding_complete).toBe('true');
  });

  it('pre-populates and preserves an active private network_secret in Advanced Setup when completed without edits', async () => {
    const user = userEvent.setup();
    const onComplete = vi.fn();

    harness = createTauriIpcHarness({
      settings: {
        onboarding_complete: 'true',
        network_secret: 'advanced-private-cohort',
      },
    });
    harness.bind(invokeMock);

    render(<OnboardingWizard onComplete={onComplete} onCancel={vi.fn()} />);

    await user.click(screen.getByRole('button', { name: /Custom \/ Advanced Setup/i }));

    const passphraseInput = screen.getByPlaceholderText(/e\.g\. compsci-2026-fall/i) as HTMLInputElement;
    await waitFor(() => {
      expect(passphraseInput.value).toBe('advanced-private-cohort');
    });
    expect(screen.getByText(/Private Cohort Swarm/i)).toBeInTheDocument();

    // Advance through all 5 steps without editing the passphrase
    await user.click(screen.getByRole('button', { name: /Continue/i }));
    await user.click(screen.getByRole('button', { name: /^Next$/i }));
    await user.click(screen.getByRole('button', { name: /^Next$/i }));
    await user.click(screen.getByRole('button', { name: /^Next$/i }));
    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

    await waitFor(() => {
      expect(onComplete).toHaveBeenCalledTimes(1);
    });

    const updateCalls = harness.getCalls('update_app_settings');
    expect(updateCalls).toHaveLength(1);
    expect((updateCalls[0].args.settings as { network_secret: string }).network_secret).toBe(
      'advanced-private-cohort'
    );
    expect(harness.state.settings.network_secret).toBe('advanced-private-cohort');
  });

  it('switches to public workspace when the user explicitly clears the pre-populated private passphrase', async () => {
    const user = userEvent.setup();
    const onComplete = vi.fn();

    harness = createTauriIpcHarness({
      settings: {
        onboarding_complete: 'true',
        network_secret: 'private-to-clear',
      },
    });
    harness.bind(invokeMock);

    render(<OnboardingWizard onComplete={onComplete} onCancel={vi.fn()} />);

    await user.click(screen.getByRole('button', { name: /Quick Setup/i }));

    const passphraseInput = screen.getByPlaceholderText(/e\.g\. compsci-2026-fall/i) as HTMLInputElement;
    await waitFor(() => {
      expect(passphraseInput.value).toBe('private-to-clear');
    });

    await user.clear(passphraseInput);
    expect(screen.getByText(/Public Swarm Transparency & Safety/i)).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /Continue/i }));
    await user.click(screen.getByRole('button', { name: /Complete Setup/i }));

    await waitFor(() => {
      expect(onComplete).toHaveBeenCalledTimes(1);
    });

    const updateCalls = harness.getCalls('update_app_settings');
    expect(updateCalls).toHaveLength(1);
    expect((updateCalls[0].args.settings as { network_secret: string }).network_secret).toBe('');
    expect(harness.state.settings.network_secret).toBe('');
  });
});
