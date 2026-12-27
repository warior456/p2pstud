import { FileEntry } from '../types';

export function areShallowEqual<T extends object>(
  a: T | null | undefined,
  b: T | null | undefined
): boolean {
  if (Object.is(a, b)) return true;
  if (!a || !b) return false;

  const keysA = Object.keys(a) as (keyof T)[];
  const keysB = Object.keys(b) as (keyof T)[];
  if (keysA.length !== keysB.length) return false;

  for (let i = 0; i < keysA.length; i++) {
    const key = keysA[i];
    if (!Object.prototype.hasOwnProperty.call(b, key) || !Object.is(a[key], b[key])) {
      return false;
    }
  }
  return true;
}

export function areStringArraysEqual(
  a: readonly string[] | undefined,
  b: readonly string[] | undefined
): boolean {
  if (a === b) return true;
  if (!a || !b || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

export function areArraysEqual<T>(
  a: readonly T[],
  b: readonly T[],
  itemEqual: (x: T, y: T) => boolean
): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (!itemEqual(a[i], b[i])) return false;
  }
  return true;
}

export function areFileEntryEqual(a: FileEntry, b: FileEntry): boolean {
  if (a === b) return true;
  return (
    a.name === b.name &&
    a.hash === b.hash &&
    a.size_bytes === b.size_bytes &&
    a.is_dir === b.is_dir &&
    a.sync_state === b.sync_state &&
    a.download_progress === b.download_progress &&
    a.owner_node_id === b.owner_node_id &&
    a.last_accessed_at === b.last_accessed_at &&
    a.deletion_scheduled_at === b.deletion_scheduled_at &&
    a.seeds_count === b.seeds_count &&
    a.item_count === b.item_count &&
    a.is_quarantined === b.is_quarantined &&
    a.quarantine_expires_at === b.quarantine_expires_at &&
    a.quarantine_report_count === b.quarantine_report_count &&
    a.upvotes === b.upvotes &&
    a.downvotes === b.downvotes &&
    a.net_rating === b.net_rating &&
    a.user_rating === b.user_rating &&
    a.is_starred === b.is_starred &&
    areStringArraysEqual(a.delete_votes, b.delete_votes) &&
    areStringArraysEqual(a.keep_votes, b.keep_votes)
  );
}

export function areFileEntriesEqual(a: readonly FileEntry[], b: readonly FileEntry[]): boolean {
  return areArraysEqual(a, b, areFileEntryEqual);
}
