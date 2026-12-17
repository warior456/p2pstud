import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { X } from 'lucide-react';

import { FormField, FieldsetGroup, IconButton } from '../components/ui';
import { BandwidthSettings } from '../components/Settings/BandwidthSettings';
import { NetworkSettings } from '../components/Settings/NetworkSettings';
import { CacheSlider } from '../components/Settings/CacheSlider';
import { BackupSettings } from '../components/Settings/BackupSettings';
import { CredentialsStep } from '../components/Onboarding/CredentialsStep';
import { OnboardingSimple } from '../components/Onboarding/OnboardingSimple';
import { OnboardingAdvanced } from '../components/Onboarding/OnboardingAdvanced';
import { FileRow } from '../components/Explorer/FileRow';
import { ZipImportModal } from '../components/Explorer/ZipImportModal';
import { SecurityDetailsModal } from '../components/Modals/SecurityDetailsModal';
import { MarkdownEditor } from '../components/Viewers/MarkdownEditor';
import { PdfViewer } from '../components/Viewers/PdfViewer';
import App from '../App';
import { FileEntry } from '../types';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn().mockResolvedValue(() => {}),
}));

vi.mock('pdfjs-dist', () => ({
  GlobalWorkerOptions: { workerSrc: '' },
  getDocument: vi.fn(() => ({
    promise: Promise.resolve({
      numPages: 3,
      getPage: vi.fn().mockResolvedValue({
        getViewport: () => ({ width: 100, height: 100 }),
        render: () => ({ promise: Promise.resolve(), cancel: vi.fn() }),
      }),
    }),
  })),
}));

describe('UI Accessibility Primitives', () => {
  it('FormField wires unique useId() htmlFor/id and aria-describedby across instances', () => {
    render(
      <div>
        <FormField label="First Field" description="Helper text for first field">
          {(controlProps) => <input type="text" {...controlProps} />}
        </FormField>
        <FormField label="Second Field" visuallyHiddenLabel>
          {(controlProps) => <input type="text" {...controlProps} />}
        </FormField>
      </div>
    );

    const first = screen.getByLabelText('First Field');
    const second = screen.getByLabelText('Second Field');

    expect(first.id).toBeTruthy();
    expect(second.id).toBeTruthy();
    expect(first.id).not.toBe(second.id);

    const describedById = first.getAttribute('aria-describedby');
    expect(describedById).toBeTruthy();
    expect(document.getElementById(describedById!)).toHaveTextContent('Helper text for first field');

    const hiddenLabel = screen.getByText('Second Field');
    expect(hiddenLabel.tagName).toBe('LABEL');
    expect(hiddenLabel).toHaveClass('sr-only');
  });

  it('FieldsetGroup renders semantic fieldset/legend and links description via aria-describedby', () => {
    render(
      <FieldsetGroup legend="Notification Mode" description="Pick how alerts are delivered.">
        <label>
          <input type="radio" name="mode" value="quiet" /> Quiet
        </label>
        <label>
          <input type="radio" name="mode" value="loud" /> Loud
        </label>
      </FieldsetGroup>
    );

    const group = screen.getByRole('group', { name: 'Notification Mode' });
    expect(group.tagName).toBe('FIELDSET');
    const describedById = group.getAttribute('aria-describedby');
    expect(describedById).toBeTruthy();
    expect(document.getElementById(describedById!)).toHaveTextContent('Pick how alerts are delivered.');
  });

  it('IconButton sets aria-label, defaults type="button", syncs optional title, and marks icon aria-hidden', () => {
    render(
      <IconButton label="Close panel" title>
        <X className="w-4 h-4" />
      </IconButton>
    );

    const btn = screen.getByRole('button', { name: 'Close panel' });
    expect(btn).toHaveAttribute('type', 'button');
    expect(btn).toHaveAttribute('title', 'Close panel');

    const svg = btn.querySelector('svg');
    expect(svg).toHaveAttribute('aria-hidden', 'true');
  });
});

describe('Accessible Names Across Views', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(invoke).mockImplementation(async (cmd: string, args?: unknown) => {
      switch (cmd) {
        case 'get_setting': {
          const key = (args as { key?: string } | undefined)?.key;
          if (key === 'onboarding_complete') return 'true';
          return null;
        }
        case 'get_app_settings':
          return {
            bandwidth_cap: '512kb',
            battery_mode: 'pause',
            warn_metered: true,
            relay_url: 'https://euc1-1.relay.n0.iroh.link/',
          };
        case 'get_network_profile':
          return { active_profile: 'trusted', override_mode: 'auto', detected_ssid: 'HomeWiFi' };
        case 'list_ssid_rules':
          return [{ ssid: 'eduroam', profile: 'campus' }];
        case 'list_connected_peers':
          return [];
        case 'get_node_id':
          return 'node1234567890abcdef';
        case 'get_node_ticket':
          return 'ticket-abc';
        case 'get_node_addr':
          return '127.0.0.1:4433';
        case 'get_rendezvous_topic':
          return 'p2pstud-open-swarm';
        case 'list_network_databases':
          return [
            {
              network_secret: '',
              display_name: 'Default Open Network',
              db_file: 'p2pstud.db',
              file_count: 2,
              seedable_file_count: 1,
              is_active: true,
            },
          ];
        case 'get_cache_directory':
          return '/tmp/p2pstud-cache';
        case 'list_blocked_files_detailed':
          return [];
        case 'list_files':
          return [];
        case 'get_storage_stats':
          return {
            used_bytes: 1024,
            quota_bytes: 5 * 1024 * 1024 * 1024,
            pinned_bytes: 0,
            peer_count: 1,
            full_mirror: false,
            upload_bytes_per_sec: 0,
            download_bytes_per_sec: 0,
          };
        case 'get_quarantine_info':
          return { is_quarantined: false, report_count: 1, reasons: ['Suspicious link'] };
        default:
          return undefined;
      }
    });
  });

  it('BandwidthSettings exposes accessible names for select and Battery Behaviour fieldset', async () => {
    render(<BandwidthSettings />);

    const speedSelect = screen.getByLabelText(/Background Seeding Speed Limit/i);
    expect(speedSelect.tagName).toBe('SELECT');
    expect(speedSelect.getAttribute('aria-describedby')).toBeTruthy();

    const batteryGroup = screen.getByRole('group', { name: /Battery Behaviour/i });
    expect(batteryGroup.tagName).toBe('FIELDSET');
    expect(screen.getByRole('radio', { name: /Pause background seeding/i })).toBeInTheDocument();
    expect(screen.getByRole('radio', { name: /Eco — protect only scarce files/i })).toBeInTheDocument();
    expect(screen.getByRole('radio', { name: /Full background activity/i })).toBeInTheDocument();
  });

  it('NetworkSettings exposes accessible names for all inputs, select, and icon buttons across sections', async () => {
    render(<NetworkSettings />);

    // Overview section (default)
    expect(screen.getByLabelText(/Wi-Fi SSID Name/i)).toBeInTheDocument();
    const profileSelect = screen.getByLabelText(/Network Profile for SSID Rule/i);
    expect(profileSelect.tagName).toBe('SELECT');
    expect(await screen.findByRole('button', { name: /Delete rule for eduroam/i })).toBeInTheDocument();

    // Peers section
    fireEvent.click(screen.getByRole('button', { name: /Peers & Identity/i }));
    expect(screen.getByLabelText(/Public Node ID/i)).toBeInTheDocument();
    expect(screen.getByLabelText(/Complete Node Ticket/i)).toBeInTheDocument();
    expect(screen.getByLabelText(/Peer \/ Anchor Ticket or Node ID/i)).toBeInTheDocument();
    expect(screen.getByLabelText(/Relay URL \(Optional for raw Node ID\)/i)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Refresh Peers/i })).toBeInTheDocument();

    // Workspaces section
    fireEvent.click(screen.getByRole('button', { name: /Workspaces/i }));
    expect(screen.getByRole('button', { name: /Refresh database list/i })).toBeInTheDocument();
    fireEvent.click(await screen.findByRole('button', { name: /Transfer Files/i }));
    expect(screen.getByLabelText(/Destination Network Passphrase/i)).toBeInTheDocument();

    // Security section
    fireEvent.click(screen.getByRole('button', { name: /Security & Relay/i }));
    expect(screen.getByLabelText(/Network Secret Passphrase/i)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Show passphrase/i })).toBeInTheDocument();
    expect(screen.getByLabelText(/Relay Server URL/i)).toBeInTheDocument();
  });

  it('CacheSlider and BackupSettings expose accessible names for path inputs and slider', () => {
    render(
      <div>
        <CacheSlider stats={null} />
        <BackupSettings />
      </div>
    );

    expect(screen.getByLabelText(/Cache Quota Limit/i)).toHaveAttribute('type', 'range');
    expect(screen.getByLabelText(/Cache Storage Location/i)).toHaveAttribute('readonly');
    expect(screen.getByLabelText(/Destination Backup File Path/i)).toHaveAttribute('readonly');
    expect(screen.getByLabelText(/Backup ZIP Archive Location/i)).toHaveAttribute('readonly');
  });

  it('Onboarding components expose accessible names for passphrase, sliders, select, and relay URL', () => {
    const onFinish = vi.fn();
    const onBack = vi.fn();

    const { unmount } = render(<CredentialsStep onComplete={vi.fn()} />);
    expect(screen.getByLabelText(/Passphrase \/ Network Secret/i)).toBeInTheDocument();
    unmount();

    const { unmount: unmountSimple } = render(
      <OnboardingSimple onFinish={onFinish} onBackToModeSelect={onBack} />
    );
    fireEvent.click(screen.getByRole('button', { name: /Continue/i }));
    expect(screen.getByLabelText(/Cache Size/i)).toHaveAttribute('type', 'range');
    unmountSimple();

    render(<OnboardingAdvanced onFinish={onFinish} onBackToModeSelect={onBack} />);
    // Step 1 -> Step 2
    fireEvent.click(screen.getByRole('button', { name: /Continue/i }));
    expect(screen.getByLabelText(/Allocated Space/i)).toHaveAttribute('type', 'range');

    // Step 2 -> Step 3 -> Step 4
    fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    expect(screen.getByLabelText(/Background Seeding Speed Limit/i).tagName).toBe('SELECT');

    // Step 4 -> Step 5
    fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    const relayInput = screen.getByLabelText(/Relay Server URL/i);
    expect(relayInput).toBeInTheDocument();
    expect(relayInput.getAttribute('aria-describedby')).toBeTruthy();
  });

  it('Explorer FileRow, ZipImportModal, and SecurityDetailsModal expose accessible names', () => {
    const file: FileEntry = {
      name: 'Lecture1.pdf',
      hash: 'hash1234',
      size_bytes: 2048,
      is_dir: false,
      sync_state: 'cached',
    };

    render(
      <div>
        <FileRow
          file={file}
          onClick={vi.fn()}
          onPin={vi.fn()}
          onUnpin={vi.fn()}
          onDownload={vi.fn()}
          onPreview={vi.fn()}
          onToggleStar={vi.fn()}
          onRate={vi.fn()}
        />
        <ZipImportModal
          isOpen
          file={{ name: 'slides.zip', size_bytes: 1024 }}
          targetFolder=""
          onUnpack={vi.fn()}
          onUploadAsZip={vi.fn()}
          onCancel={vi.fn()}
        />
        <SecurityDetailsModal isOpen file={file} onClose={vi.fn()} />
      </div>
    );

    const moreBtn = screen.getByRole('button', { name: 'Actions for Lecture1.pdf' });
    expect(moreBtn.querySelector('svg')).toHaveAttribute('aria-hidden', 'true');
    expect(screen.getByRole('button', { name: 'Star Lecture1.pdf' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Rate Lecture1.pdf helpful (+1)' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Rate Lecture1.pdf low quality (-1)' })).toBeInTheDocument();

    expect(screen.getByRole('button', { name: 'Close ZIP import dialog' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Close security details' })).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /Submit your own report/i }));
    expect(screen.getByLabelText(/Add your security report/i).tagName).toBe('TEXTAREA');
  });

  it('MarkdownEditor and PdfViewer expose accessible names for textarea and toolbar buttons', () => {
    render(
      <div>
        <MarkdownEditor initialContent="# Hello" />
        <PdfViewer data={null} />
      </div>
    );

    expect(screen.getByLabelText(/Markdown note editor/i).tagName).toBe('TEXTAREA');
    expect(screen.getByRole('button', { name: 'Previous page' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Next page' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Zoom out' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Zoom in' })).toBeInTheDocument();
  });

  it('App shell exposes accessible names for search bar, header icon buttons, and Add Filter modal', async () => {
    render(<App />);

    const searchInput = await screen.findByLabelText(/Search workspace files and hashes/i);
    expect(searchInput).toBeInTheDocument();

    expect(screen.getByRole('button', { name: /Refresh Swarm Catalog/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Application Settings/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Quit or Minimize P2P Workspace/i })).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /Add/i }));
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /Close custom filter dialog/i })).toBeInTheDocument();
    });
    expect(screen.getByLabelText(/Filter Label/i)).toBeInTheDocument();
    const extInput = screen.getByLabelText(/File Extensions or Keywords/i);
    expect(extInput).toBeInTheDocument();
    expect(extInput.getAttribute('aria-describedby')).toBeTruthy();
  });
});
