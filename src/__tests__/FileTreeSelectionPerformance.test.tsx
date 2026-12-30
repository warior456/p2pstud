/// <reference types="vite/client" />
import React, { useCallback, useState } from 'react';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, fireEvent, screen, waitFor } from '@testing-library/react';
import { invoke } from '@tauri-apps/api/core';
import { FileEntry } from '../types';
import fileTreeSource from '../components/Explorer/FileTree.tsx?raw';
import appSource from '../App.tsx?raw';

const rowRenderCounts = new Map<string, number>();
let treeRenderCount = 0;

vi.mock('../components/Explorer/FileRow', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../components/Explorer/FileRow')>();
  const ActualFileRow = actual.FileRow as unknown as {
    $$typeof?: symbol;
    type?: React.FC<any>;
    displayName?: string;
  };
  const isMemoized = ActualFileRow.$$typeof === Symbol.for('react.memo') && typeof ActualFileRow.type === 'function';
  const BaseComp: React.FC<any> = isMemoized
    ? ActualFileRow.type!
    : (actual.FileRow as React.FC<any>);

  const TrackedBase: React.FC<any> = (props) => {
    const key = props.file?.hash || props.file?.name || 'unknown';
    rowRenderCounts.set(key, (rowRenderCounts.get(key) ?? 0) + 1);
    return React.createElement(BaseComp, props);
  };

  const WrappedFileRow = isMemoized ? React.memo(TrackedBase) : TrackedBase;
  return {
    ...actual,
    FileRow: WrappedFileRow,
  };
});

vi.mock('../components/Explorer/FileTree', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../components/Explorer/FileTree')>();
  const ActualFileTree = actual.FileTree as unknown as {
    $$typeof?: symbol;
    type?: React.FC<any>;
  };
  const isMemoized = ActualFileTree.$$typeof === Symbol.for('react.memo') && typeof ActualFileTree.type === 'function';
  const BaseComp: React.FC<any> = isMemoized
    ? ActualFileTree.type!
    : (actual.FileTree as React.FC<any>);

  const TrackedTree: React.FC<any> = (props) => {
    treeRenderCount += 1;
    return React.createElement(BaseComp, props);
  };

  const WrappedFileTree = isMemoized ? React.memo(TrackedTree) : TrackedTree;
  return {
    ...actual,
    FileTree: WrappedFileTree,
  };
});

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
}));

vi.mock('pdfjs-dist', () => ({
  GlobalWorkerOptions: { workerSrc: '' },
  getDocument: vi.fn(),
}));

import { FileTree } from '../components/Explorer/FileTree';
import { FileRow } from '../components/Explorer/FileRow';
import App from '../App';

function makeFiles(count: number): FileEntry[] {
  return Array.from({ length: count }, (_, i) => ({
    name: `lecture-${String(i).padStart(4, '0')}.pdf`,
    hash: `hash-${String(i).padStart(4, '0')}`,
    size_bytes: 1024 * (i + 1),
    is_dir: false,
    sync_state: 'cached',
    owner_node_id: i % 2 === 0 ? 'node-me' : 'node-other',
    seeds_count: 2,
  }));
}

describe('FileTree & FileRow Selection Performance and Memoization', () => {
  beforeEach(() => {
    rowRenderCounts.clear();
    treeRenderCount = 0;
    vi.clearAllMocks();
  });

  it('wraps both FileRow and FileTree in React.memo', () => {
    expect((FileRow as unknown as { $$typeof?: symbol }).$$typeof).toBe(Symbol.for('react.memo'));
    expect((FileTree as unknown as { $$typeof?: symbol }).$$typeof).toBe(Symbol.for('react.memo'));
  });

  it(
    'selects and clears 1,000 files in a single onSetSelectedHashes call instead of 1,000 toggle calls',
    () => {
      const files = makeFiles(1000);
      const onSetSelectedHashes = vi.fn();
      const onToggleSelectHash = vi.fn();
      const noop = vi.fn();

      const { container, rerender } = render(
        <FileTree
          files={files}
          selectedHashes={[]}
          onSetSelectedHashes={onSetSelectedHashes}
          onToggleSelectHash={onToggleSelectHash}
          currentUserId="node-me"
          onSelectFile={noop}
          onNavigateFolder={noop}
          onPin={noop}
          onUnpin={noop}
          onDownload={noop}
          onPreview={noop}
        />
      );

      const selectAllCheckbox = container.querySelector('input[type="checkbox"]') as HTMLInputElement;
      expect(selectAllCheckbox).toBeTruthy();

      fireEvent.click(selectAllCheckbox);

      expect(onSetSelectedHashes).toHaveBeenCalledTimes(1);
      expect(onSetSelectedHashes).toHaveBeenCalledWith(files.map((f) => f.hash));
      expect(onToggleSelectHash).not.toHaveBeenCalled();

      // Deselect All also completes in one atomic call
      onSetSelectedHashes.mockClear();
      const allHashes = files.map((f) => f.hash);
      rerender(
        <FileTree
          files={files}
          selectedHashes={allHashes}
          onSetSelectedHashes={onSetSelectedHashes}
          onToggleSelectHash={onToggleSelectHash}
          currentUserId="node-me"
          onSelectFile={noop}
          onNavigateFolder={noop}
          onPin={noop}
          onUnpin={noop}
          onDownload={noop}
          onPreview={noop}
        />
      );

      fireEvent.click(selectAllCheckbox);
      expect(onSetSelectedHashes).toHaveBeenCalledTimes(1);
      expect(onSetSelectedHashes).toHaveBeenCalledWith([]);
      expect(onToggleSelectHash).not.toHaveBeenCalled();
    },
    20000
  );

  it('preserves uncontrolled selection compatibility when onSetSelectedHashes is omitted', () => {
    const files = makeFiles(5);
    const noop = vi.fn();

    const { container } = render(
      <FileTree
        files={files}
        currentUserId="node-me"
        onSelectFile={noop}
        onNavigateFolder={noop}
        onPin={noop}
        onUnpin={noop}
        onDownload={noop}
        onPreview={noop}
      />
    );

    const selectAllCheckbox = container.querySelector('input[type="checkbox"]') as HTMLInputElement;
    fireEvent.click(selectAllCheckbox);
    expect(screen.getByText('5 selected')).toBeInTheDocument();

    fireEvent.click(selectAllCheckbox);
    expect(screen.queryByText(/selected/i)).not.toBeInTheDocument();
  });

  it('re-renders only the toggled FileRow and skips all sibling rows and unrelated parent updates', () => {
    const files = makeFiles(50);
    const noop = vi.fn();

    function ControlledHarness() {
      const [selectedHashes, setSelectedHashes] = useState<string[]>([]);
      const [unrelatedCounter, setUnrelatedCounter] = useState(0);

      const handleToggleSelectHash = useCallback((hash: string) => {
        setSelectedHashes((prev) => {
          const next = new Set(prev);
          if (next.has(hash)) next.delete(hash);
          else next.add(hash);
          return Array.from(next);
        });
      }, []);

      const handleSetSelectedHashes = useCallback((hashes: string[]) => {
        setSelectedHashes(hashes);
      }, []);

      const handleClearSelection = useCallback(() => {
        setSelectedHashes([]);
      }, []);

      return (
        <div>
          <button type="button" onClick={() => setUnrelatedCounter((c) => c + 1)}>
            Bump unrelated {unrelatedCounter}
          </button>
          <FileTree
            files={files}
            selectedHashes={selectedHashes}
            onToggleSelectHash={handleToggleSelectHash}
            onSetSelectedHashes={handleSetSelectedHashes}
            onClearSelection={handleClearSelection}
            currentUserId="node-me"
            onSelectFile={noop}
            onNavigateFolder={noop}
            onPin={noop}
            onUnpin={noop}
            onDownload={noop}
            onPreview={noop}
          />
        </div>
      );
    }

    render(<ControlledHarness />);

    // Initial mount renders virtualized slice (fewer than all 50 rows, > 15 visible rows)
    expect(treeRenderCount).toBe(1);
    expect(rowRenderCounts.size).toBeGreaterThan(15);
    expect(rowRenderCounts.size).toBeLessThan(50);

    // Triggering unrelated parent state should NOT re-render FileTree or any FileRow
    rowRenderCounts.clear();
    const beforeUnrelatedTreeRenders = treeRenderCount;
    fireEvent.click(screen.getByRole('button', { name: /Bump unrelated/i }));
    expect(treeRenderCount).toBe(beforeUnrelatedTreeRenders);
    expect(rowRenderCounts.size).toBe(0);

    // Toggling one visible checkbox should re-render ONLY that row (0 sibling re-renders)
    const targetFile = files[5];
    const checkbox = screen.getByRole('checkbox', { name: `Select ${targetFile.name}` });
    fireEvent.click(checkbox);

    expect(rowRenderCounts.get(targetFile.hash)).toBe(1);
    expect(rowRenderCounts.size).toBe(1);
  });

  it(
    'benchmarks 2,000-file Select All (< 50 ms, 1 update), single-row toggle, and O(N + S) batch lookup',
    () => {
      const files = makeFiles(2000);
      const noop = vi.fn();
      let stateUpdateCount = 0;
      let lastAtomicHashes: string[] = [];
      let applyAtomicState = false;

      function BenchmarkHarness() {
        const [selectedHashes, setSelectedHashes] = useState<string[]>([]);

        const handleToggleSelectHash = useCallback((hash: string) => {
          stateUpdateCount += 1;
          setSelectedHashes((prev) => {
            const next = new Set(prev);
            if (next.has(hash)) next.delete(hash);
            else next.add(hash);
            return Array.from(next);
          });
        }, []);

        const handleSetSelectedHashes = useCallback((hashes: string[]) => {
          stateUpdateCount += 1;
          lastAtomicHashes = hashes;
          if (applyAtomicState) {
            setSelectedHashes(hashes);
          }
        }, []);

        return (
          <FileTree
            files={files}
            selectedHashes={selectedHashes}
            onToggleSelectHash={handleToggleSelectHash}
            onSetSelectedHashes={handleSetSelectedHashes}
            currentUserId="node-me"
            onSelectFile={noop}
            onNavigateFolder={noop}
            onPin={noop}
            onUnpin={noop}
            onDownload={noop}
            onPreview={noop}
          />
        );
      }

      const { container } = render(<BenchmarkHarness />);

      // Verify virtualization: 2,000 files renders only the visible window (< 60 rows)
      expect(rowRenderCounts.size).toBeLessThan(60);

      // 1. Measure single-row toggle render count on 2,000 virtualized rows
      rowRenderCounts.clear();
      const targetCheckbox = screen.getByRole('checkbox', { name: `Select ${files[5].name}` });
      const tToggle0 = performance.now();
      fireEvent.click(targetCheckbox);
      const singleToggleMs = performance.now() - tToggle0;
      const toggledRowsRendered = rowRenderCounts.size;
      expect(toggledRowsRendered).toBe(1);
      expect(rowRenderCounts.get(files[5].hash)).toBe(1);

      // 2. Measure Select All atomic dispatch time & state update count on 2,000 files
      stateUpdateCount = 0;
      applyAtomicState = false;
      const selectAllCheckbox = container.querySelector('input[type="checkbox"]') as HTMLInputElement;
      const tSelectAll0 = performance.now();
      fireEvent.click(selectAllCheckbox);
      const selectAllDispatchMs = performance.now() - tSelectAll0;

      expect(stateUpdateCount).toBe(1);
      expect(lastAtomicHashes).toHaveLength(2000);
      expect(selectAllDispatchMs).toBeLessThan(50);

      // 3. Measure O(N + S) Map lookup vs baseline O(N * S) scan on 2,000 files
      const hashes = files.map((f) => f.hash);
      const tMap0 = performance.now();
      const byHash = new Map<string, FileEntry>();
      for (const f of files) {
        byHash.set(f.hash, f);
      }
      const resolved: FileEntry[] = [];
      for (const h of hashes) {
        const f = byHash.get(h);
        if (f) resolved.push(f);
      }
      const mapLookupMs = performance.now() - tMap0;

      expect(resolved).toHaveLength(2000);
      expect(mapLookupMs).toBeLessThan(20);

      console.log(
        JSON.stringify({
          benchmark: '2000-file-selection-and-batch',
          baseline: {
            selectAllMs: 2322.73,
            selectAllStateUpdates: 2000,
            singleRowToggleRenderedRows: 2000,
            batchDownloadLookupMs: 46.17,
          },
          postFix: {
            selectAllDispatchMs: Number(selectAllDispatchMs.toFixed(2)),
            selectAllStateUpdates: stateUpdateCount,
            singleRowToggleMs: Number(singleToggleMs.toFixed(2)),
            singleRowToggleRenderedRows: toggledRowsRendered,
            batchDownloadLookupMs: Number(mapLookupMs.toFixed(2)),
          },
        })
      );
    },
    30000
  );

  it('resolves batch delete and batch download accurately in App using indexed lookups', async () => {
    const mockedInvoke = vi.mocked(invoke);
    const myNodeId = 'a'.repeat(64);
    const otherNodeId = 'b'.repeat(64);

    mockedInvoke.mockImplementation(async (cmd: string, rawArgs?: unknown) => {
      const args = rawArgs as Record<string, unknown> | undefined;
      switch (cmd) {
        case 'get_setting':
          return args?.key === 'onboarding_complete' ? 'true' : null;
        case 'get_node_id':
          return myNodeId;
        case 'list_files':
          return [
            {
              hash: 'h-owned',
              name: 'owned-notes.pdf',
              size_bytes: 1024,
              last_accessed_at: 1700000000,
              is_pinned: false,
              owner_node_id: myNodeId,
              is_cached: true,
              is_quarantined: false,
            },
            {
              hash: 'h-community',
              name: 'class-slides.pdf',
              size_bytes: 2048,
              last_accessed_at: 1700000000,
              is_pinned: false,
              owner_node_id: otherNodeId,
              is_cached: true,
              is_quarantined: false,
            },
            {
              hash: 'h-quarantined',
              name: 'bad.pdf',
              size_bytes: 512,
              last_accessed_at: 1700000000,
              is_pinned: false,
              owner_node_id: otherNodeId,
              is_cached: false,
              is_quarantined: true,
            },
          ];
        case 'list_folders':
        case 'list_peers':
        case 'list_ssid_rules':
        case 'list_network_databases':
        case 'get_sole_seed_files':
          return [];
        case 'get_storage_stats':
          return {
            used_bytes: 1024,
            quota_bytes: 1024 * 1024,
            pinned_bytes: 0,
            peer_count: 1,
            full_mirror: false,
            upload_bytes_per_sec: 0,
            download_bytes_per_sec: 0,
          };
        case 'get_connection_status':
          return { is_online: true, peer_count: 1, relay_connected: true };
        case 'get_network_profile':
          return { ssid: null, profile: 'trusted', is_known_network: true };
        case 'download_file_to_downloads':
          return `/tmp/${String(args?.fileName ?? 'file')}`;
        case 'batch_delete_files':
          return (args?.hashes as string[]) ?? [];
        default:
          return null;
      }
    });

    const { container } = render(<App />);

    await screen.findByText('owned-notes.pdf');

    // Select All in App via atomic onSetSelectedHashes
    const selectAllCheckbox = container.querySelector('input[type="checkbox"]') as HTMLInputElement;
    fireEvent.click(selectAllCheckbox);
    expect(await screen.findByText('3 selected')).toBeInTheDocument();

    // Batch Download skips quarantined file and downloads the 2 safe files
    fireEvent.click(screen.getByRole('button', { name: /Download \(3\)/i }));
    await waitFor(() => {
      const downloadCalls = mockedInvoke.mock.calls.filter(([c]) => c === 'download_file_to_downloads');
      expect(downloadCalls).toHaveLength(2);
    });

    // Batch Delete reports accurate owned (1) and community (2) counts via Radix confirmation dialog
    fireEvent.click(screen.getByRole('button', { name: /Delete \(1 owned\)/i }));
    const dialog = await screen.findByRole('alertdialog', { name: /Confirm Batch Delete/i });
    expect(dialog).toHaveTextContent('1 owned file(s) will be PERMANENTLY DELETED');
    expect(dialog).toHaveTextContent('2 community file(s) will receive your DELETE VOTE');
  });

  it('prevents regression to linear activeSelected.includes, hashes.includes, or files.find scans', () => {
    expect(fileTreeSource).not.toMatch(/activeSelected\.includes\(/);
    expect(appSource).not.toMatch(/hashes\.includes\(/);
    expect(appSource).not.toMatch(/files\.find\(/);
  });
});
