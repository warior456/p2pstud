import { invoke } from '@tauri-apps/api/core';

/**
 * Read a file's bytes from the backend over Tauri v2 binary IPC.
 *
 * The Rust `read_file_bytes` command returns raw binary bytes via
 * `tauri::ipc::Response`, which Tauri delivers directly as an `ArrayBuffer`
 * without JSON integer-array serialization or event chunking.
 */
export async function readFileBytes(hash: string): Promise<Uint8Array> {
  const buffer = await invoke<ArrayBuffer>('read_file_bytes', { hash });
  return new Uint8Array(buffer);
}
