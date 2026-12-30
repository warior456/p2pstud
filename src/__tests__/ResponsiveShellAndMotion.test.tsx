import ts from 'typescript';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import App from '../App';
import { TelemetryBar } from '../components/Footer/TelemetryBar';
import { setupTauriMock } from './test-utils/tauriMock';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(),
}));

describe('Responsive drawer shell, skip link, and global reduced motion', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    document.documentElement.removeAttribute('data-reduce-motion');
    setupTauriMock();
  });

  afterEach(() => {
    document.documentElement.removeAttribute('data-reduce-motion');
    vi.restoreAllMocks();
  });

  it('reveals Skip to main content on first Tab press and moves focus to <main id="main-content">', async () => {
    const user = userEvent.setup();
    render(<App />);

    const skipLink = await screen.findByRole('link', { name: /Skip to main content/i });
    expect(skipLink).toHaveAttribute('href', '#main-content');
    expect(skipLink).toHaveClass('sr-only', 'focus:not-sr-only');

    await user.tab();
    expect(skipLink).toHaveFocus();

    await user.click(skipLink);
    const main = screen.getByRole('main');
    expect(main).toHaveAttribute('id', 'main-content');
    expect(main).toHaveAttribute('tabindex', '-1');
    expect(main).toHaveFocus();
  });

  it('wraps sidebar links in a Workspace navigation landmark and exposes responsive drawer controls', async () => {
    const user = userEvent.setup();
    render(<App />);

    const nav = await screen.findByRole('navigation', { name: 'Workspace navigation' });
    expect(nav).toBeInTheDocument();

    const menuButton = screen.getByRole('button', { name: /Open workspace navigation/i });
    expect(menuButton).toHaveAttribute('aria-expanded', 'false');
    expect(menuButton).toHaveAttribute('aria-controls', 'workspace-navigation-drawer');

    const drawer = document.getElementById('workspace-navigation-drawer');
    expect(drawer).toBeInTheDocument();
    expect(drawer).toHaveClass('hidden', 'md:flex');

    // Open drawer (Radix modal Dialog)
    await user.click(menuButton);
    expect(menuButton).toHaveAttribute('aria-expanded', 'true');
    const openDrawer = document.getElementById('workspace-navigation-drawer');
    expect(openDrawer).toHaveClass('fixed', 'flex');
    expect(openDrawer).toHaveAttribute('role', 'dialog');
    expect(openDrawer).toHaveAttribute('aria-modal', 'true');

    // Focus moves into the drawer (close button)
    const closeDrawerBtn = screen.getByRole('button', { name: /Close workspace navigation/i });
    expect(closeDrawerBtn).toHaveFocus();

    // Pressing Escape closes the drawer and restores focus to the menu toggle button
    await user.keyboard('{Escape}');
    await waitFor(() => {
      expect(menuButton).toHaveAttribute('aria-expanded', 'false');
      expect(menuButton).toHaveFocus();
    });
  });

  it('closes the narrow-viewport drawer on navigation item selection and restores focus to menu button', async () => {
    const user = userEvent.setup();
    render(<App />);

    const menuButton = await screen.findByRole('button', { name: /Open workspace navigation/i });
    await user.click(menuButton);
    expect(menuButton).toHaveAttribute('aria-expanded', 'true');

    // Select a quick filter inside the drawer
    const docsFilter = screen.getByRole('button', { name: /^Documents$/i });
    await user.click(docsFilter);

    await waitFor(() => {
      expect(menuButton).toHaveAttribute('aria-expanded', 'false');
      expect(menuButton).toHaveFocus();
    });
  });

  it('toggles Reduce motion switch, sets data-reduce-motion="true" on root, and persists to localStorage', async () => {
    const user = userEvent.setup();
    const { unmount } = render(<App />);

    const toggle = await screen.findByRole('switch', { name: /Reduce motion/i });
    expect(toggle).toHaveAttribute('aria-checked', 'false');
    expect(document.documentElement.getAttribute('data-reduce-motion')).toBeNull();

    await user.click(toggle);
    expect(toggle).toHaveAttribute('aria-checked', 'true');
    expect(document.documentElement.getAttribute('data-reduce-motion')).toBe('true');
    expect(localStorage.getItem('p2pstud_reduce_motion')).toBe('true');

    // Unmount and remount to verify persistence from localStorage
    unmount();
    document.documentElement.removeAttribute('data-reduce-motion');

    render(<App />);
    const persistedToggle = await screen.findByRole('switch', { name: /Reduce motion/i });
    expect(persistedToggle).toHaveAttribute('aria-checked', 'true');
    expect(document.documentElement.getAttribute('data-reduce-motion')).toBe('true');

    // Turn off again
    fireEvent.click(persistedToggle);
    expect(persistedToggle).toHaveAttribute('aria-checked', 'false');
    expect(document.documentElement.getAttribute('data-reduce-motion')).toBeNull();
    expect(localStorage.getItem('p2pstud_reduce_motion')).toBe('false');
  });

  it('renders header and TelemetryBar with flexible min-height and wrapping classes', async () => {
    render(<App />);
    const header = await screen.findByRole('banner');
    expect(header).toHaveClass('min-h-14', 'flex-wrap');
    expect(header).not.toHaveClass('h-14');

    const { container } = render(
      <TelemetryBar
        stats={{
          used_bytes: 0,
          quota_bytes: 5368709120,
          pinned_bytes: 0,
          peer_count: 2,
          full_mirror: false,
          upload_bytes_per_sec: 0,
          download_bytes_per_sec: 0,
        }}
      />
    );
    const footer = container.querySelector('footer');
    expect(footer).toHaveClass('min-h-9', 'flex-wrap');
    expect(footer).not.toHaveClass('h-9');
    expect(footer).not.toHaveClass('select-none');
  });

  it('removes global overflow: hidden and user-select: none from index.css and defines reduced-motion rules', () => {
    const repoRoot = ts.sys.getCurrentDirectory().replace(/\\/g, '/').replace(/\/+$/, '');
    const css = ts.sys.readFile(`${repoRoot}/src/index.css`, 'utf8') ?? '';

    const rootBlockMatch = css.match(/html,\s*body,\s*#root\s*\{([^}]*)\}/);
    expect(rootBlockMatch).not.toBeNull();
    const rootBlock = rootBlockMatch![1];
    expect(rootBlock).toContain('min-height: 100%');
    expect(rootBlock).not.toContain('overflow: hidden');
    expect(rootBlock).not.toContain('user-select: none');

    expect(css).toContain('@media (prefers-reduced-motion: reduce)');
    expect(css).toContain('[data-reduce-motion="true"]');
    expect(css).toContain('animation-name: none !important');
  });

  it('keeps the mobile navigation drawer open when pressing Escape while renaming a workspace', async () => {
    const user = userEvent.setup();
    setupTauriMock({
      handlers: {
        list_network_databases: () => [
          {
            db_file: 'private-cohort.db',
            network_secret: 'cohort-secret-123',
            label: 'CS Cohort',
            file_count: 4,
            seedable_file_count: 4,
            is_active: true,
            sync_enabled: true,
          },
        ],
      },
    });

    render(<App />);

    const menuButton = await screen.findByRole('button', { name: /Open workspace navigation/i });
    await user.click(menuButton);
    expect(menuButton).toHaveAttribute('aria-expanded', 'true');

    // Start renaming the private workspace inside the open drawer
    const renameBtn = await screen.findByRole('button', { name: /Rename workspace/i });
    await user.click(renameBtn);

    const renameInput = await screen.findByRole('textbox', { name: /Workspace name/i });
    await user.click(renameInput);
    expect(renameInput).toHaveFocus();

    // First Escape cancels rename ONLY and keeps the mobile nav drawer open
    await user.keyboard('{Escape}');
    await waitFor(() => {
      expect(screen.queryByRole('textbox', { name: /Workspace name/i })).not.toBeInTheDocument();
    });
    expect(menuButton).toHaveAttribute('aria-expanded', 'true');

    // Second Escape (no longer renaming) closes the mobile nav drawer
    await user.keyboard('{Escape}');
    await waitFor(() => {
      expect(menuButton).toHaveAttribute('aria-expanded', 'false');
    });
  });
});
