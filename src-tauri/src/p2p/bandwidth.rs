// src-tauri/src/p2p/bandwidth.rs
// Tracks real-time upload and download bandwidth (bytes per second).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

static GLOBAL_BANDWIDTH: std::sync::OnceLock<std::sync::Arc<BandwidthTracker>> = std::sync::OnceLock::new();

pub fn set_global_bandwidth(bw: std::sync::Arc<BandwidthTracker>) {
    let _ = GLOBAL_BANDWIDTH.set(bw);
}

pub fn record_global_upload(bytes: u64) {
    if let Some(bw) = GLOBAL_BANDWIDTH.get() {
        bw.record_upload(bytes);
    }
}

pub fn record_global_download(bytes: u64) {
    if let Some(bw) = GLOBAL_BANDWIDTH.get() {
        bw.record_download(bytes);
    }
}

/// Thread-safe tracker measuring instantaneous network throughput.
#[derive(Debug)]
pub struct BandwidthTracker {
    bytes_uploaded: AtomicU64,
    bytes_downloaded: AtomicU64,
    last_tick: Mutex<(Instant, u64, u64)>,
    cached_rates: Mutex<(u64, u64)>,
}

impl Default for BandwidthTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl BandwidthTracker {
    pub fn new() -> Self {
        Self::new_at(Instant::now())
    }

    fn new_at(now: Instant) -> Self {
        Self {
            bytes_uploaded: AtomicU64::new(0),
            bytes_downloaded: AtomicU64::new(0),
            last_tick: Mutex::new((now, 0, 0)),
            cached_rates: Mutex::new((0, 0)),
        }
    }

    /// Record outbound bytes (e.g. uploaded or seeded to peers).
    pub fn record_upload(&self, bytes: u64) {
        self.bytes_uploaded.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Record inbound bytes (e.g. downloaded or synced from peers).
    pub fn record_download(&self, bytes: u64) {
        self.bytes_downloaded.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Calculate instantaneous (upload_bytes_per_sec, download_bytes_per_sec)
    /// using a sliding window.
    pub fn get_rates(&self) -> (u64, u64) {
        self.get_rates_at(Instant::now())
    }

    fn get_rates_at(&self, now: Instant) -> (u64, u64) {
        let mut tick_guard = self.last_tick.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = now.duration_since(tick_guard.0).as_secs_f64();

        if elapsed >= 1.0 {
            let total_up = self.bytes_uploaded.load(Ordering::Relaxed);
            let total_down = self.bytes_downloaded.load(Ordering::Relaxed);

            let diff_up = total_up.saturating_sub(tick_guard.1);
            let diff_down = total_down.saturating_sub(tick_guard.2);

            let up_bps = (diff_up as f64 / elapsed).round() as u64;
            let down_bps = (diff_down as f64 / elapsed).round() as u64;

            let mut cached_guard = self.cached_rates.lock().unwrap_or_else(|e| e.into_inner());
            let final_up = if up_bps > 0 {
                up_bps
            } else {
                (cached_guard.0 as f64 * 0.4).round() as u64
            };
            let final_down = if down_bps > 0 {
                down_bps
            } else {
                (cached_guard.1 as f64 * 0.4).round() as u64
            };

            *cached_guard = (final_up, final_down);
            *tick_guard = (now, total_up, total_down);
            (final_up, final_down)
        } else {
            *self.cached_rates.lock().unwrap_or_else(|e| e.into_inner())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn sub_second_calls_reuse_cached_rates_without_advancing_window() {
        let t0 = Instant::now();
        let tracker = BandwidthTracker::new_at(t0);

        tracker.record_upload(2_000);
        tracker.record_download(4_000);

        // Before 1.0s has elapsed, cached rates (0, 0) are returned without consuming the window.
        assert_eq!(tracker.get_rates_at(t0 + Duration::from_millis(500)), (0, 0));
        assert_eq!(tracker.get_rates_at(t0 + Duration::from_millis(999)), (0, 0));

        // At exactly 1.0s, the accumulated bytes are measured across the full 1s window.
        assert_eq!(tracker.get_rates_at(t0 + Duration::from_secs(1)), (2_000, 4_000));

        // Recording more bytes before the next 1.0s boundary still returns the cached rates.
        tracker.record_upload(9_000);
        tracker.record_download(1_000);
        assert_eq!(
            tracker.get_rates_at(t0 + Duration::from_millis(1_500)),
            (2_000, 4_000)
        );

        // At 2.0s (1.0s after the previous tick), the new bytes are reflected.
        assert_eq!(tracker.get_rates_at(t0 + Duration::from_secs(2)), (9_000, 1_000));
    }

    #[test]
    fn sliding_window_computes_bytes_per_second_across_variable_intervals() {
        let t0 = Instant::now();
        let tracker = BandwidthTracker::new_at(t0);

        tracker.record_upload(3_000);
        tracker.record_download(5_000);

        // Over a 2.0s window: 3000/2 = 1500 B/s up, 5000/2 = 2500 B/s down.
        assert_eq!(tracker.get_rates_at(t0 + Duration::from_secs(2)), (1_500, 2_500));

        // Subsequent 1.5s window with incremental bytes (accumulated separately from previous tick).
        tracker.record_upload(1_500);
        tracker.record_download(750);
        assert_eq!(
            tracker.get_rates_at(t0 + Duration::from_millis(3_500)),
            (1_000, 500)
        );
    }

    #[test]
    fn idle_windows_decay_cached_rates_by_point_four() {
        let t0 = Instant::now();
        let tracker = BandwidthTracker::new_at(t0);

        tracker.record_upload(1_000);
        tracker.record_download(2_500);
        assert_eq!(tracker.get_rates_at(t0 + Duration::from_secs(1)), (1_000, 2_500));

        // No traffic for 1s: both directions decay by 0.4x.
        assert_eq!(tracker.get_rates_at(t0 + Duration::from_secs(2)), (400, 1_000));

        // Upload resumes while download stays idle: upload updates, download decays by 0.4x.
        tracker.record_upload(750);
        assert_eq!(tracker.get_rates_at(t0 + Duration::from_secs(3)), (750, 400));

        // Repeated idle ticks decay both down to zero.
        let mut now = t0 + Duration::from_secs(3);
        for _ in 0..20 {
            now += Duration::from_secs(1);
            tracker.get_rates_at(now);
        }
        assert_eq!(tracker.get_rates_at(now + Duration::from_secs(1)), (0, 0));
    }

    #[test]
    fn global_bandwidth_helpers_record_and_preserve_first_instance() {
        // Safe no-op before initialization (if unset).
        record_global_upload(128);
        record_global_download(256);

        let t0 = Instant::now();
        let primary = Arc::new(BandwidthTracker::new_at(t0));
        set_global_bandwidth(Arc::clone(&primary));

        record_global_upload(4_096);
        record_global_download(8_192);
        assert_eq!(
            primary.get_rates_at(t0 + Duration::from_secs(1)),
            (4_096, 8_192)
        );

        // OnceLock ignores subsequent set_global_bandwidth calls.
        let secondary = Arc::new(BandwidthTracker::new_at(t0));
        set_global_bandwidth(Arc::clone(&secondary));

        record_global_upload(1_000);
        record_global_download(2_000);
        assert_eq!(secondary.get_rates_at(t0 + Duration::from_secs(1)), (0, 0));
        assert_eq!(
            primary.get_rates_at(t0 + Duration::from_secs(2)),
            (1_000, 2_000)
        );
    }
}

