import { invoke } from '@tauri-apps/api/core';
import type { ZipImportSummary } from '../types';

/**
 * Upload raw file bytes over Tauri v2 binary IPC (`tauri::ipc::Request`),
 * sending the target filename in the percent-encoded `x-file-name` header
 * with zero JSON integer-array serialization.
 */
export async function uploadFileBytes(
  name: string,
  data: ArrayBuffer | Uint8Array
): Promise<string> {
  return invoke<string>('upload_file_bytes', data, {
    headers: {
      'x-file-name': encodeURIComponent(name),
    },
  });
}

/**
 * Import raw ZIP archive bytes over Tauri v2 binary IPC (`tauri::ipc::Request`),
 * sending the optional target folder in the percent-encoded `x-target-folder`
 * header with zero JSON integer-array serialization.
 */
export async function importZipBytes(
  data: ArrayBuffer | Uint8Array,
  targetFolder: string | null
): Promise<ZipImportSummary> {
  const headers: Record<string, string> = {};
  if (targetFolder && targetFolder.trim().length > 0) {
    headers['x-target-folder'] = encodeURIComponent(targetFolder);
  }
  return invoke<ZipImportSummary>('import_zip_bytes', data, { headers });
}
