// src-tauri/src/p2p/rate_limit.rs
// Shared bounded per-peer rate limiter and TTL map primitives used across desktop
// (`sync.rs`, `engine.rs`, `lan_discovery.rs`, `lib.rs`) and headless `anchor.rs`.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use iroh::EndpointId;

type PeerRateLimiterMap = HashMap<EndpointId, (u32, Instant)>;

/// Per-peer fixed-window rate limiter with bounded memory and fail-closed mutex handling.
#[derive(Debug)]
pub struct PeerRateLimiter {
    entries: Mutex<PeerRateLimiterMap>,
    max_per_window: u32,
    window: Duration,
    max_tracked_peers: usize,
}

impl PeerRateLimiter {
    pub const DEFAULT_MAX_PER_WINDOW: u32 = 40;
    pub const DEFAULT_MAX_STREAMS_PER_WINDOW: u32 = 120;
    pub const DEFAULT_WINDOW: Duration = Duration::from_secs(10);
    pub const DEFAULT_MAX_TRACKED_PEERS: usize = 4096;

    pub fn new(max_per_window: u32, window: Duration) -> Self {
        Self::with_capacity(max_per_window, window, Self::DEFAULT_MAX_TRACKED_PEERS)
    }

    pub fn with_capacity(max_per_window: u32, window: Duration, max_tracked_peers: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_per_window,
            window,
            max_tracked_peers: max_tracked_peers.max(1),
        }
    }

    pub fn default_limits() -> Self {
        Self::new(Self::DEFAULT_MAX_PER_WINDOW, Self::DEFAULT_WINDOW)
    }

    pub fn default_stream_limits() -> Self {
        Self::new(Self::DEFAULT_MAX_STREAMS_PER_WINDOW, Self::DEFAULT_WINDOW)
    }

    pub fn check(&self, peer_id: EndpointId) -> bool {
        self.check_at(peer_id, Instant::now())
    }

    pub fn check_at(&self, peer_id: EndpointId, now: Instant) -> bool {
        // SECURITY (AUDIT-07): Fail closed on poisoned mutex rather than bypassing rate limit.
        let mut lock = match self.entries.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };

        // Periodically evict stale entries to bound memory usage under ephemeral-key floods.
        if lock.len() >= 1024 {
            lock.retain(|_, (_, ts)| now.saturating_duration_since(*ts) <= self.window * 2);
        }
        if !lock.contains_key(&peer_id) && lock.len() >= self.max_tracked_peers {
            // Prune expired windows first before evicting active peers.
            lock.retain(|_, (_, ts)| now.saturating_duration_since(*ts) <= self.window);
            if lock.len() >= self.max_tracked_peers {
                // SECURITY (AUDIT-43): Prefer evicting the oldest under-limit peer so single-request
                // ephemeral floods cannot reset active rate-limit bans; fall back to oldest overall.
                let evict_key = lock
                    .iter()
                    .filter(|(_, (count, _))| *count < self.max_per_window)
                    .min_by_key(|(_, (_, ts))| *ts)
                    .or_else(|| lock.iter().min_by_key(|(_, (_, ts))| *ts))
                    .map(|(k, _)| *k);
                if let Some(oldest_key) = evict_key {
                    lock.remove(&oldest_key);
                }
            }
        }

        let entry = lock.entry(peer_id).or_insert((0, now));
        if now.saturating_duration_since(entry.1) > self.window {
            *entry = (1, now);
            true
        } else if entry.0 < self.max_per_window {
            entry.0 += 1;
            true
        } else {
            false
        }
    }

    /// Number of currently tracked peers (diagnostics & tests).
    pub fn tracked_len(&self) -> usize {
        self.entries.lock().map(|m| m.len()).unwrap_or(0)
    }

    /// Direct mutable access to the backing map for deterministic unit tests.
    #[doc(hidden)]
    pub fn with_entries_mut<R>(&self, f: impl FnOnce(&mut PeerRateLimiterMap) -> R) -> R {
        let mut lock = self.entries.lock().expect("rate limiter mutex poisoned");
        f(&mut lock)
    }
}

/// Bounded in-memory TTL map with expired-entry pruning and oldest-entry eviction.
#[derive(Debug)]
pub struct BoundedTtlMap<K, V> {
    entries: HashMap<K, (V, Instant)>,
    ttl: Duration,
    max_entries: usize,
}

impl<K, V> BoundedTtlMap<K, V>
where
    K: Eq + Hash,
{
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            ttl,
            max_entries: max_entries.max(1),
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Remove all entries strictly older than `ttl` relative to `now`.
    pub fn prune_expired_at(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, (_, ts)| now.saturating_duration_since(*ts) <= ttl);
    }

    /// Look up a non-expired value at `now` (inclusive of `<= ttl`).
    pub fn get_at<Q>(&self, key: &Q, now: Instant) -> Option<(&V, Instant)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries
            .get(key)
            .filter(|(_, ts)| now.saturating_duration_since(*ts) <= self.ttl)
            .map(|(v, ts)| (v, *ts))
    }

    /// Look up a strictly live value at `now` (`< ttl`), returning remaining lifetime.
    pub fn get_strict_remaining_at<Q>(&self, key: &Q, now: Instant) -> Option<(&V, Duration)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let (v, ts) = self.entries.get(key)?;
        let elapsed = now.saturating_duration_since(*ts);
        let rem = self.ttl.checked_sub(elapsed).filter(|d| !d.is_zero())?;
        Some((v, rem))
    }

    /// Insert `key -> (value, recorded_at)` after pruning expired entries at `now`.
    /// When still at capacity for a new key, evicts the oldest entry by timestamp.
    pub fn insert_evicting_oldest_at(&mut self, key: K, value: V, recorded_at: Instant, now: Instant)
    where
        K: Clone,
    {
        self.prune_expired_at(now);
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_entries {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(key, (value, recorded_at));
    }

    /// Insert `key -> (value, now)` after pruning strictly expired entries (`>= ttl`).
    /// Returns `false` without inserting if the map is still full with non-expired entries.
    pub fn try_insert_strict_at(&mut self, key: K, value: V, now: Instant) -> bool {
        if self.entries.len() >= self.max_entries && !self.entries.contains_key(&key) {
            let ttl = self.ttl;
            self.entries
                .retain(|_, (_, ts)| now.saturating_duration_since(*ts) < ttl);
            if self.entries.len() >= self.max_entries {
                return false;
            }
        }
        self.entries.insert(key, (value, now));
        true
    }

    /// Remove a key unconditionally and return its `(value, recorded_at)` if present.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<(V, Instant)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.remove(key)
    }

    /// Prune expired entries at `now` and remove+return `(value, recorded_at)` if still valid (`<= ttl`).
    pub fn remove_valid_at<Q>(&mut self, key: &Q, now: Instant) -> Option<(V, Instant)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.prune_expired_at(now);
        self.entries
            .remove(key)
            .filter(|(_, ts)| now.saturating_duration_since(*ts) <= self.ttl)
    }

    /// Retain entries matching a predicate over `(key, value, recorded_at)`.
    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&K, &V, Instant) -> bool,
    {
        self.entries.retain(|k, (v, ts)| f(k, v, *ts));
    }

    /// Iterate over all entries `(key, value, recorded_at)`.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V, Instant)> {
        self.entries.iter().map(|(k, (v, ts))| (k, v, *ts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    fn bounded_ttl_map_prunes_and_evicts_oldest() {
        let mut map = BoundedTtlMap::new(Duration::from_secs(60), 2);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);

        map.insert_evicting_oldest_at("a".to_string(), 1u32, t0, t0);
        map.insert_evicting_oldest_at("b".to_string(), 2u32, t1, t1);
        map.insert_evicting_oldest_at("c".to_string(), 3u32, t2, t2);

        assert_eq!(map.len(), 2);
        assert!(map.get_at("a", t2).is_none());
        assert_eq!(map.get_at("b", t2).map(|(v, _)| *v), Some(2));
        assert_eq!(map.get_at("c", t2).map(|(v, _)| *v), Some(3));
    }

    #[test]
    fn bounded_ttl_map_try_insert_strict_rejects_when_full_and_live() {
        let mut map = BoundedTtlMap::new(Duration::from_secs(30), 2);
        let t0 = Instant::now();
        assert!(map.try_insert_strict_at("p1".to_string(), (), t0));
        assert!(map.try_insert_strict_at("p2".to_string(), (), t0));
        assert!(!map.try_insert_strict_at("p3".to_string(), (), t0 + Duration::from_secs(10)));
        assert!(map.try_insert_strict_at("p3".to_string(), (), t0 + Duration::from_secs(31)));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn peer_rate_limiter_enforces_burst_and_window_reset() {
        let limiter = PeerRateLimiter::new(2, Duration::from_secs(10));
        let peer = SecretKey::generate().public();
        let t0 = Instant::now();
        assert!(limiter.check_at(peer, t0));
        assert!(limiter.check_at(peer, t0));
        assert!(!limiter.check_at(peer, t0));
        assert!(limiter.check_at(peer, t0 + Duration::from_secs(11)));
    }
}
