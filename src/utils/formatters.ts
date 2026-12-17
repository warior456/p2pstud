const BYTE_UNITS = ['B', 'KB', 'MB', 'GB', 'TB'] as const;
const KIB = 1024;
const MIB = KIB * KIB;
const GIB = MIB * KIB;

/**
 * Format a byte count into a human-readable string using base-1024 units
 * (`B`, `KB`, `MB`, `GB`, `TB`), trimming trailing decimal zeros.
 */
export function formatBytes(bytes: number, decimals = 1): string {
  if (!bytes || bytes <= 0) return '0 B';
  const i = Math.max(
    0,
    Math.min(Math.floor(Math.log(bytes) / Math.log(KIB)), BYTE_UNITS.length - 1),
  );
  return parseFloat((bytes / Math.pow(KIB, i)).toFixed(decimals)) + ' ' + BYTE_UNITS[i];
}

/**
 * Format a transfer rate in bytes per second as fixed-decimal `KB/s` (1 decimal)
 * below 1 MiB/s, or `MB/s` (`mbDecimals` decimals) at or above 1 MiB/s.
 */
export function formatSpeed(bytesPerSec?: number, mbDecimals = 1): string {
  if (!bytesPerSec || bytesPerSec <= 0) return '0.0 KB/s';
  if (bytesPerSec < MIB) {
    return `${(bytesPerSec / KIB).toFixed(1)} KB/s`;
  }
  return `${(bytesPerSec / MIB).toFixed(mbDecimals)} MB/s`;
}

/**
 * Format a byte count as a fixed-decimal gibibyte (GiB) numeric string.
 */
export function formatGigabytes(bytes: number, decimals = 1): string {
  return (bytes / GIB).toFixed(decimals);
}
