import { describe, it, expect } from 'vitest';
import { formatBytes, formatSpeed, formatGigabytes } from '../utils/formatters';

describe('formatBytes', () => {
  it('returns "0 B" for zero and negative values', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(-1)).toBe('0 B');
    expect(formatBytes(-1024)).toBe('0 B');
  });

  it('formats byte and sub-megabyte values with default 1-decimal precision and strips trailing zeros', () => {
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(1024)).toBe('1 KB');
    expect(formatBytes(1536)).toBe('1.5 KB');
    expect(formatBytes(500 * 1024)).toBe('500 KB');
  });

  it('formats megabyte, gigabyte, and terabyte values', () => {
    expect(formatBytes(1024 * 1024)).toBe('1 MB');
    expect(formatBytes(2.5 * 1024 * 1024)).toBe('2.5 MB');
    expect(formatBytes(1024 ** 3)).toBe('1 GB');
    expect(formatBytes(1.25 * 1024 ** 3)).toBe('1.3 GB');
    expect(formatBytes(1024 ** 4)).toBe('1 TB');
  });

  it('supports custom decimal precision while stripping trailing zeros', () => {
    expect(formatBytes(1587, 2)).toBe('1.55 KB');
    expect(formatBytes(1.25 * 1024 ** 3, 2)).toBe('1.25 GB');
    expect(formatBytes(1024 * 1024, 2)).toBe('1 MB');
    expect(formatBytes(1536, 0)).toBe('2 KB');
  });
});

describe('formatSpeed', () => {
  it('returns "0.0 KB/s" for undefined, zero, and negative values', () => {
    expect(formatSpeed(undefined)).toBe('0.0 KB/s');
    expect(formatSpeed(0)).toBe('0.0 KB/s');
    expect(formatSpeed(-512)).toBe('0.0 KB/s');
    expect(formatSpeed(undefined, 2)).toBe('0.0 KB/s');
  });

  it('formats sub-megabyte speeds as 1-decimal KB/s regardless of mbDecimals', () => {
    expect(formatSpeed(512)).toBe('0.5 KB/s');
    expect(formatSpeed(1024)).toBe('1.0 KB/s');
    expect(formatSpeed(512 * 1024)).toBe('512.0 KB/s');
    expect(formatSpeed(512 * 1024, 2)).toBe('512.0 KB/s');
  });

  it('formats megabyte and gigabyte-scale speeds as MB/s with default 1-decimal precision', () => {
    expect(formatSpeed(1024 * 1024)).toBe('1.0 MB/s');
    expect(formatSpeed(2.5 * 1024 * 1024)).toBe('2.5 MB/s');
    expect(formatSpeed(1024 ** 3)).toBe('1024.0 MB/s');
  });

  it('supports custom decimal precision for MB/s speeds', () => {
    expect(formatSpeed(1024 * 1024, 2)).toBe('1.00 MB/s');
    expect(formatSpeed(2.5 * 1024 * 1024, 2)).toBe('2.50 MB/s');
    expect(formatSpeed(1.234 * 1024 * 1024, 2)).toBe('1.23 MB/s');
  });
});

describe('formatGigabytes', () => {
  it('formats zero with fixed trailing decimals', () => {
    expect(formatGigabytes(0)).toBe('0.0');
    expect(formatGigabytes(0, 2)).toBe('0.00');
  });

  it('formats sub-gigabyte, gigabyte, and negative values with default 1-decimal precision', () => {
    expect(formatGigabytes(512 * 1024 * 1024)).toBe('0.5');
    expect(formatGigabytes(1024 ** 3)).toBe('1.0');
    expect(formatGigabytes(5 * 1024 ** 3)).toBe('5.0');
    expect(formatGigabytes(-(1024 ** 3))).toBe('-1.0');
  });

  it('supports custom decimal precision', () => {
    expect(formatGigabytes(1.25 * 1024 ** 3, 2)).toBe('1.25');
    expect(formatGigabytes(2.5 * 1024 ** 3, 2)).toBe('2.50');
    expect(formatGigabytes(1024 ** 3, 0)).toBe('1');
  });
});
