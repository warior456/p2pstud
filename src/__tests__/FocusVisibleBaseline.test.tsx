import ts from 'typescript';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn().mockResolvedValue(null),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn().mockResolvedValue(() => {}),
}));

import { CacheSlider } from '../components/Settings/CacheSlider';
import { BandwidthSettings } from '../components/Settings/BandwidthSettings';
import { OnboardingSimple } from '../components/Onboarding/OnboardingSimple';
import { CredentialsStep } from '../components/Onboarding/CredentialsStep';
import { MarkdownEditor } from '../components/Viewers/MarkdownEditor';

const REPO_ROOT = ts.sys.getCurrentDirectory().replace(/\\/g, '/').replace(/\/+$/, '');
const SRC_DIR = `${REPO_ROOT}/src`;

function readTextFile(filePath: string): string {
  const content = ts.sys.readFile(filePath, 'utf8');
  if (content === undefined) {
    throw new Error(`Failed to read file: ${filePath}`);
  }
  return content;
}

describe('Global :focus-visible baseline and shared focus utilities', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('defines two-color :focus-visible baseline and shared utilities in src/index.css', () => {
    const css = readTextFile(`${SRC_DIR}/index.css`);

    expect(css).toContain('--focus-ring-color:');
    expect(css).toContain('--focus-ring-contrast:');
    expect(css).toMatch(/@layer\s+base\s*\{[\s\S]*?:focus-visible\s*\{[\s\S]*?outline:\s*2px\s+solid\s+var\(--focus-ring-color\)/);
    expect(css).toMatch(/:focus-visible\s*\{[\s\S]*?outline-offset:\s*2px/);
    expect(css).toContain('.peer:focus-visible ~ .focus-ring-peer');
    expect(css).toContain('.focus-ring-inset:focus-visible');
    expect(css).toMatch(/\.focus-ring-inset:focus-visible\s*\{[\s\S]*?outline-offset:\s*-2px/);
  });

  it('has zero interactive controls suppressing focus indicators across src/', () => {
    const forbiddenPattern = /\b(focus:outline-none|peer-focus:outline-none|focus:outline-hidden|outline-hidden|focus:ring-0)\b/;
    // ModalDialog.tsx applies focus:outline-none only to the non-interactive <dialog tabIndex={-1}> container
    const allowlist = new Set(['components/Modals/ModalDialog.tsx']);
    const violations: string[] = [];

    const files = ts.sys.readDirectory(SRC_DIR, ['.ts', '.tsx'], ['__tests__']);
    for (const filePath of files) {
      const normalized = filePath.replace(/\\/g, '/');
      const relPath = normalized.startsWith(`${SRC_DIR}/`) ? normalized.slice(SRC_DIR.length + 1) : normalized;
      if (allowlist.has(relPath)) continue;

      const lines = readTextFile(filePath).split('\n');
      lines.forEach((line, idx) => {
        const match = line.match(forbiddenPattern);
        if (match) {
          violations.push(`${relPath}:${idx + 1} contains "${match[1]}"`);
        }
      });
    }

    expect(violations, violations.join('\n')).toEqual([]);
  });

  it('applies focus-ring-peer to the CacheSlider boot toggle and keeps read-only path input focusable', () => {
    render(<CacheSlider stats={null} />);

    const bootToggle = screen.getByRole('checkbox', { name: /start on system boot/i });
    expect(bootToggle.className).toContain('sr-only');
    expect(bootToggle.className).toContain('peer');

    const track = bootToggle.nextElementSibling as HTMLElement | null;
    expect(track).not.toBeNull();
    expect(track!.className).toContain('focus-ring-peer');
    expect(track!.className).not.toContain('peer-focus:outline-none');

    const pathInput = screen.getByLabelText(/cache storage location/i);
    expect(pathInput.className).not.toContain('focus:outline-none');
  });

  it('preserves focus-visible indicators on BandwidthSettings select, radios, and checkbox', () => {
    render(<BandwidthSettings />);

    const select = screen.getByRole('combobox');
    expect(select.className).not.toContain('focus:outline-none');

    for (const radio of screen.getAllByRole('radio')) {
      expect(radio.className).not.toContain('focus:ring-0');
    }

    const checkbox = screen.getByRole('checkbox');
    expect(checkbox.className).not.toContain('focus:ring-0');
  });

  it('preserves focus-visible indicators on dark Onboarding controls', () => {
    const { unmount } = render(<CredentialsStep onComplete={vi.fn()} />);
    const passphraseInput = screen.getByLabelText(/passphrase/i);
    expect(passphraseInput.className).not.toContain('focus:outline-none');
    unmount();

    render(<OnboardingSimple onFinish={vi.fn()} onBackToModeSelect={vi.fn()} />);
    // Advance from passphrase step to quota step
    fireEvent.click(screen.getByRole('button', { name: /continue/i }));
    const fullMirrorCheckbox = screen.getByRole('checkbox', { name: /full mirror mode/i });
    expect(fullMirrorCheckbox.className).not.toContain('focus:ring-0');
  });

  it('applies focus-ring-inset to MarkdownEditor split-pane textarea and preview', () => {
    render(<MarkdownEditor initialContent="# Notes" />);

    const textarea = screen.getByRole('textbox', { name: 'Markdown note editor' });
    expect(textarea.className).toContain('focus-ring-inset');
    expect(textarea.className).not.toContain('focus:outline-none');
    expect(textarea.className).not.toContain('focus:ring-0');

    const preview = screen.getByRole('region', { name: 'Markdown preview' });
    expect(preview.className).toContain('focus-ring-inset');
    expect(preview.className).not.toContain('focus:outline-none');
  });
});
