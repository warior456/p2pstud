import { describe, it, expect, vi, beforeEach } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { uploadFileBytes, importZipBytes } from '../utils/uploadBinaryIpc';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

describe('uploadBinaryIpc', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('sends raw ArrayBuffer/Uint8Array payloads to upload_file_bytes with percent-encoded x-file-name header and zero Array.from calls', async () => {
    vi.mocked(invoke).mockResolvedValueOnce('blake3-hash-1');
    const arrayFromSpy = vi.spyOn(Array, 'from');

    const bytes = new TextEncoder().encode('hello binary world');
    const buffer = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);

    const hash = await uploadFileBytes('CS101/Résumé + Notes.pdf', buffer);

    expect(hash).toBe('blake3-hash-1');
    expect(arrayFromSpy).not.toHaveBeenCalled();
    expect(invoke).toHaveBeenCalledTimes(1);

    const [cmd, body, options] = vi.mocked(invoke).mock.calls[0];
    expect(cmd).toBe('upload_file_bytes');
    expect(Object.prototype.toString.call(body)).toBe('[object ArrayBuffer]');
    expect(Array.isArray(body)).toBe(false);
    expect(new TextDecoder().decode(new Uint8Array(body as ArrayBuffer))).toBe('hello binary world');
    expect(options).toEqual({
      headers: {
        'x-file-name': encodeURIComponent('CS101/Résumé + Notes.pdf'),
      },
    });
    arrayFromSpy.mockRestore();
  });

  it('sends raw Uint8Array payloads to import_zip_bytes with optional percent-encoded x-target-folder header', async () => {
    vi.mocked(invoke).mockResolvedValue({
      files_imported: 1,
      total_bytes: 12,
      errors: [],
    });
    const arrayFromSpy = vi.spyOn(Array, 'from');

    const zipData = new Uint8Array([0x50, 0x4b, 0x03, 0x04]);

    await importZipBytes(zipData, 'Physics 101/Module Ü');
    expect(invoke).toHaveBeenNthCalledWith(1, 'import_zip_bytes', zipData, {
      headers: {
        'x-target-folder': encodeURIComponent('Physics 101/Module Ü'),
      },
    });

    await importZipBytes(zipData, null);
    expect(invoke).toHaveBeenNthCalledWith(2, 'import_zip_bytes', zipData, {
      headers: {},
    });

    expect(arrayFromSpy).not.toHaveBeenCalled();
    arrayFromSpy.mockRestore();
  });
});
