import { describe, it, expect } from 'vitest';
import {
  areShallowEqual,
  areStringArraysEqual,
  areArraysEqual,
  areFileEntryEqual,
  areFileEntriesEqual,
} from '../utils/equality';
import type { FileEntry } from '../types';

function createBaseFileEntry(): FileEntry {
  return {
    name: 'courses/cs101/lecture1.pdf',
    hash: 'a'.repeat(64),
    size_bytes: 4096,
    is_dir: false,
    sync_state: 'cached',
    download_progress: 100,
    owner_node_id: '1'.repeat(64),
    last_accessed_at: 1700000000,
    delete_votes: ['peer-a', 'peer-b'],
    keep_votes: ['peer-c'],
    deletion_scheduled_at: 1700086400,
    seeds_count: 3,
    item_count: 0,
    is_quarantined: false,
    quarantine_expires_at: null,
    quarantine_report_count: 0,
    upvotes: 5,
    downvotes: 1,
    net_rating: 4,
    is_starred: false,
  };
}

describe('equality utilities', () => {
  describe('areShallowEqual', () => {
    it('returns true for identical references and matching null/undefined values', () => {
      const obj = { a: 1, b: 'two' };
      expect(areShallowEqual(obj, obj)).toBe(true);
      expect(areShallowEqual(null, null)).toBe(true);
      expect(areShallowEqual(undefined, undefined)).toBe(true);
    });

    it('returns false when only one argument is null or undefined', () => {
      expect(areShallowEqual({ a: 1 }, null)).toBe(false);
      expect(areShallowEqual(null, { a: 1 })).toBe(false);
      expect(areShallowEqual({ a: 1 }, undefined)).toBe(false);
      expect(areShallowEqual(null, undefined)).toBe(false);
    });

    it('compares own enumerable keys using Object.is', () => {
      expect(areShallowEqual({ a: 1, b: 'x', c: NaN }, { a: 1, b: 'x', c: NaN })).toBe(true);
      expect(areShallowEqual({ a: 0 }, { a: -0 })).toBe(false);
      expect(areShallowEqual({ a: 1, b: 2 }, { a: 1, b: 3 })).toBe(false);
      expect(areShallowEqual({ a: 1 }, { a: 1, b: undefined })).toBe(false);
      expect(
        areShallowEqual(
          { a: 1, b: undefined } as Record<string, unknown>,
          { a: 1, c: undefined } as Record<string, unknown>
        )
      ).toBe(false);
    });
  });

  describe('areStringArraysEqual', () => {
    it('returns true for identical references, matching undefined, and equal contents', () => {
      const arr = ['alpha', 'beta'];
      expect(areStringArraysEqual(arr, arr)).toBe(true);
      expect(areStringArraysEqual(undefined, undefined)).toBe(true);
      expect(areStringArraysEqual([], [])).toBe(true);
      expect(areStringArraysEqual(['alpha', 'beta'], ['alpha', 'beta'])).toBe(true);
    });

    it('returns false for undefined mismatches, length changes, value changes, and order changes', () => {
      expect(areStringArraysEqual(undefined, [])).toBe(false);
      expect(areStringArraysEqual([], undefined)).toBe(false);
      expect(areStringArraysEqual(['a'], ['a', 'b'])).toBe(false);
      expect(areStringArraysEqual(['a', 'b'], ['a', 'c'])).toBe(false);
      expect(areStringArraysEqual(['a', 'b'], ['b', 'a'])).toBe(false);
    });
  });

  describe('areArraysEqual', () => {
    it('returns true for identical references and element-wise equal arrays', () => {
      const list = [{ id: 1 }, { id: 2 }];
      expect(areArraysEqual(list, list, (x, y) => x.id === y.id)).toBe(true);
      expect(
        areArraysEqual([{ id: 1 }, { id: 2 }], [{ id: 1 }, { id: 2 }], (x, y) => x.id === y.id)
      ).toBe(true);
    });

    it('returns false on length, order, or item inequality', () => {
      const eq = (x: { id: number }, y: { id: number }) => x.id === y.id;
      expect(areArraysEqual([{ id: 1 }], [{ id: 1 }, { id: 2 }], eq)).toBe(false);
      expect(areArraysEqual([{ id: 1 }, { id: 2 }], [{ id: 2 }, { id: 1 }], eq)).toBe(false);
      expect(areArraysEqual([{ id: 1 }, { id: 2 }], [{ id: 1 }, { id: 3 }], eq)).toBe(false);
    });
  });

  describe('areFileEntryEqual', () => {
    it('returns true for identical references and deep-equal copies', () => {
      const base = createBaseFileEntry();
      const clone: FileEntry = {
        ...base,
        delete_votes: [...(base.delete_votes ?? [])],
        keep_votes: [...(base.keep_votes ?? [])],
      };
      expect(areFileEntryEqual(base, base)).toBe(true);
      expect(areFileEntryEqual(base, clone)).toBe(true);
    });

    // Compile-time exhaustive map over every key in FileEntry so adding a new field
    // to src/types.ts requires verifying it is covered by areFileEntryEqual.
    const singleFieldMutations: Record<keyof FileEntry, Partial<FileEntry>> = {
      name: { name: 'courses/cs101/lecture2.pdf' },
      hash: { hash: 'b'.repeat(64) },
      size_bytes: { size_bytes: 8192 },
      is_dir: { is_dir: true },
      sync_state: { sync_state: 'pinned' },
      download_progress: { download_progress: 50 },
      owner_node_id: { owner_node_id: '2'.repeat(64) },
      last_accessed_at: { last_accessed_at: 1700000999 },
      delete_votes: { delete_votes: ['peer-a', 'peer-x'] },
      keep_votes: { keep_votes: ['peer-c', 'peer-d'] },
      deletion_scheduled_at: { deletion_scheduled_at: 1700099999 },
      seeds_count: { seeds_count: 1 },
      item_count: { item_count: 4 },
      is_quarantined: { is_quarantined: true },
      quarantine_expires_at: { quarantine_expires_at: 1700500000 },
      quarantine_report_count: { quarantine_report_count: 2 },
      upvotes: { upvotes: 6 },
      downvotes: { downvotes: 2 },
      net_rating: { net_rating: 3 },
      user_rating: { user_rating: 1 },
      is_starred: { is_starred: true },
    };

    it.each(Object.entries(singleFieldMutations) as [keyof FileEntry, Partial<FileEntry>][])(
      'returns false when FileEntry.%s changes',
      (_field, patch) => {
        const base = createBaseFileEntry();
        const mutated: FileEntry = { ...base, ...patch };
        expect(areFileEntryEqual(base, mutated)).toBe(false);
      }
    );

    it('detects order and length changes in delete_votes and keep_votes', () => {
      const base = createBaseFileEntry();
      expect(
        areFileEntryEqual(base, { ...base, delete_votes: ['peer-b', 'peer-a'] })
      ).toBe(false);
      expect(
        areFileEntryEqual(base, { ...base, delete_votes: ['peer-a'] })
      ).toBe(false);
      expect(
        areFileEntryEqual(base, { ...base, delete_votes: undefined })
      ).toBe(false);
      expect(
        areFileEntryEqual(base, { ...base, keep_votes: [] })
      ).toBe(false);
    });
  });

  describe('areFileEntriesEqual', () => {
    it('returns true for equal arrays of FileEntry items', () => {
      const first = createBaseFileEntry();
      const second: FileEntry = { ...createBaseFileEntry(), name: 'notes.md', hash: 'c'.repeat(64) };
      expect(
        areFileEntriesEqual(
          [first, second],
          [
            { ...first, delete_votes: [...(first.delete_votes ?? [])], keep_votes: [...(first.keep_votes ?? [])] },
            { ...second, delete_votes: [...(second.delete_votes ?? [])], keep_votes: [...(second.keep_votes ?? [])] },
          ]
        )
      ).toBe(true);
    });

    it('detects length changes, order changes, and single-field mutations', () => {
      const first = createBaseFileEntry();
      const second: FileEntry = { ...createBaseFileEntry(), name: 'notes.md', hash: 'c'.repeat(64) };

      expect(areFileEntriesEqual([first], [first, second])).toBe(false);
      expect(areFileEntriesEqual([first, second], [second, first])).toBe(false);
      expect(
        areFileEntriesEqual([first, second], [first, { ...second, is_starred: true }])
      ).toBe(false);
    });
  });
});
