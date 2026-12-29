import { describe, it, expect } from 'vitest';
import { toggleSelectionHash } from '../utils/selection';

describe('toggleSelectionHash', () => {
  it('adds a hash to an empty selection', () => {
    expect(toggleSelectionHash([], 'hash-a')).toEqual(['hash-a']);
  });

  it('appends a new hash while preserving existing order', () => {
    const prev = ['hash-a', 'hash-b'];
    const next = toggleSelectionHash(prev, 'hash-c');
    expect(next).toEqual(['hash-a', 'hash-b', 'hash-c']);
    expect(prev).toEqual(['hash-a', 'hash-b']);
    expect(next).not.toBe(prev);
  });

  it('removes an existing hash while preserving order of remaining hashes', () => {
    const prev = ['hash-a', 'hash-b', 'hash-c'];
    const next = toggleSelectionHash(prev, 'hash-b');
    expect(next).toEqual(['hash-a', 'hash-c']);
    expect(prev).toEqual(['hash-a', 'hash-b', 'hash-c']);
    expect(next).not.toBe(prev);
  });

  it('returns an empty array when removing the last selected hash', () => {
    expect(toggleSelectionHash(['hash-a'], 'hash-a')).toEqual([]);
  });

  it('deduplicates pre-existing duplicate hashes in the input', () => {
    expect(toggleSelectionHash(['hash-a', 'hash-a', 'hash-b'], 'hash-c')).toEqual([
      'hash-a',
      'hash-b',
      'hash-c',
    ]);
    expect(toggleSelectionHash(['hash-a', 'hash-a', 'hash-b'], 'hash-a')).toEqual(['hash-b']);
  });
});
