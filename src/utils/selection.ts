/**
 * Toggle a file hash in a selection array without mutating the input array.
 */
export function toggleSelectionHash(prev: string[], hash: string): string[] {
  const next = new Set(prev);
  if (next.has(hash)) {
    next.delete(hash);
  } else {
    next.add(hash);
  }
  return Array.from(next);
}
