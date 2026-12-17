import { describe, it, expect, vi, beforeEach } from 'vitest';

const { invokeMock } = vi.hoisted(() => ({ invokeMock: vi.fn() }));

vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { readFileBytes } from '../utils/readFileBytes';

beforeEach(() => {
  invokeMock.mockReset();
});

describe('readFileBytes', () => {
  it('returns a Uint8Array view over the ArrayBuffer returned by read_file_bytes', async () => {
    const source = new Uint8Array([1, 2, 3, 255]);
    invokeMock.mockResolvedValue(source.buffer);

    const result = await readFileBytes('small-hash');

    expect(result).toBeInstanceOf(Uint8Array);
    expect(result.buffer).toBe(source.buffer);
    expect(Array.from(result)).toEqual([1, 2, 3, 255]);
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('read_file_bytes', { hash: 'small-hash' });
  });

  it('handles empty ArrayBuffer responses cleanly', async () => {
    invokeMock.mockResolvedValue(new ArrayBuffer(0));

    const result = await readFileBytes('empty-hash');

    expect(result).toBeInstanceOf(Uint8Array);
    expect(result.byteLength).toBe(0);
    expect(invokeMock).toHaveBeenCalledWith('read_file_bytes', { hash: 'empty-hash' });
  });

  it('handles multi-megabyte ArrayBuffer responses without chunking', async () => {
    const size = 16 * 1024 * 1024;
    const buffer = new ArrayBuffer(size);
    const view = new Uint8Array(buffer);
    view[0] = 0x25; // '%'
    view[1] = 0x50; // 'P'
    view[2] = 0x44; // 'D'
    view[3] = 0x46; // 'F'
    view[size - 1] = 0x7f;

    invokeMock.mockResolvedValue(buffer);

    const result = await readFileBytes('large-pdf-hash');

    expect(result).toBeInstanceOf(Uint8Array);
    expect(result.byteLength).toBe(size);
    expect(result.buffer).toBe(buffer);
    expect(result[0]).toBe(0x25);
    expect(result[3]).toBe(0x46);
    expect(result[size - 1]).toBe(0x7f);
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('read_file_bytes', { hash: 'large-pdf-hash' });
  });

  it('propagates backend security and storage errors', async () => {
    const securityError =
      'File is quarantined by community security consensus. Reading bytes is restricted.';
    invokeMock.mockRejectedValue(securityError);

    await expect(readFileBytes('quarantined-hash')).rejects.toBe(securityError);
    expect(invokeMock).toHaveBeenCalledWith('read_file_bytes', { hash: 'quarantined-hash' });
  });
});
