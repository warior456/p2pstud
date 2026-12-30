// src-tauri/src/storage/db.rs
// SQLite connection pool, schema migrations, and per-network database management.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};

const ONBOARDING_COMPLETE_KEY: &str = "onboarding_complete";
const ONBOARDING_COMPLETE_FILE: &str = "onboarding_complete.txt";
const SYNC_WORKSPACES_FILE: &str = "sync_workspaces.json";
const GLOBAL_NETWORK_PROFILE_FILE: &str = "network_profile.json";
const WORKSPACE_NAMES_FILE: &str = "workspace_names.json";
const UPDATER_STATE_FILE: &str = "updater_state.json";

/// App-wide updater settings stored in `<data_dir>/updater_state.json` instead of per-workspace SQLite.
const GLOBAL_UPDATER_KEYS: &[&str] = &[
    "update_target_version",
    "update_download_url",
    "update_asset_name",
    "update_asset_size",
    "update_installer_path",
    "update_installer_hash",
    "update_installer_sig",
    "update_installer_sha256",
    "update_pending",
    "update_dismissed_session",
];

fn is_global_updater_key(key: &str) -> bool {
    GLOBAL_UPDATER_KEYS.contains(&key)
}

/// Hard upper bound on simultaneously sync-enabled workspaces (strictly <= MAX_CACHED_SWARM_KEYS = 16).
pub const MAX_SYNC_WORKSPACES: usize = 8;
/// Hard upper bound on workspace passphrase byte length.
pub const MAX_NETWORK_SECRET_LEN: usize = 512;
/// Hard upper bound on user-assigned private workspace display names (Unicode scalar values).
pub const MAX_WORKSPACE_NAME_LEN: usize = 64;

/// App-global network profile state shared across active and background workspace handles
/// so stale per-workspace rules can never clobber Campus Stealth mode (HIGH-2).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GlobalNetworkProfile {
    profile_override: Option<String>,
    ssid_rules: HashMap<String, String>,
}

/// Opaque 32-byte identifier for a workspace swarm, derived via domain-separated BLAKE3
/// so plaintext passphrases are never retained in static memory maps.
pub type SwarmId = [u8; 32];

/// Derive a deterministic opaque `SwarmId` from a workspace passphrase (`""` for open swarm).
pub fn swarm_id_for_secret(secret: &str) -> SwarmId {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        [0u8; 32]
    } else {
        blake3::derive_key("p2pstud-swarm-id-v1", trimmed.as_bytes())
    }
}

/// Derive a non-secret display label for a workspace (AUDIT-57 / F-03: never exposes plaintext passphrase).
pub fn safe_workspace_display_name(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        "Default Network (Open Swarm)".to_string()
    } else {
        let sid = swarm_id_for_secret(trimmed);
        format!("Private Workspace #{}", hex::encode(&sid[..3]))
    }
}

fn is_forbidden_workspace_name_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
        )
}

/// Validate a user-assigned display name for a private workspace.
/// Returns `Ok(None)` when `name` is empty/whitespace (clears custom name back to default).
pub fn validate_workspace_name(secret: &str, name: &str) -> Result<Option<String>> {
    let trimmed_secret = secret.trim();
    if trimmed_secret.is_empty() {
        anyhow::bail!("Cannot assign a custom name to the default open network.");
    }
    if trimmed_secret.len() > MAX_NETWORK_SECRET_LEN {
        anyhow::bail!(
            "Workspace passphrase exceeds maximum length ({MAX_NETWORK_SECRET_LEN} bytes)."
        );
    }
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Ok(None);
    }
    if trimmed_name.chars().count() > MAX_WORKSPACE_NAME_LEN {
        anyhow::bail!("Workspace name cannot exceed {MAX_WORKSPACE_NAME_LEN} characters.");
    }
    if trimmed_name.chars().any(is_forbidden_workspace_name_char) {
        anyhow::bail!(
            "Workspace name contains unsupported control or bidirectional formatting characters."
        );
    }
    if trimmed_name == trimmed_secret {
        anyhow::bail!(
            "Workspace name cannot match the secret passphrase (to avoid exposing your passphrase on screen)."
        );
    }
    Ok(Some(trimmed_name.to_string()))
}

/// Default campus Wi-Fi SSIDs pre-seeded with the `campus` stealth profile.
pub(crate) const DEFAULT_CAMPUS_SSIDS: &[&str] = &[
    "eduroam",
    "eduroam-2.4",
    "campusroam",
    "campusroam-2.4",
];

/// Information about a network database instance.
#[derive(Clone, Serialize, Deserialize)]
pub struct NetworkDatabaseInfo {
    pub network_secret: String,
    pub display_name: String,
    #[serde(default)]
    pub custom_name: Option<String>,
    pub db_file: String,
    pub file_count: usize,
    pub seedable_file_count: usize,
    pub is_active: bool,
    #[serde(default)]
    pub sync_enabled: bool,
}

impl std::fmt::Debug for NetworkDatabaseInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkDatabaseInfo")
            .field(
                "network_secret",
                &if self.network_secret.is_empty() {
                    "<public>"
                } else {
                    "[REDACTED]"
                },
            )
            .field("display_name", &self.display_name)
            .field("custom_name", &self.custom_name)
            .field("db_file", &self.db_file)
            .field("file_count", &self.file_count)
            .field("seedable_file_count", &self.seedable_file_count)
            .field("is_active", &self.is_active)
            .field("sync_enabled", &self.sync_enabled)
            .finish()
    }
}

/// Summary of a cross-network file transfer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferSummary {
    pub transferred_count: usize,
    pub skipped_cloud_only_count: usize,
    pub total_bytes_transferred: u64,
}

/// All SQL migrations in order. Each entry is applied exactly once,
/// identified by its 1-based index as the schema version.
const MIGRATIONS: &[&str] = &[
    // Migration 0001 — initial schema
    r#"
    CREATE TABLE IF NOT EXISTS local_blobs (
        hash             TEXT    PRIMARY KEY,
        size_bytes       INTEGER NOT NULL,
        last_accessed_at INTEGER NOT NULL,
        is_pinned        INTEGER NOT NULL DEFAULT 0
    );

    CREATE INDEX IF NOT EXISTS idx_last_accessed
        ON local_blobs(last_accessed_at);

    CREATE TABLE IF NOT EXISTS settings (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );

    INSERT OR IGNORE INTO settings(key, value)
        VALUES ('cache_limit_bytes', '5368709120');

    INSERT OR IGNORE INTO settings(key, value)
        VALUES ('full_mirror', 'false');

    INSERT OR IGNORE INTO settings(key, value)
        VALUES ('relay_url', '');
    "#,
    // Migration 0002 — add file name and owner node id for ownership and permission control
    r#"
    ALTER TABLE local_blobs ADD COLUMN name TEXT;
    ALTER TABLE local_blobs ADD COLUMN owner_node_id TEXT;
    "#,
    // Migration 0003 — community delete voting & moderation
    r#"
    CREATE TABLE IF NOT EXISTS file_delete_votes (
        hash          TEXT NOT NULL,
        voter_node_id TEXT NOT NULL,
        voted_at      INTEGER NOT NULL,
        PRIMARY KEY (hash, voter_node_id)
    );
    CREATE INDEX IF NOT EXISTS idx_delete_votes_hash ON file_delete_votes(hash);
    "#,
    // Migration 0004 — track active file seeds across the peer swarm
    r#"
    CREATE TABLE IF NOT EXISTS file_seeds (
        hash          TEXT NOT NULL,
        peer_node_id  TEXT NOT NULL,
        last_seen_at  INTEGER NOT NULL,
        PRIMARY KEY (hash, peer_node_id)
    );
    CREATE INDEX IF NOT EXISTS idx_file_seeds_hash ON file_seeds(hash);
    "#,
    // Migration 0005 — anti-delete keep voting and deletion grace period
    r#"
    CREATE TABLE IF NOT EXISTS file_keep_votes (
        hash          TEXT NOT NULL,
        voter_node_id TEXT NOT NULL,
        voted_at      INTEGER NOT NULL,
        PRIMARY KEY (hash, voter_node_id)
    );
    CREATE INDEX IF NOT EXISTS idx_keep_votes_hash ON file_keep_votes(hash);
    ALTER TABLE local_blobs ADD COLUMN deletion_scheduled_at INTEGER;
    "#,
    // Migration 0006 — network secret / workspace passphrase for swarm isolation
    r#"
    INSERT OR IGNORE INTO settings(key, value) VALUES ('network_secret', '');
    "#,
    // Migration 0007 — network SSID profile rules for campus stealth mode
    r#"
    CREATE TABLE IF NOT EXISTS network_ssid_rules (
        ssid     TEXT PRIMARY KEY,
        profile  TEXT NOT NULL CHECK(profile IN ('campus', 'trusted')),
        added_at INTEGER NOT NULL
    );
    INSERT OR IGNORE INTO network_ssid_rules(ssid, profile, added_at)
        VALUES ('eduroam', 'campus', unixepoch());
    INSERT OR IGNORE INTO network_ssid_rules(ssid, profile, added_at)
        VALUES ('campusroam', 'campus', unixepoch());
    INSERT OR IGNORE INTO settings(key, value) VALUES ('network_profile_override', 'auto');
    "#,
    // Migration 0008 — first-run onboarding status tracker
    r#"
    INSERT OR IGNORE INTO settings(key, value) VALUES ('onboarding_complete', 'false');
    "#,
    // Migration 0009 — SSD wear defense, transfer resume queue, and daily write budget
    r#"
    ALTER TABLE local_blobs ADD COLUMN written_at INTEGER;
    UPDATE local_blobs SET written_at = last_accessed_at WHERE written_at IS NULL;

    CREATE TABLE IF NOT EXISTS transfer_resume_queue (
        hash           TEXT PRIMARY KEY,
        name           TEXT,
        total_bytes    INTEGER NOT NULL,
        received_bytes INTEGER NOT NULL DEFAULT 0,
        source_peer    TEXT,
        created_at     INTEGER NOT NULL,
        updated_at     INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS write_budget (
        date_key      TEXT PRIMARY KEY,
        bytes_written INTEGER NOT NULL DEFAULT 0
    );
    "#,
    // Migration 0010 — study ratings, bookmarks, and emergency quarantine reports
    r#"
    CREATE TABLE IF NOT EXISTS file_ratings (
        hash          TEXT NOT NULL,
        voter_node_id TEXT NOT NULL,
        rating        INTEGER NOT NULL CHECK(rating IN (-1, 0, 1)),
        voted_at      INTEGER NOT NULL,
        PRIMARY KEY (hash, voter_node_id)
    );
    CREATE INDEX IF NOT EXISTS idx_ratings_hash ON file_ratings(hash);

    CREATE TABLE IF NOT EXISTS file_stars (
        hash          TEXT PRIMARY KEY,
        starred_at    INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS quarantine_reports (
        hash             TEXT NOT NULL,
        reporter_node_id TEXT NOT NULL,
        reported_at      INTEGER NOT NULL,
        PRIMARY KEY (hash, reporter_node_id)
    );
    CREATE INDEX IF NOT EXISTS idx_quarantine_hash ON quarantine_reports(hash);

    ALTER TABLE local_blobs ADD COLUMN is_quarantined   INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE local_blobs ADD COLUMN quarantine_expires_at INTEGER;
    "#,
    // Migration 0011 — bilateral cryptographic seeding receipts
    r#"
    CREATE TABLE IF NOT EXISTS seeding_receipts (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        hash              TEXT NOT NULL,
        seeder_node_id    TEXT NOT NULL,
        recipient_node_id TEXT NOT NULL,
        bytes_transferred INTEGER NOT NULL,
        issued_at         INTEGER NOT NULL,
        signature         TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_receipts_seeder ON seeding_receipts(seeder_node_id, issued_at);
    CREATE INDEX IF NOT EXISTS idx_receipts_hash   ON seeding_receipts(hash);
    "#,
    // Migration 0012 — catalog lifecycle aging metadata
    r#"
    ALTER TABLE local_blobs ADD COLUMN catalog_first_seen_at INTEGER;
    ALTER TABLE local_blobs ADD COLUMN last_any_seed_seen_at INTEGER;
    UPDATE local_blobs SET catalog_first_seen_at = last_accessed_at WHERE catalog_first_seen_at IS NULL;
    "#,
    // Migration 0013 — persistent virtual folders (including empty folders)
    r#"
    CREATE TABLE IF NOT EXISTS virtual_folders (
        path       TEXT PRIMARY KEY,
        created_at INTEGER NOT NULL
    );
    "#,
    // Migration 0014 — Swarm peer version tracking for median swarm version calculation
    r#"
    CREATE TABLE IF NOT EXISTS peer_versions (
        node_id      TEXT PRIMARY KEY,
        app_version  TEXT NOT NULL,
        last_seen_at INTEGER NOT NULL
    );
    "#,
    // Migration 0015 — Enforce Western Europe (EU) relay default
    r#"
    UPDATE settings SET value = 'https://euw1-1.relay.iroh.network/'
    WHERE key = 'relay_url' AND (value LIKE '%use1-1%' OR value = '' OR value = 'default' OR value = 'global');
    "#,
    // Migration 0016 — Migrate obsolete Iroh 0.x relay URLs to Iroh 1.4 infrastructure
    r#"
    UPDATE settings SET value = 'https://euc1-1.relay.n0.iroh.link/'
    WHERE key = 'relay_url' AND (value LIKE '%iroh.network%' OR value LIKE '%euw1-1%' OR value = '' OR value = 'default' OR value = 'global');
    "#,
    // Migration 0017 — Cryptographically signed deletion tombstones for authoritative owner deletions
    r#"
    CREATE TABLE IF NOT EXISTS deleted_blobs (
        hash          TEXT PRIMARY KEY,
        owner_node_id TEXT NOT NULL,
        deleted_at    INTEGER NOT NULL,
        signature     TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_deleted_blobs_owner ON deleted_blobs(owner_node_id);
    "#,
    // Migration 0018 — Public safety: blocked blobs table & auto-host public files setting
    r#"
    CREATE TABLE IF NOT EXISTS blocked_blobs (
        hash       TEXT PRIMARY KEY,
        blocked_at INTEGER NOT NULL,
        reason     TEXT
    );
    INSERT OR IGNORE INTO settings(key, value) VALUES ('auto_host_public_files', 'false');
    "#,
    // Migration 0019 — Public safety: record quarantine report reason
    r#"
    ALTER TABLE quarantine_reports ADD COLUMN reason TEXT;
    "#,
    // Migration 0020 — AUDIT-18: Deduplicate & enforce UNIQUE(signature) on seeding_receipts
    r#"
    DELETE FROM seeding_receipts
    WHERE id NOT IN (SELECT MIN(id) FROM seeding_receipts GROUP BY signature);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_receipts_signature_unique ON seeding_receipts(signature);
    "#,
    // Migration 0021 — Index local_blobs(name) to eliminate full table scans during catalog sync
    r#"
    CREATE INDEX IF NOT EXISTS idx_local_blobs_name ON local_blobs(name);
    "#,
    // Migration 0022 — Secondary indexes for hot catalog, quarantine, and peer-status filters
    r#"
    CREATE INDEX IF NOT EXISTS idx_local_blobs_owner_written
        ON local_blobs(owner_node_id, written_at);
    CREATE INDEX IF NOT EXISTS idx_local_blobs_quarantine_expires
        ON local_blobs(is_quarantined, quarantine_expires_at);
    CREATE INDEX IF NOT EXISTS idx_file_seeds_last_seen_peer
        ON file_seeds(last_seen_at, peer_node_id);
    CREATE INDEX IF NOT EXISTS idx_peer_versions_last_seen_node
        ON peer_versions(last_seen_at, node_id);
    CREATE INDEX IF NOT EXISTS idx_quarantine_reports_hash_reported
        ON quarantine_reports(hash, reported_at);
    "#,
    // Migration 0023 — Track remote catalog sender for per-sender and global uncached caps
    r#"
    CREATE TABLE IF NOT EXISTS catalog_entry_senders (
        hash           TEXT PRIMARY KEY,
        sender_peer_id TEXT NOT NULL
    );
    INSERT OR IGNORE INTO catalog_entry_senders(hash, sender_peer_id)
        SELECT hash, owner_node_id
        FROM local_blobs
        WHERE (written_at IS NULL OR written_at = 0)
          AND owner_node_id IS NOT NULL;
    CREATE INDEX IF NOT EXISTS idx_catalog_entry_senders_peer
        ON catalog_entry_senders(sender_peer_id);
    CREATE INDEX IF NOT EXISTS idx_local_blobs_written_at
        ON local_blobs(written_at);
    "#,
    // Migration 0024 — Seed 2.4 GHz campus SSIDs (eduroam-2.4, campusroam-2.4) as campus stealth rules
    r#"
    INSERT OR IGNORE INTO network_ssid_rules(ssid, profile, added_at)
        VALUES ('eduroam-2.4', 'campus', unixepoch());
    INSERT OR IGNORE INTO network_ssid_rules(ssid, profile, added_at)
        VALUES ('campusroam-2.4', 'campus', unixepoch());
    "#,
    // Migration 0025 — Normalize any pre-existing uppercase blob hashes to canonical lowercase
    // while deduplicating primary-key collisions and retaining stricter blocked/quarantined state.
    r#"
    -- 1. local_blobs: merge case-variant rows into canonical lowercase, retaining stricter
    -- quarantine state, pinned protection, and local presence.
    CREATE TEMP TABLE _mig25_local_blobs AS
    SELECT
        LOWER(hash) AS hash,
        COALESCE(
            MAX(CASE WHEN hash = LOWER(hash) THEN size_bytes END),
            MAX(size_bytes)
        ) AS size_bytes,
        MAX(last_accessed_at) AS last_accessed_at,
        MAX(is_pinned) AS is_pinned,
        COALESCE(
            MAX(CASE WHEN hash = LOWER(hash) THEN name END),
            MAX(name)
        ) AS name,
        COALESCE(
            MAX(CASE WHEN hash = LOWER(hash) THEN owner_node_id END),
            MAX(owner_node_id)
        ) AS owner_node_id,
        MIN(deletion_scheduled_at) AS deletion_scheduled_at,
        MAX(written_at) AS written_at,
        MAX(is_quarantined) AS is_quarantined,
        CASE
            WHEN MAX(CASE WHEN is_quarantined = 1 AND quarantine_expires_at IS NULL THEN 1 ELSE 0 END) = 1 THEN NULL
            ELSE MAX(CASE WHEN is_quarantined = 1 THEN quarantine_expires_at END)
        END AS quarantine_expires_at,
        MIN(catalog_first_seen_at) AS catalog_first_seen_at,
        MAX(last_any_seed_seen_at) AS last_any_seed_seen_at
    FROM local_blobs
    WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM local_blobs WHERE hash != LOWER(hash))
    GROUP BY LOWER(hash);

    DELETE FROM local_blobs
    WHERE LOWER(hash) IN (SELECT hash FROM _mig25_local_blobs);

    INSERT INTO local_blobs(
        hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id,
        deletion_scheduled_at, written_at, is_quarantined, quarantine_expires_at,
        catalog_first_seen_at, last_any_seed_seen_at
    )
    SELECT
        hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id,
        deletion_scheduled_at, written_at, is_quarantined, quarantine_expires_at,
        catalog_first_seen_at, last_any_seed_seen_at
    FROM _mig25_local_blobs;

    DROP TABLE _mig25_local_blobs;

    -- 2. blocked_blobs: deduplicate case variants, preserving the blocked entry and latest timestamp.
    CREATE TEMP TABLE _mig25_blocked_blobs AS
    SELECT
        LOWER(hash) AS hash,
        MAX(blocked_at) AS blocked_at,
        COALESCE(
            MAX(CASE WHEN hash = LOWER(hash) THEN reason END),
            MAX(reason)
        ) AS reason
    FROM blocked_blobs
    WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM blocked_blobs WHERE hash != LOWER(hash))
    GROUP BY LOWER(hash);

    DELETE FROM blocked_blobs
    WHERE LOWER(hash) IN (SELECT hash FROM _mig25_blocked_blobs);

    INSERT INTO blocked_blobs(hash, blocked_at, reason)
    SELECT hash, blocked_at, reason FROM _mig25_blocked_blobs;

    DROP TABLE _mig25_blocked_blobs;

    -- 3. deleted_blobs: deduplicate case variants, preferring an existing lowercase row
    -- (whose Ed25519 signature was computed over the canonical lowercase hash) before
    -- falling back to the newest uppercase row.
    CREATE TEMP TABLE _mig25_deleted_blobs AS
    SELECT hash, owner_node_id, deleted_at, signature
    FROM (
        SELECT
            LOWER(hash) AS hash,
            owner_node_id,
            deleted_at,
            signature,
            ROW_NUMBER() OVER (
                PARTITION BY LOWER(hash)
                ORDER BY CASE WHEN hash = LOWER(hash) THEN 0 ELSE 1 END ASC, deleted_at DESC
            ) AS rn
        FROM deleted_blobs
        WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM deleted_blobs WHERE hash != LOWER(hash))
    )
    WHERE rn = 1;

    DELETE FROM deleted_blobs
    WHERE LOWER(hash) IN (SELECT hash FROM _mig25_deleted_blobs);

    INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature)
    SELECT hash, owner_node_id, deleted_at, signature FROM _mig25_deleted_blobs;

    DROP TABLE _mig25_deleted_blobs;

    -- 4. quarantine_reports: deduplicate per (LOWER(hash), reporter_node_id).
    CREATE TEMP TABLE _mig25_quarantine_reports AS
    SELECT
        LOWER(hash) AS hash,
        reporter_node_id,
        MAX(reported_at) AS reported_at,
        COALESCE(
            MAX(CASE WHEN hash = LOWER(hash) THEN reason END),
            MAX(reason)
        ) AS reason
    FROM quarantine_reports
    WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM quarantine_reports WHERE hash != LOWER(hash))
    GROUP BY LOWER(hash), reporter_node_id;

    DELETE FROM quarantine_reports
    WHERE LOWER(hash) IN (SELECT DISTINCT hash FROM _mig25_quarantine_reports);

    INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason)
    SELECT hash, reporter_node_id, reported_at, reason FROM _mig25_quarantine_reports;

    DROP TABLE _mig25_quarantine_reports;

    -- 5. file_delete_votes: deduplicate per (LOWER(hash), voter_node_id).
    CREATE TEMP TABLE _mig25_file_delete_votes AS
    SELECT
        LOWER(hash) AS hash,
        voter_node_id,
        MAX(voted_at) AS voted_at
    FROM file_delete_votes
    WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM file_delete_votes WHERE hash != LOWER(hash))
    GROUP BY LOWER(hash), voter_node_id;

    DELETE FROM file_delete_votes
    WHERE LOWER(hash) IN (SELECT DISTINCT hash FROM _mig25_file_delete_votes);

    INSERT INTO file_delete_votes(hash, voter_node_id, voted_at)
    SELECT hash, voter_node_id, voted_at FROM _mig25_file_delete_votes;

    DROP TABLE _mig25_file_delete_votes;

    -- 6. file_keep_votes: deduplicate per (LOWER(hash), voter_node_id).
    CREATE TEMP TABLE _mig25_file_keep_votes AS
    SELECT
        LOWER(hash) AS hash,
        voter_node_id,
        MAX(voted_at) AS voted_at
    FROM file_keep_votes
    WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM file_keep_votes WHERE hash != LOWER(hash))
    GROUP BY LOWER(hash), voter_node_id;

    DELETE FROM file_keep_votes
    WHERE LOWER(hash) IN (SELECT DISTINCT hash FROM _mig25_file_keep_votes);

    INSERT INTO file_keep_votes(hash, voter_node_id, voted_at)
    SELECT hash, voter_node_id, voted_at FROM _mig25_file_keep_votes;

    DROP TABLE _mig25_file_keep_votes;

    -- 7. file_seeds: deduplicate per (LOWER(hash), peer_node_id).
    CREATE TEMP TABLE _mig25_file_seeds AS
    SELECT
        LOWER(hash) AS hash,
        peer_node_id,
        MAX(last_seen_at) AS last_seen_at
    FROM file_seeds
    WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM file_seeds WHERE hash != LOWER(hash))
    GROUP BY LOWER(hash), peer_node_id;

    DELETE FROM file_seeds
    WHERE LOWER(hash) IN (SELECT DISTINCT hash FROM _mig25_file_seeds);

    INSERT INTO file_seeds(hash, peer_node_id, last_seen_at)
    SELECT hash, peer_node_id, last_seen_at FROM _mig25_file_seeds;

    DROP TABLE _mig25_file_seeds;

    -- 8. file_ratings: deduplicate per (LOWER(hash), voter_node_id), keeping latest vote.
    CREATE TEMP TABLE _mig25_file_ratings AS
    SELECT hash, voter_node_id, rating, voted_at
    FROM (
        SELECT
            LOWER(hash) AS hash,
            voter_node_id,
            rating,
            voted_at,
            ROW_NUMBER() OVER (
                PARTITION BY LOWER(hash), voter_node_id
                ORDER BY voted_at DESC, CASE WHEN hash = LOWER(hash) THEN 0 ELSE 1 END ASC
            ) AS rn
        FROM file_ratings
        WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM file_ratings WHERE hash != LOWER(hash))
    )
    WHERE rn = 1;

    DELETE FROM file_ratings
    WHERE LOWER(hash) IN (SELECT DISTINCT hash FROM _mig25_file_ratings);

    INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at)
    SELECT hash, voter_node_id, rating, voted_at FROM _mig25_file_ratings;

    DROP TABLE _mig25_file_ratings;

    -- 9. file_stars: deduplicate per LOWER(hash).
    CREATE TEMP TABLE _mig25_file_stars AS
    SELECT
        LOWER(hash) AS hash,
        MIN(starred_at) AS starred_at
    FROM file_stars
    WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM file_stars WHERE hash != LOWER(hash))
    GROUP BY LOWER(hash);

    DELETE FROM file_stars
    WHERE LOWER(hash) IN (SELECT hash FROM _mig25_file_stars);

    INSERT INTO file_stars(hash, starred_at)
    SELECT hash, starred_at FROM _mig25_file_stars;

    DROP TABLE _mig25_file_stars;

    -- 10. transfer_resume_queue: deduplicate per LOWER(hash), keeping most recently updated row.
    CREATE TEMP TABLE _mig25_transfer_resume_queue AS
    SELECT hash, name, total_bytes, received_bytes, source_peer, created_at, updated_at
    FROM (
        SELECT
            LOWER(hash) AS hash,
            name,
            total_bytes,
            received_bytes,
            source_peer,
            created_at,
            updated_at,
            ROW_NUMBER() OVER (
                PARTITION BY LOWER(hash)
                ORDER BY updated_at DESC, CASE WHEN hash = LOWER(hash) THEN 0 ELSE 1 END ASC
            ) AS rn
        FROM transfer_resume_queue
        WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM transfer_resume_queue WHERE hash != LOWER(hash))
    )
    WHERE rn = 1;

    DELETE FROM transfer_resume_queue
    WHERE LOWER(hash) IN (SELECT hash FROM _mig25_transfer_resume_queue);

    INSERT INTO transfer_resume_queue(hash, name, total_bytes, received_bytes, source_peer, created_at, updated_at)
    SELECT hash, name, total_bytes, received_bytes, source_peer, created_at, updated_at FROM _mig25_transfer_resume_queue;

    DROP TABLE _mig25_transfer_resume_queue;

    -- 11. catalog_entry_senders: deduplicate per LOWER(hash), preferring existing lowercase row.
    CREATE TEMP TABLE _mig25_catalog_entry_senders AS
    SELECT hash, sender_peer_id
    FROM (
        SELECT
            LOWER(hash) AS hash,
            sender_peer_id,
            ROW_NUMBER() OVER (
                PARTITION BY LOWER(hash)
                ORDER BY CASE WHEN hash = LOWER(hash) THEN 0 ELSE 1 END ASC
            ) AS rn
        FROM catalog_entry_senders
        WHERE LOWER(hash) IN (SELECT DISTINCT LOWER(hash) FROM catalog_entry_senders WHERE hash != LOWER(hash))
    )
    WHERE rn = 1;

    DELETE FROM catalog_entry_senders
    WHERE LOWER(hash) IN (SELECT hash FROM _mig25_catalog_entry_senders);

    INSERT INTO catalog_entry_senders(hash, sender_peer_id)
    SELECT hash, sender_peer_id FROM _mig25_catalog_entry_senders;

    DROP TABLE _mig25_catalog_entry_senders;

    -- 12. seeding_receipts: hash is not part of a UNIQUE constraint, so direct lowercase update is safe.
    UPDATE seeding_receipts SET hash = LOWER(hash) WHERE hash != LOWER(hash);
    "#,
    // Migration 0026 — Track owner_node_id on virtual_folders for remote ownership & per-peer quotas
    r#"
    ALTER TABLE virtual_folders ADD COLUMN owner_node_id TEXT;
    CREATE INDEX IF NOT EXISTS idx_virtual_folders_owner
        ON virtual_folders(owner_node_id);
    "#,
    // Migration 0027 — Track local origin on deleted_blobs and index deleted_at for bounded sync & TTL pruning
    r#"
    ALTER TABLE deleted_blobs ADD COLUMN is_local_origin INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX IF NOT EXISTS idx_deleted_blobs_deleted_at
        ON deleted_blobs(deleted_at DESC, hash ASC);
    CREATE INDEX IF NOT EXISTS idx_deleted_blobs_local_origin_deleted_at
        ON deleted_blobs(is_local_origin, deleted_at);
    "#,
    // Migration 0028 — Partial expression index on uncached remote catalog rows for O(log N) per-owner cap checks
    r#"
    CREATE INDEX IF NOT EXISTS idx_local_blobs_uncached_owner_norm
        ON local_blobs(LOWER(TRIM(owner_node_id)))
        WHERE written_at IS NULL OR written_at = 0;
    "#,
];

fn apply_migration_step_in_tx(
    conn: &Connection,
    migration_num: usize,
    sql: &str,
) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    if migration_num == 26 {
        let has_owner_col: bool = tx
            .prepare("PRAGMA table_info(virtual_folders)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|col| col == "owner_node_id");
        if !has_owner_col {
            tx.execute_batch("ALTER TABLE virtual_folders ADD COLUMN owner_node_id TEXT;")?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_virtual_folders_owner ON virtual_folders(owner_node_id);",
        )?;
    } else if migration_num == 27 {
        let has_local_origin_col: bool = tx
            .prepare("PRAGMA table_info(deleted_blobs)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|col| col == "is_local_origin");
        if !has_local_origin_col {
            tx.execute_batch(
                "ALTER TABLE deleted_blobs ADD COLUMN is_local_origin INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_deleted_blobs_deleted_at \
                 ON deleted_blobs(deleted_at DESC, hash ASC);\n\
             CREATE INDEX IF NOT EXISTS idx_deleted_blobs_local_origin_deleted_at \
                 ON deleted_blobs(is_local_origin, deleted_at);",
        )?;
    } else {
        tx.execute_batch(sql)?;
    }
    tx.execute_batch(&format!("PRAGMA user_version = {migration_num}"))?;
    tx.commit()?;
    Ok(())
}

fn apply_migrations_to_conn(conn: &Connection) -> Result<()> {
    conn.set_prepared_statement_cache_capacity(64);
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA wal_autocheckpoint=1000;")?;
    let current_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let current_ver = current_version.max(0) as usize;
    if current_ver < MIGRATIONS.len() {
        let pending = &MIGRATIONS[current_ver..];
        for (i, sql) in pending.iter().enumerate() {
            let migration_num = current_ver + i + 1;
            tracing::info!("Running DB migration {}", migration_num);
            apply_migration_step_in_tx(conn, migration_num, sql)?;
        }
    }
    Ok(())
}

/// Compare two node IDs for equivalence regardless of whether they are formatted
/// as base32 or canonical hex.
pub fn is_matching_node_id(id1: &str, id2: &str) -> bool {
    let t1 = id1.trim();
    let t2 = id2.trim();
    if t1.eq_ignore_ascii_case(t2) {
        return true;
    }
    match (t1.parse::<iroh::EndpointId>(), t2.parse::<iroh::EndpointId>()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Convert any base32 or hex NodeId string into its canonical lowercase hex representation.
pub fn to_canonical_node_id(input: &str) -> String {
    let trimmed = input.trim();
    if let Ok(id) = trimmed.parse::<iroh::EndpointId>() {
        id.to_string()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// Migrate and normalize all stored node IDs across SQLite tables to canonical hex format.
pub fn canonicalize_node_ids_in_conn(conn: &Connection) -> Result<()> {
    // 1. local_blobs.owner_node_id
    if let Ok(mut stmt) = conn.prepare("SELECT DISTINCT owner_node_id FROM local_blobs WHERE owner_node_id IS NOT NULL AND owner_node_id != ''") {
        if let Ok(owners) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            let list: Vec<String> = owners.filter_map(|r| r.ok()).collect();
            for owner in list {
                if let Ok(id) = owner.parse::<iroh::EndpointId>() {
                    let canon = id.to_string();
                    if canon != owner {
                        let _ = conn.execute(
                            "UPDATE local_blobs SET owner_node_id = ?1 WHERE owner_node_id = ?2",
                            rusqlite::params![canon, owner],
                        );
                    }
                }
            }
        }
    }

    // 2. file_seeds.peer_node_id
    if let Ok(mut stmt) = conn.prepare("SELECT DISTINCT peer_node_id FROM file_seeds WHERE peer_node_id IS NOT NULL AND peer_node_id != ''") {
        if let Ok(seeders) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            let list: Vec<String> = seeders.filter_map(|r| r.ok()).collect();
            for seeder in list {
                if let Ok(id) = seeder.parse::<iroh::EndpointId>() {
                    let canon = id.to_string();
                    if canon != seeder {
                        let _ = conn.execute(
                            "UPDATE OR IGNORE file_seeds SET peer_node_id = ?1 WHERE peer_node_id = ?2",
                            rusqlite::params![canon, seeder],
                        );
                        let _ = conn.execute(
                            "DELETE FROM file_seeds WHERE peer_node_id = ?1",
                            rusqlite::params![seeder],
                        );
                    }
                }
            }
        }
    }

    // 3. file_delete_votes, file_keep_votes, file_ratings
    for table in &["file_delete_votes", "file_keep_votes", "file_ratings"] {
        let col = "voter_node_id";
        let query = format!("SELECT DISTINCT {col} FROM {table} WHERE {col} IS NOT NULL AND {col} != ''");
        if let Ok(mut stmt) = conn.prepare(&query) {
            if let Ok(voters) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                let list: Vec<String> = voters.filter_map(|r| r.ok()).collect();
                for voter in list {
                    if let Ok(id) = voter.parse::<iroh::EndpointId>() {
                        let canon = id.to_string();
                        if canon != voter {
                            let _ = conn.execute(
                                &format!("UPDATE OR IGNORE {table} SET {col} = ?1 WHERE {col} = ?2"),
                                rusqlite::params![canon, voter],
                            );
                            let _ = conn.execute(
                                &format!("DELETE FROM {table} WHERE {col} = ?1"),
                                rusqlite::params![voter],
                            );
                        }
                    }
                }
            }
        }
    }

    // 4. quarantine_reports
    if let Ok(mut stmt) = conn.prepare("SELECT DISTINCT reporter_node_id FROM quarantine_reports WHERE reporter_node_id IS NOT NULL AND reporter_node_id != ''") {
        if let Ok(reporters) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            let list: Vec<String> = reporters.filter_map(|r| r.ok()).collect();
            for rep in list {
                if let Ok(id) = rep.parse::<iroh::EndpointId>() {
                    let canon = id.to_string();
                    if canon != rep {
                        let _ = conn.execute(
                            "UPDATE OR IGNORE quarantine_reports SET reporter_node_id = ?1 WHERE reporter_node_id = ?2",
                            rusqlite::params![canon, rep],
                        );
                        let _ = conn.execute(
                            "DELETE FROM quarantine_reports WHERE reporter_node_id = ?1",
                            rusqlite::params![rep],
                        );
                    }
                }
            }
        }
    }

    // 5. seeding_receipts
    for col in &["seeder_node_id", "recipient_node_id"] {
        let query = format!("SELECT DISTINCT {col} FROM seeding_receipts WHERE {col} IS NOT NULL AND {col} != ''");
        if let Ok(mut stmt) = conn.prepare(&query) {
            if let Ok(nodes) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                let list: Vec<String> = nodes.filter_map(|r| r.ok()).collect();
                for node in list {
                    if let Ok(id) = node.parse::<iroh::EndpointId>() {
                        let canon = id.to_string();
                        if canon != node {
                            let _ = conn.execute(
                                &format!("UPDATE seeding_receipts SET {col} = ?1 WHERE {col} = ?2"),
                                rusqlite::params![canon, node],
                            );
                        }
                    }
                }
            }
        }
    }

    // 6. peer_versions
    if let Ok(mut stmt) = conn.prepare("SELECT DISTINCT node_id FROM peer_versions WHERE node_id IS NOT NULL AND node_id != ''") {
        if let Ok(nodes) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            let list: Vec<String> = nodes.filter_map(|r| r.ok()).collect();
            for node in list {
                if let Ok(id) = node.parse::<iroh::EndpointId>() {
                    let canon = id.to_string();
                    if canon != node {
                        let _ = conn.execute(
                            "UPDATE OR IGNORE peer_versions SET node_id = ?1 WHERE node_id = ?2",
                            rusqlite::params![canon, node],
                        );
                        let _ = conn.execute(
                            "DELETE FROM peer_versions WHERE node_id = ?1",
                            rusqlite::params![node],
                        );
                    }
                }
            }
        }
    }

    // 7. bootstrap_peer in settings
    if let Ok(val) = conn.query_row::<String, _, _>(
        "SELECT value FROM settings WHERE key = 'bootstrap_peer'",
        [],
        |r| r.get(0),
    ) {
        if let Ok(id) = val.trim().parse::<iroh::EndpointId>() {
            let canon = id.to_string();
            if canon != val.trim() {
                let _ = conn.execute(
                    "UPDATE settings SET value = ?1 WHERE key = 'bootstrap_peer'",
                    rusqlite::params![canon],
                );
            }
        }
    }

    // 8. deleted_blobs.owner_node_id
    if let Ok(mut stmt) = conn.prepare(
        "SELECT DISTINCT owner_node_id FROM deleted_blobs WHERE owner_node_id IS NOT NULL AND owner_node_id != ''",
    ) {
        if let Ok(owners) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            let list: Vec<String> = owners.filter_map(|r| r.ok()).collect();
            for owner in list {
                if let Ok(id) = owner.trim().parse::<iroh::EndpointId>() {
                    let canon = id.to_string();
                    if canon != owner {
                        let _ = conn.execute(
                            "UPDATE deleted_blobs SET owner_node_id = ?1 WHERE owner_node_id = ?2",
                            rusqlite::params![canon, owner],
                        );
                    }
                }
            }
        }
    }

    // 9. virtual_folders.owner_node_id
    if let Ok(mut stmt) = conn.prepare(
        "SELECT DISTINCT owner_node_id FROM virtual_folders WHERE owner_node_id IS NOT NULL AND owner_node_id != ''",
    ) {
        if let Ok(owners) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            let list: Vec<String> = owners.filter_map(|r| r.ok()).collect();
            for owner in list {
                if let Ok(id) = owner.trim().parse::<iroh::EndpointId>() {
                    let canon = id.to_string();
                    if canon != owner {
                        let _ = conn.execute(
                            "UPDATE virtual_folders SET owner_node_id = ?1 WHERE owner_node_id = ?2",
                            rusqlite::params![canon, owner],
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

/// Remove orphaned rows in `quarantine_reports`, `file_ratings`, `file_delete_votes`,
/// `file_keep_votes`, `file_seeds`, `seeding_receipts`, and `catalog_entry_senders`
/// whose `hash` is no longer present in `local_blobs`.
pub fn sweep_orphaned_blob_metadata_in_conn(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM quarantine_reports WHERE hash NOT IN (SELECT hash FROM local_blobs)",
        [],
    )?;
    conn.execute(
        "DELETE FROM file_ratings WHERE hash NOT IN (SELECT hash FROM local_blobs)",
        [],
    )?;
    conn.execute(
        "DELETE FROM file_delete_votes WHERE hash NOT IN (SELECT hash FROM local_blobs)",
        [],
    )?;
    conn.execute(
        "DELETE FROM file_keep_votes WHERE hash NOT IN (SELECT hash FROM local_blobs)",
        [],
    )?;
    conn.execute(
        "DELETE FROM file_seeds WHERE hash NOT IN (SELECT hash FROM local_blobs)",
        [],
    )?;
    conn.execute(
        "DELETE FROM seeding_receipts WHERE hash NOT IN (SELECT hash FROM local_blobs)",
        [],
    )?;
    conn.execute(
        "DELETE FROM catalog_entry_senders WHERE hash NOT IN (SELECT hash FROM local_blobs)",
        [],
    )?;
    Ok(())
}

/// Thread-safe SQLite database wrapper supporting multi-network isolation.
#[derive(Debug)]
pub struct Database {
    /// Serializes `switch_network` / `network_secret` / multi-workspace sync transitions against
    /// generation-scoped catalog/peer mutations so in-flight sync handlers can never write into
    /// a newly switched or disabled DB.
    /// Lock order: `network_switch_lock` -> `conn` -> `active_network_secret` -> `background_dbs` -> `sync_enabled_secrets`.
    network_switch_lock: Arc<RwLock<()>>,
    conn: Mutex<Connection>,
    data_dir: PathBuf,
    /// Actual on-disk SQLite file path currently backing `conn` (used by cross-workspace checks
    /// so `self.conn` is never mistaken for another workspace even if `network_secret` changes in-place).
    active_db_path: Mutex<PathBuf>,
    active_network_secret: Mutex<String>,
    lock_acquisitions: AtomicUsize,
    network_generation: Arc<AtomicU64>,
    /// Open SQLite handles for non-active workspaces enabled for simultaneous background sync.
    background_dbs: RwLock<HashMap<String, Arc<Database>>>,
    /// Explicit set of workspace secrets enabled for simultaneous background syncing
    /// (persisted to `sync_workspaces.json`). Empty means single-active-workspace mode.
    sync_enabled_secrets: RwLock<HashSet<String>>,
    /// App-global network profile (override + SSID rules) shared by the primary DB and
    /// all background workspace handles so stale per-workspace settings never clobber Campus Stealth.
    shared_profile: Arc<RwLock<GlobalNetworkProfile>>,
    /// User-assigned friendly names for private workspaces, keyed by opaque `hex(swarm_id)`
    /// (persisted to `workspace_names.json` with owner-only permissions; never stores secrets).
    workspace_names: Arc<RwLock<HashMap<String, String>>>,
    /// App-global updater metadata (`GLOBAL_UPDATER_KEYS`) shared across the primary DB and
    /// all background workspace handles, persisted atomically to `<data_dir>/updater_state.json`.
    updater_state: Arc<RwLock<BTreeMap<String, String>>>,
}

impl Database {
    /// Tighten permissions on an existing sensitive state or SQLite database file (owner-only).
    /// Refuses to follow symlinks or Windows NTFS junctions so startup hardening can never
    /// mutate permissions on arbitrary targets outside `data_dir`.
    fn restrict_existing_private_file(path: &Path) {
        if fs::symlink_metadata(path).is_err()
            || crate::storage::path_utils::is_symlink_or_junction(path)
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        #[cfg(windows)]
        {
            let _ = crate::p2p::identity::restrict_file_to_current_user(path);
        }
    }

    /// Load or seed the app-global network profile from `network_profile.json` (or initial DB).
    fn load_or_seed_global_profile(data_dir: &Path, conn: &Connection) -> GlobalNetworkProfile {
        let profile_path = data_dir.join(GLOBAL_NETWORK_PROFILE_FILE);
        if profile_path.exists() {
            Self::restrict_existing_private_file(&profile_path);
            if let Ok(content) = fs::read_to_string(&profile_path) {
                if let Ok(parsed) = serde_json::from_str::<GlobalNetworkProfile>(&content) {
                    return parsed;
                }
            }
        }
        let mut seeded = GlobalNetworkProfile {
            profile_override: conn
                .query_row::<String, _, _>(
                    "SELECT value FROM settings WHERE key = 'network_profile_override'",
                    [],
                    |r| r.get(0),
                )
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            ssid_rules: HashMap::new(),
        };
        for ssid in DEFAULT_CAMPUS_SSIDS {
            seeded
                .ssid_rules
                .insert((*ssid).to_string(), "campus".to_string());
        }
        let mut had_db_rules = false;
        if let Ok(mut stmt) = conn.prepare("SELECT ssid, profile FROM network_ssid_rules") {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (ssid, prof) in rows.flatten() {
                    if seeded.ssid_rules.get(&ssid).map(String::as_str) != Some(prof.as_str()) {
                        had_db_rules = true;
                    }
                    seeded.ssid_rules.insert(ssid, prof);
                }
            }
        }
        // Persist migrated global profile immediately on first upgrade launch when custom
        // override/rules exist so switching workspaces before editing never drops them.
        if (seeded.profile_override.is_some() || had_db_rules)
            && !data_dir.as_os_str().is_empty()
            && data_dir.is_dir()
        {
            if let Ok(json) = serde_json::to_string_pretty(&seeded) {
                let _ = Self::write_private_file(&profile_path, json.as_bytes());
            }
        }
        seeded
    }

    fn persist_global_profile(&self, profile: &GlobalNetworkProfile) -> Result<()> {
        if self.data_dir.as_os_str().is_empty() || !self.data_dir.is_dir() {
            return Ok(());
        }
        let path = self.data_dir.join(GLOBAL_NETWORK_PROFILE_FILE);
        let json = serde_json::to_string_pretty(profile)?;
        Self::write_private_file(&path, json.as_bytes())
    }

    /// Read the app-global manual network profile override (`"campus"` / `"trusted"`).
    pub fn global_network_profile_override(&self) -> Option<String> {
        self.shared_profile
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .profile_override
            .clone()
    }

    /// Look up an SSID rule from the app-global network profile.
    pub fn global_ssid_rule(&self, ssid: &str) -> Option<String> {
        self.shared_profile
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .ssid_rules
            .get(ssid.trim())
            .cloned()
    }

    /// Return all SSID rules from the authoritative app-global network profile.
    pub fn list_global_ssid_rules(&self) -> Vec<(String, String)> {
        self.shared_profile
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .ssid_rules
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Persist a single SSID rule into the app-global network profile.
    pub fn set_global_ssid_rule(&self, ssid: &str, profile: &str) -> Result<()> {
        let mut guard = self
            .shared_profile
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .ssid_rules
            .insert(ssid.trim().to_string(), profile.to_string());
        self.persist_global_profile(&guard)
    }

    /// Delete a single SSID rule from the app-global network profile.
    pub fn delete_global_ssid_rule(&self, ssid: &str) -> Result<()> {
        let mut guard = self
            .shared_profile
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.ssid_rules.remove(ssid.trim());
        self.persist_global_profile(&guard)
    }

    /// Load persisted user-assigned private workspace names from `workspace_names.json`.
    fn load_workspace_names(data_dir: &Path) -> HashMap<String, String> {
        let path = data_dir.join(WORKSPACE_NAMES_FILE);
        if !path.exists() {
            return HashMap::new();
        }
        Self::restrict_existing_private_file(&path);
        let Ok(content) = fs::read_to_string(&path) else {
            return HashMap::new();
        };
        let Ok(raw) = serde_json::from_str::<HashMap<String, String>>(&content) else {
            return HashMap::new();
        };
        raw.into_iter()
            .filter_map(|(k, v)| {
                let k_norm = k.trim().to_ascii_lowercase();
                let v_trimmed = v.trim().to_string();
                if k_norm.len() == 64
                    && k_norm.bytes().all(|b| b.is_ascii_hexdigit())
                    && !v_trimmed.is_empty()
                    && v_trimmed.chars().count() <= MAX_WORKSPACE_NAME_LEN
                    && !v_trimmed.chars().any(is_forbidden_workspace_name_char)
                {
                    Some((k_norm, v_trimmed))
                } else {
                    None
                }
            })
            .collect()
    }

    fn persist_workspace_names(&self, names: &HashMap<String, String>) -> Result<()> {
        if self.data_dir.as_os_str().is_empty() || !self.data_dir.is_dir() {
            return Ok(());
        }
        let path = self.data_dir.join(WORKSPACE_NAMES_FILE);
        if names.is_empty() {
            if path.exists() {
                let _ = fs::remove_file(&path);
            }
            return Ok(());
        }
        let sorted: std::collections::BTreeMap<&String, &String> = names.iter().collect();
        let json = serde_json::to_string_pretty(&sorted)?;
        Self::write_private_file(&path, json.as_bytes())
    }

    /// Return the user-assigned display name for a private workspace, if any.
    pub fn get_workspace_name(&self, secret: &str) -> Option<String> {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            return None;
        }
        let key = hex::encode(swarm_id_for_secret(trimmed));
        self.workspace_names
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .filter(|name| name.as_str() != trimmed)
            .cloned()
    }

    /// Assign or clear (when `name` is blank) a local display name for a private workspace.
    pub fn set_workspace_name(&self, secret: &str, name: &str) -> Result<Option<String>> {
        let validated = validate_workspace_name(secret, name)?;
        let key = hex::encode(swarm_id_for_secret(secret.trim()));
        let mut guard = self
            .workspace_names
            .write()
            .unwrap_or_else(|e| e.into_inner());
        match &validated {
            Some(label) => {
                guard.insert(key, label.clone());
            }
            None => {
                guard.remove(&key);
            }
        }
        self.persist_workspace_names(&guard)?;
        Ok(validated)
    }

    /// Delete any legacy `update_*` rows from a workspace SQLite `settings` table.
    fn delete_legacy_updater_rows_in_conn(conn: &Connection) {
        for &key in GLOBAL_UPDATER_KEYS {
            let _ = conn.execute("DELETE FROM settings WHERE key = ?1", params![key]);
        }
    }

    /// Load app-global updater state from `<data_dir>/updater_state.json`, or on first launch
    /// after upgrade (when the JSON file does not yet exist) migrate any legacy `update_*` rows
    /// from the opened workspace database and remove them from SQLite.
    fn load_or_migrate_updater_state(
        data_dir: &Path,
        conn: &Connection,
    ) -> BTreeMap<String, String> {
        let path = data_dir.join(UPDATER_STATE_FILE);
        if fs::symlink_metadata(&path).is_ok() {
            if crate::storage::path_utils::is_symlink_or_junction(&path) {
                tracing::warn!(
                    "Refusing to follow symlink/junction at global updater_state.json; falling back to empty updater state"
                );
                Self::delete_legacy_updater_rows_in_conn(conn);
                return BTreeMap::new();
            }
            Self::restrict_existing_private_file(&path);
            let loaded = match fs::read_to_string(&path) {
                Ok(content) if content.trim().is_empty() => {
                    tracing::warn!(
                        "Global updater_state.json is empty; falling back to empty updater state"
                    );
                    BTreeMap::new()
                }
                Ok(content) => match serde_json::from_str::<BTreeMap<String, String>>(&content) {
                    Ok(raw) => raw
                        .into_iter()
                        .filter(|(k, _)| is_global_updater_key(k))
                        .collect(),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "Global updater_state.json is corrupted; falling back to empty updater state"
                        );
                        BTreeMap::new()
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Failed to read global updater_state.json; falling back to empty updater state"
                    );
                    BTreeMap::new()
                }
            };
            // Scrub any lingering legacy updater rows from SQLite without importing them.
            Self::delete_legacy_updater_rows_in_conn(conn);
            return loaded;
        }

        let mut migrated = BTreeMap::new();
        for &key in GLOBAL_UPDATER_KEYS {
            if let Ok(val) = conn.query_row::<String, _, _>(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            ) {
                migrated.insert(key.to_string(), val);
            }
        }

        if !migrated.is_empty() && !data_dir.as_os_str().is_empty() && data_dir.is_dir() {
            match serde_json::to_string_pretty(&migrated)
                .map_err(anyhow::Error::from)
                .and_then(|json| Self::write_private_file(&path, json.as_bytes()))
            {
                Ok(()) => {
                    Self::delete_legacy_updater_rows_in_conn(conn);
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Failed to persist migrated global updater_state.json"
                    );
                }
            }
        }

        migrated
    }

    fn persist_updater_state(&self, state: &BTreeMap<String, String>) -> Result<()> {
        if self.data_dir.as_os_str().is_empty() || !self.data_dir.is_dir() {
            return Ok(());
        }
        let path = self.data_dir.join(UPDATER_STATE_FILE);
        let json = serde_json::to_string_pretty(state)?;
        Self::write_private_file(&path, json.as_bytes())
    }

    /// Atomically apply multiple global updater setting updates/deletions in a single
    /// `<data_dir>/updater_state.json` write + rename.
    pub fn update_global_updater_settings(&self, updates: &[(&str, Option<&str>)]) -> Result<()> {
        for (key, _) in updates {
            if !is_global_updater_key(key) {
                anyhow::bail!("Key '{key}' is not a global updater setting");
            }
        }
        let mut guard = self
            .updater_state
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
        for (key, value) in updates {
            match value {
                Some(v) => {
                    next.insert((*key).to_string(), (*v).to_string());
                }
                None => {
                    next.remove(*key);
                }
            }
        }
        self.persist_updater_state(&next)?;
        *guard = next;
        Ok(())
    }

    /// Open the SQLite database for the active or default network and run pending migrations.
    pub fn open(path: &Path) -> Result<Self> {
        let data_dir = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };

        // Audit permissions on persisted sensitive state files on startup (MEDIUM-3)
        let active_txt = data_dir.join("active_network.txt");
        Self::restrict_existing_private_file(&active_txt);
        Self::restrict_existing_private_file(&data_dir.join("known_networks.json"));
        let sync_file = data_dir.join(SYNC_WORKSPACES_FILE);
        Self::restrict_existing_private_file(&sync_file);

        // Determine active network secret from active_network.txt if present
        let initial_secret = if active_txt.exists() {
            fs::read_to_string(&active_txt).unwrap_or_default().trim().to_string()
        } else {
            String::new()
        };

        let target_db_file = if initial_secret.is_empty() {
            if data_dir.join("p2pstud.db").exists() {
                data_dir.join("p2pstud.db")
            } else {
                data_dir.join("p2pstud_default.db")
            }
        } else {
            let hash = iroh_blobs::Hash::new(format!("p2pstud-net-secret:{initial_secret}").as_bytes());
            let short = &hash.to_hex()[..16];
            data_dir.join(format!("p2pstud_net_{short}.db"))
        };

        let conn = Connection::open(&target_db_file)
            .with_context(|| format!("opening SQLite at {}", target_db_file.display()))?;
        Self::restrict_existing_private_file(&target_db_file);

        apply_migrations_to_conn(&conn)?;
        canonicalize_node_ids_in_conn(&conn)?;
        sweep_orphaned_blob_metadata_in_conn(&conn)?;

        // Ensure settings.network_secret matches initial_secret on startup (MEDIUM-4)
        conn.execute(
            "INSERT INTO settings(key, value) VALUES('network_secret', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![&initial_secret],
        )?;

        let shared_profile = Arc::new(RwLock::new(Self::load_or_seed_global_profile(
            &data_dir, &conn,
        )));
        let workspace_names = Arc::new(RwLock::new(Self::load_workspace_names(&data_dir)));
        let updater_state = Arc::new(RwLock::new(Self::load_or_migrate_updater_state(
            &data_dir, &conn,
        )));

        // Load persisted multi-workspace background sync selection if present, pruning
        // nonexistent DB files and enforcing MAX_SYNC_WORKSPACES (HIGH-4, MEDIUM-4).
        let raw_sync_list: Vec<String> = if sync_file.exists() {
            fs::read_to_string(&sync_file)
                .ok()
                .and_then(|content| serde_json::from_str::<Vec<String>>(&content).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let db = Database {
            network_switch_lock: Arc::new(RwLock::new(())),
            conn: Mutex::new(conn),
            data_dir,
            active_db_path: Mutex::new(target_db_file),
            active_network_secret: Mutex::new(initial_secret.clone()),
            lock_acquisitions: AtomicUsize::new(0),
            network_generation: Arc::new(AtomicU64::new(0)),
            background_dbs: RwLock::new(HashMap::new()),
            sync_enabled_secrets: RwLock::new(HashSet::new()),
            shared_profile,
            workspace_names,
            updater_state,
        };

        let mut initial_sync_set = HashSet::new();
        let mut pruned_any = false;
        let max_background = MAX_SYNC_WORKSPACES.saturating_sub(1);
        for s in raw_sync_list {
            let trimmed = s.trim().to_string();
            if trimmed.len() > MAX_NETWORK_SECRET_LEN {
                pruned_any = true;
                continue;
            }
            if trimmed != initial_secret {
                let bg_path = db.get_network_db_path(&trimmed);
                if !bg_path.exists() {
                    pruned_any = true;
                    continue;
                }
            }
            // Enforce MAX_SYNC_WORKSPACES - 1 background-opted workspaces so that
            // active + background never exceeds MAX_SYNC_WORKSPACES across any switch.
            if !initial_sync_set.contains(&trimmed) && initial_sync_set.len() >= max_background {
                pruned_any = true;
                continue;
            }
            initial_sync_set.insert(trimmed);
        }
        {
            let mut sync_guard = db
                .sync_enabled_secrets
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *sync_guard = initial_sync_set.clone();
        }
        if pruned_any {
            let _ = db.persist_sync_workspaces(&initial_sync_set);
        }

        let _ = db.register_known_network(&initial_secret);
        db.migrate_global_onboarding_complete();

        // Open persistent SQLite handles for any background sync-enabled workspaces
        if !initial_sync_set.is_empty() {
            let mut bg_guard = db.background_dbs.write().unwrap_or_else(|e| e.into_inner());
            for secret in &initial_sync_set {
                if secret != &initial_secret {
                    match db.open_background_handle(secret) {
                        Ok(bg_db) => {
                            bg_guard.insert(secret.clone(), bg_db);
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "Failed to open background workspace database on startup"
                            );
                        }
                    }
                }
            }
        }

        Ok(db)
    }

    /// Open a dedicated background `Database` handle for a non-active workspace that shares
    /// `network_switch_lock`, `network_generation`, and `shared_profile` with the primary `Database`.
    fn open_background_handle(&self, secret: &str) -> Result<Arc<Database>> {
        let trimmed = secret.trim().to_string();
        let target_db_file = self.get_network_db_path(&trimmed);
        let conn = Connection::open(&target_db_file)
            .with_context(|| format!("opening background workspace SQLite at {}", target_db_file.display()))?;
        Self::restrict_existing_private_file(&target_db_file);
        apply_migrations_to_conn(&conn)?;
        canonicalize_node_ids_in_conn(&conn)?;
        sweep_orphaned_blob_metadata_in_conn(&conn)?;
        conn.execute(
            "INSERT INTO settings(key, value) VALUES('network_secret', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![&trimmed],
        )?;
        Self::delete_legacy_updater_rows_in_conn(&conn);
        Ok(Arc::new(Database {
            network_switch_lock: Arc::clone(&self.network_switch_lock),
            conn: Mutex::new(conn),
            data_dir: self.data_dir.clone(),
            active_db_path: Mutex::new(target_db_file),
            active_network_secret: Mutex::new(trimmed),
            lock_acquisitions: AtomicUsize::new(0),
            network_generation: Arc::clone(&self.network_generation),
            background_dbs: RwLock::new(HashMap::new()),
            sync_enabled_secrets: RwLock::new(HashSet::new()),
            shared_profile: Arc::clone(&self.shared_profile),
            workspace_names: Arc::clone(&self.workspace_names),
            updater_state: Arc::clone(&self.updater_state),
        }))
    }

    /// Fail-closed cross-workspace reference check for the shared `FsStore` (HIGH-1).
    ///
    /// Returns `true` if `hash` (case-insensitive) is still referenced in `local_blobs` of ANY
    /// other workspace database (open background DBs or on-disk `p2pstud*.db` files in `data_dir`),
    /// OR if an I/O / SQLite error prevents verifying another workspace DB.
    pub fn is_hash_referenced_in_other_workspaces(&self, hash: &str) -> bool {
        let lower_hash = hash.trim().to_ascii_lowercase();
        if lower_hash.is_empty() {
            return false;
        }
        let my_secret = self.active_network_secret();
        let my_db_path = self.active_db_path.lock().unwrap().clone();
        let my_db_name = my_db_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        // 1. Check already-open background DB handles first
        let mut checked_filenames = HashSet::new();
        checked_filenames.insert(my_db_name.clone());
        let bg_handles: Vec<(String, Arc<Database>)> = self
            .background_dbs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        for (secret, bg_db) in bg_handles {
            if secret == my_secret {
                continue;
            }
            if let Some(fname) = self
                .get_network_db_path(&secret)
                .file_name()
                .and_then(|n| n.to_str())
            {
                checked_filenames.insert(fname.to_string());
            }
            let conn = bg_db.conn.lock().unwrap();
            let exists: Result<bool, rusqlite::Error> = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_blobs WHERE LOWER(hash) = ?1)",
                params![&lower_hash],
                |r| r.get(0),
            );
            match exists {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return true, // Fail closed
            }
        }

        // 2. Scan all other `p2pstud*.db` files in `data_dir` (covers primary DB when called
        //    from a background handle, plus any inactive/unloaded workspace DBs on disk).
        if self.data_dir.as_os_str().is_empty() || !self.data_dir.is_dir() {
            return false;
        }
        let Ok(entries) = fs::read_dir(&self.data_dir) else {
            return true; // Fail closed on directory read error
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return true;
            };
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !(fname.starts_with("p2pstud") && fname.ends_with(".db")) {
                continue;
            }
            if checked_filenames.contains(fname) {
                continue;
            }
            let Ok(conn) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            else {
                return true; // Fail closed if another workspace DB cannot be opened
            };
            let exists: Result<bool, rusqlite::Error> = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_blobs WHERE LOWER(hash) = ?1)",
                params![&lower_hash],
                |r| r.get(0),
            );
            match exists {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return true, // Fail closed
            }
        }
        false
    }

    /// Persist the explicit multi-workspace sync selection to `sync_workspaces.json`.
    fn persist_sync_workspaces(&self, set: &HashSet<String>) -> Result<()> {
        let path = self.data_dir.join(SYNC_WORKSPACES_FILE);
        if set.is_empty() {
            if path.exists() {
                let _ = fs::remove_file(&path);
            }
            return Ok(());
        }
        let mut sorted: Vec<String> = set.iter().cloned().collect();
        sorted.sort();
        let json = serde_json::to_string_pretty(&sorted)?;
        Self::write_private_file(&path, json.as_bytes())
    }

    /// Return the opaque `SwarmId` for this database handle's workspace.
    pub fn swarm_id(&self) -> SwarmId {
        swarm_id_for_secret(&self.active_network_secret())
    }

    /// Return whether `secret` is currently enabled for syncing (either as the active workspace
    /// or as a selected background-sync workspace).
    pub fn is_workspace_sync_enabled(&self, secret: &str) -> bool {
        let trimmed = secret.trim();
        if trimmed == self.active_network_secret() {
            return true;
        }
        self.sync_enabled_secrets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(trimmed)
    }

    /// Enable or disable simultaneous background syncing for a workspace.
    ///
    /// - The currently active (viewed) workspace is always syncing and cannot be disabled until
    ///   the user switches to another workspace.
    /// - Enabling a non-active workspace opens a persistent SQLite handle in `background_dbs`,
    ///   records ONLY the requested workspace in `sync_workspaces.json` (never implicitly
    ///   enrolling the currently active workspace), and advances `network_generation` so the
    ///   P2P router remounts immediately.
    pub fn set_workspace_sync_enabled(&self, secret: &str, enabled: bool) -> Result<()> {
        let trimmed = secret.trim().to_string();
        if trimmed.len() > MAX_NETWORK_SECRET_LEN {
            anyhow::bail!("Workspace passphrase exceeds maximum length ({MAX_NETWORK_SECRET_LEN} bytes).");
        }

        let _switch_guard = self
            .network_switch_lock
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let active = self.active_network_secret.lock().unwrap().clone();

        if !enabled && trimmed == active {
            anyhow::bail!(
                "Cannot disable syncing on the currently active workspace. Switch to another workspace first."
            );
        }

        let mut bg_guard = self.background_dbs.write().unwrap_or_else(|e| e.into_inner());
        let mut sync_guard = self
            .sync_enabled_secrets
            .write()
            .unwrap_or_else(|e| e.into_inner());

        if enabled {
            let max_background = MAX_SYNC_WORKSPACES.saturating_sub(1);
            if !sync_guard.contains(&trimmed) && sync_guard.len() >= max_background {
                anyhow::bail!(
                    "Cannot enable more than {MAX_SYNC_WORKSPACES} simultaneous workspaces. Disable another workspace first."
                );
            }
            if trimmed != active && !bg_guard.contains_key(&trimmed) {
                let bg_db = self.open_background_handle(&trimmed)?;
                bg_guard.insert(trimmed.clone(), bg_db);
            }
            // Only enroll the requested workspace in background sync; switching away from
            // `active` later must NOT silently enable background sync on `active`.
            sync_guard.insert(trimmed.clone());
            let _ = self.register_known_network(&trimmed);
        } else {
            sync_guard.remove(&trimmed);
            bg_guard.remove(&trimmed);
        }

        self.persist_sync_workspaces(&sync_guard)?;
        self.network_generation.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Return all workspaces currently enabled for syncing: `(secret, Arc<Database>)`.
    /// The active workspace is always first, followed by background sync-enabled workspaces
    /// sorted deterministically by secret.
    pub fn enabled_sync_workspaces(self: &Arc<Self>) -> Vec<(String, Arc<Database>)> {
        let _switch_guard = self
            .network_switch_lock
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let active_secret = self.active_network_secret.lock().unwrap().clone();
        let bg_guard = self.background_dbs.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(1 + bg_guard.len());
        out.push((active_secret.clone(), Arc::clone(self)));
        let mut bg_entries: Vec<(String, Arc<Database>)> = bg_guard
            .iter()
            .filter(|(k, _)| **k != active_secret)
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        bg_entries.sort_by(|a, b| a.0.cmp(&b.0));
        out.extend(bg_entries);
        out
    }

    /// Return the list of workspace secrets currently enabled for syncing (active first).
    pub fn enabled_sync_secrets(&self) -> Vec<String> {
        let _switch_guard = self
            .network_switch_lock
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let active_secret = self.active_network_secret.lock().unwrap().clone();
        let sync_guard = self
            .sync_enabled_secrets
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut out = vec![active_secret.clone()];
        let mut others: Vec<String> = sync_guard
            .iter()
            .filter(|s| **s != active_secret)
            .cloned()
            .collect();
        others.sort();
        out.extend(others);
        out
    }

    /// Path to the app-global onboarding completion state file inside `data_dir`.
    fn onboarding_complete_path(&self) -> PathBuf {
        self.data_dir.join(ONBOARDING_COMPLETE_FILE)
    }

    /// Read the app-global onboarding completion state if present and non-empty.
    fn read_global_onboarding_complete(&self) -> Option<String> {
        let path = self.onboarding_complete_path();
        if !path.exists() {
            return None;
        }
        fs::read_to_string(&path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Persist the app-global onboarding completion state with owner-only permissions.
    fn write_global_onboarding_complete(&self, value: &str) -> Result<()> {
        let trimmed = value.trim();
        let path = self.onboarding_complete_path();
        Self::write_private_file(&path, trimmed.as_bytes())
    }

    /// Query a SQLite connection for `onboarding_complete = 'true'`.
    fn conn_has_onboarding_complete(conn: &Connection) -> bool {
        conn.query_row::<String, _, _>(
            "SELECT value FROM settings WHERE key = ?1",
            params![ONBOARDING_COMPLETE_KEY],
            |row| row.get(0),
        )
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    }

    /// Monotonic counter incremented atomically whenever `switch_network` swaps the active SQLite connection.
    pub fn network_generation(&self) -> u64 {
        self.network_generation.load(Ordering::SeqCst)
    }

    /// Execute `f` while holding a read guard on `network_switch_lock` ONLY if the active
    /// `network_generation` still equals `expected_gen`. Returns `None` if a network switch
    /// occurred, eliminating TOCTOU between generation verification and SQLite writes (F-03).
    pub fn run_for_generation<T, F>(&self, expected_gen: u64, f: F) -> Option<T>
    where
        F: FnOnce() -> T,
    {
        let _guard = self
            .network_switch_lock
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if self.network_generation.load(Ordering::SeqCst) != expected_gen {
            return None;
        }
        Some(f())
    }

    /// Execute `f(&Connection)` under `network_switch_lock` + `conn` ONLY if `network_generation`
    /// still matches `expected_gen`.
    pub fn with_conn_for_gen<T, F>(&self, expected_gen: u64, f: F) -> Option<T>
    where
        F: FnOnce(&Connection) -> T,
    {
        let _switch_guard = self
            .network_switch_lock
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let conn = self.conn.lock().unwrap();
        if self.network_generation.load(Ordering::SeqCst) != expected_gen {
            return None;
        }
        Some(f(&conn))
    }

    /// Re-run schema migrations and node-ID canonicalization on the active SQLite connection
    /// (e.g. immediately after restoring a backup database).
    pub fn ensure_migrations_current(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        apply_migrations_to_conn(&conn)?;
        canonicalize_node_ids_in_conn(&conn)?;
        sweep_orphaned_blob_metadata_in_conn(&conn)?;
        Ok(())
    }

    /// One-time migration: when the global onboarding marker file is missing, inspect
    /// the active database, both default public database filenames (`p2pstud.db` and
    /// `p2pstud_default.db`), and any databases listed in `known_networks.json`.
    /// If any database records `onboarding_complete = 'true'`, write `'true'` to the
    /// global marker file and mirror it into the active database.
    fn migrate_global_onboarding_complete(&self) {
        if self.read_global_onboarding_complete().is_some() {
            return;
        }

        let mut completed = {
            let conn = self.conn.lock().unwrap();
            Self::conn_has_onboarding_complete(&conn)
        };

        if !completed {
            let active_secret = self.active_network_secret();
            let active_db_path = self.get_network_db_path(&active_secret);

            let mut candidate_paths = HashSet::new();
            candidate_paths.insert(self.data_dir.join("p2pstud.db"));
            candidate_paths.insert(self.data_dir.join("p2pstud_default.db"));

            let registry_path = self.data_dir.join("known_networks.json");
            if registry_path.exists() {
                if let Ok(content) = fs::read_to_string(&registry_path) {
                    if let Ok(known) = serde_json::from_str::<Vec<String>>(&content) {
                        for secret in known {
                            candidate_paths.insert(self.get_network_db_path(&secret));
                        }
                    }
                }
            }

            for candidate in candidate_paths {
                if candidate == active_db_path || !candidate.exists() {
                    continue;
                }
                if let Ok(conn) =
                    Connection::open_with_flags(&candidate, OpenFlags::SQLITE_OPEN_READ_ONLY)
                {
                    if Self::conn_has_onboarding_complete(&conn) {
                        completed = true;
                        break;
                    }
                }
            }
        }

        if completed {
            let _ = self.write_global_onboarding_complete("true");
            let conn = self.conn.lock().unwrap();
            let _ = conn.execute(
                "INSERT INTO settings(key, value) VALUES(?1, 'true')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![ONBOARDING_COMPLETE_KEY],
            );
        }
    }

    /// Return the currently active network secret passphrase.
    pub fn active_network_secret(&self) -> String {
        self.active_network_secret.lock().unwrap().clone()
    }

    /// Return `true` when this database handle is attached to the unauthenticated open swarm
    /// (empty network secret). Authenticated private workspaces return `false`.
    pub fn is_open_swarm(&self) -> bool {
        self.active_network_secret
            .lock()
            .unwrap()
            .trim()
            .is_empty()
    }

    /// Resolve the database path for a given network secret (AUDIT-53: unified precedence with `Database::open`).
    pub fn get_network_db_path(&self, secret: &str) -> PathBuf {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            if self.data_dir.join("p2pstud.db").exists() {
                self.data_dir.join("p2pstud.db")
            } else {
                self.data_dir.join("p2pstud_default.db")
            }
        } else {
            let hash = iroh_blobs::Hash::new(format!("p2pstud-net-secret:{trimmed}").as_bytes());
            let short = &hash.to_hex()[..16];
            self.data_dir.join(format!("p2pstud_net_{short}.db"))
        }
    }

    /// Atomically write a sensitive local state file with owner-only permissions (AUDIT-59).
    fn write_private_file(path: &Path, content: &[u8]) -> Result<()> {
        use std::io::Write;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut tmp = tempfile::Builder::new()
            .prefix(".p2pstud_tmp_")
            .tempfile_in(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(windows)]
        {
            crate::p2p::identity::restrict_file_to_current_user(tmp.path())?;
        }
        tmp.write_all(content)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Register a network secret in known_networks.json.
    fn register_known_network(&self, secret: &str) -> Result<()> {
        let registry_path = self.data_dir.join("known_networks.json");
        let mut known: Vec<String> = if registry_path.exists() {
            let content = fs::read_to_string(&registry_path).unwrap_or_default();
            serde_json::from_str(&content).unwrap_or_default()
        } else {
            Vec::new()
        };

        let trimmed = secret.trim().to_string();
        if !known.contains(&trimmed) {
            known.push(trimmed);
            let json = serde_json::to_string_pretty(&known)?;
            let _ = Self::write_private_file(&registry_path, json.as_bytes());
        }
        Ok(())
    }

    /// Switch active network database.
    pub fn switch_network(&self, new_secret: &str) -> Result<()> {
        let trimmed = new_secret.trim().to_string();
        if trimmed.len() > MAX_NETWORK_SECRET_LEN {
            anyhow::bail!("Workspace passphrase exceeds maximum length ({MAX_NETWORK_SECRET_LEN} bytes).");
        }
        let target_db_file = self.get_network_db_path(&trimmed);

        let new_conn = Connection::open(&target_db_file)
            .with_context(|| format!("opening target database {}", target_db_file.display()))?;
        Self::restrict_existing_private_file(&target_db_file);

        apply_migrations_to_conn(&new_conn)?;
        canonicalize_node_ids_in_conn(&new_conn)?;
        sweep_orphaned_blob_metadata_in_conn(&new_conn)?;

        // Ensure settings in target DB record its own network_secret
        new_conn.execute(
            "INSERT INTO settings(key, value) VALUES('network_secret', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![&trimmed],
        )?;
        // Remove any legacy updater rows in the target workspace DB without importing them.
        Self::delete_legacy_updater_rows_in_conn(&new_conn);

        // Mirror global onboarding completion into the target DB for downgrade consistency
        if self
            .read_global_onboarding_complete()
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
        {
            let _ = new_conn.execute(
                "INSERT INTO settings(key, value) VALUES(?1, 'true')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![ONBOARDING_COMPLETE_KEY],
            );
        }

        // Atomically replace active connection, advance network_generation, and update
        // active_network_secret + background_dbs in a SINGLE lock critical section
        // (`network_switch_lock` -> `conn` -> `active_network_secret` -> `background_dbs` -> `sync_enabled_secrets`).
        // If `prev_secret` stays background-enabled, move `old_conn` directly into `background_dbs`
        // (eliminates reopen gap/failure, MEDIUM-4), and do NOT silently enroll `trimmed` into
        // `sync_enabled_secrets` just for viewing it.
        let conn_to_close: Option<Connection> = {
            let _switch_guard = self
                .network_switch_lock
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let mut conn_guard = self.conn.lock().unwrap();
            let mut secret_guard = self.active_network_secret.lock().unwrap();
            let mut bg_guard = self.background_dbs.write().unwrap_or_else(|e| e.into_inner());
            let sync_guard = self
                .sync_enabled_secrets
                .read()
                .unwrap_or_else(|e| e.into_inner());

            // If the target workspace was open in background_dbs, remove its background handle
            // so the active connection is the sole writer for this SQLite file.
            bg_guard.remove(&trimmed);

            let prev_secret = secret_guard.clone();
            let prev = std::mem::replace(&mut *conn_guard, new_conn);
            let prev_db_path = {
                let mut path_guard = self.active_db_path.lock().unwrap();
                std::mem::replace(&mut *path_guard, target_db_file)
            };
            *secret_guard = trimmed.clone();

            let keep_prev_in_bg = prev_secret != trimmed && sync_guard.contains(&prev_secret);
            let close_opt = if keep_prev_in_bg {
                bg_guard.insert(
                    prev_secret.clone(),
                    Arc::new(Database {
                        network_switch_lock: Arc::clone(&self.network_switch_lock),
                        conn: Mutex::new(prev),
                        data_dir: self.data_dir.clone(),
                        active_db_path: Mutex::new(prev_db_path),
                        active_network_secret: Mutex::new(prev_secret),
                        lock_acquisitions: AtomicUsize::new(0),
                        network_generation: Arc::clone(&self.network_generation),
                        background_dbs: RwLock::new(HashMap::new()),
                        sync_enabled_secrets: RwLock::new(HashSet::new()),
                        shared_profile: Arc::clone(&self.shared_profile),
                        workspace_names: Arc::clone(&self.workspace_names),
                        updater_state: Arc::clone(&self.updater_state),
                    }),
                );
                None
            } else {
                Some(prev)
            };

            self.network_generation.fetch_add(1, Ordering::SeqCst);
            close_opt
        };
        if let Some(old_conn) = conn_to_close {
            old_conn.flush_prepared_statement_cache();
            let _ = old_conn.close();
        }

        // Persist active network selection (AUDIT-59: private permissions)
        let active_txt = self.data_dir.join("active_network.txt");
        let _ = Self::write_private_file(&active_txt, trimmed.as_bytes());
        let _ = self.register_known_network(&trimmed);

        Ok(())
    }

    /// List all known and on-disk network databases.
    pub fn list_network_databases(&self) -> Result<Vec<NetworkDatabaseInfo>> {
        let registry_path = self.data_dir.join("known_networks.json");
        let mut known: HashSet<String> = if registry_path.exists() {
            let content = fs::read_to_string(&registry_path).unwrap_or_default();
            serde_json::from_str::<Vec<String>>(&content)
                .unwrap_or_default()
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };

        // Always include default empty network and active network
        known.insert(String::new());
        known.insert(self.active_network_secret());

        let active_secret = self.active_network_secret();
        let sync_set = self
            .sync_enabled_secrets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let bg_handles: HashMap<String, Arc<Database>> = self
            .background_dbs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut results = Vec::new();

        for secret in known {
            let db_path = self.get_network_db_path(&secret);
            let db_file = db_path
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| "p2pstud.db".to_string());

            let is_active = secret == active_secret;
            let sync_enabled = is_active || sync_set.contains(&secret);
            let custom_name = self.get_workspace_name(&secret);
            let display_name = custom_name
                .clone()
                .unwrap_or_else(|| safe_workspace_display_name(&secret));

            let (file_count, seedable_file_count) = if is_active {
                let conn = self.conn.lock().unwrap();
                let fc: i64 = conn
                    .query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0))
                    .unwrap_or(0);
                let sfc: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM local_blobs WHERE is_pinned = 1 OR (written_at IS NOT NULL AND written_at > 0)",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                (fc.max(0) as usize, sfc.max(0) as usize)
            } else if let Some(bg_db) = bg_handles.get(&secret) {
                let conn = bg_db.conn.lock().unwrap();
                let fc: i64 = conn
                    .query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0))
                    .unwrap_or(0);
                let sfc: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM local_blobs WHERE is_pinned = 1 OR (written_at IS NOT NULL AND written_at > 0)",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                (fc.max(0) as usize, sfc.max(0) as usize)
            } else if db_path.exists() {
                if let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
                    let fc: i64 = conn
                        .query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0))
                        .unwrap_or(0);
                    let sfc: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM local_blobs WHERE is_pinned = 1 OR (written_at IS NOT NULL AND written_at > 0)",
                            [],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    (fc.max(0) as usize, sfc.max(0) as usize)
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            };

            results.push(NetworkDatabaseInfo {
                network_secret: secret,
                display_name,
                custom_name,
                db_file,
                file_count,
                seedable_file_count,
                is_active,
                sync_enabled,
            });
        }

        results.sort_by(|a, b| {
            if a.is_active {
                std::cmp::Ordering::Less
            } else if b.is_active {
                std::cmp::Ordering::Greater
            } else {
                a.display_name.cmp(&b.display_name)
            }
        });

        Ok(results)
    }

    /// Transfer files from source network to target network.
    /// STRICT RULE (per issue requirements):
    /// "only transfer files you can actually seed (and you should become owner) otherwise you make dead files on the server"
    pub fn transfer_files_to_network(
        &self,
        source_secret: &str,
        target_secret: &str,
        our_node_id: &str,
    ) -> Result<TransferSummary> {
        let src_trimmed = source_secret.trim();
        let tgt_trimmed = target_secret.trim();

        if src_trimmed == tgt_trimmed {
            anyhow::bail!("Source network and target network cannot be identical.");
        }

        if tgt_trimmed.len() > MAX_NETWORK_SECRET_LEN {
            anyhow::bail!("Target workspace passphrase exceeds maximum length ({MAX_NETWORK_SECRET_LEN} bytes).");
        }

        let src_path = self.get_network_db_path(src_trimmed);
        let tgt_path = self.get_network_db_path(tgt_trimmed);

        if !src_path.exists() {
            anyhow::bail!("Source database does not exist: {}", src_path.display());
        }

        // Read candidate files from source
        let source_conn = Connection::open_with_flags(&src_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;

        // Open target connection (or reuse active connection directly to avoid bumping
        // network_generation and breaking in-flight P2P routers, HIGH-5).
        // Hold `network_switch_lock` read guard across the `active_network_secret()` check
        // and target DB writes so a concurrent `switch_network` cannot swap `self.conn` mid-transfer.
        // Lock order: `network_switch_lock` -> `conn` -> `active_network_secret`.
        let _switch_guard = self
            .network_switch_lock
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let is_target_active = tgt_trimmed == self.active_network_secret();
        let mut owned_target_conn = if is_target_active {
            None
        } else {
            let c = Connection::open(&tgt_path)?;
            Self::restrict_existing_private_file(&tgt_path);
            apply_migrations_to_conn(&c)?;
            canonicalize_node_ids_in_conn(&c)?;
            sweep_orphaned_blob_metadata_in_conn(&c)?;
            Some(c)
        };
        let active_target_guard = if is_target_active {
            Some(self.conn.lock().unwrap())
        } else {
            None
        };
        let target_conn: &Connection = match (&active_target_guard, &mut owned_target_conn) {
            (Some(guard), _) => guard,
            (None, Some(conn)) => conn,
            (None, None) => unreachable!(),
        };

        struct SourceFile {
            hash: String,
            name: Option<String>,
            size_bytes: i64,
            is_pinned: i64,
            is_seedable: bool,
        }

        let mut stmt = source_conn.prepare(
            "SELECT hash, name, size_bytes, is_pinned, written_at FROM local_blobs",
        )?;

        let rows = stmt.query_map([], |row| {
            let is_pinned: i64 = row.get(3)?;
            let written_at: Option<i64> = row.get(4)?;
            // SECURITY (AUDIT-53): Only files actually cached locally (written_at > 0) or pinned are seedable.
            let is_seedable = is_pinned == 1 || written_at.map(|w| w > 0).unwrap_or(false);
            Ok(SourceFile {
                hash: row.get(0)?,
                name: row.get(1)?,
                size_bytes: row.get(2)?,
                is_pinned,
                is_seedable,
            })
        })?;

        let mut transferred_count = 0usize;
        let mut skipped_cloud_only_count = 0usize;
        let mut total_bytes_transferred = 0u64;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        for item_res in rows {
            let file = item_res?;
            if !file.is_seedable {
                // Rule: Skip files you cannot seed to prevent dead files on the new swarm
                skipped_cloud_only_count += 1;
                continue;
            }

            // Insert into target local_blobs: this node becomes the owner and seeder!
            target_conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at, catalog_first_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(hash) DO UPDATE SET
                    name = excluded.name,
                    owner_node_id = excluded.owner_node_id,
                    last_accessed_at = excluded.last_accessed_at,
                    is_pinned = excluded.is_pinned",
                params![
                    &file.hash,
                    file.size_bytes,
                    now,
                    file.is_pinned,
                    &file.name,
                    our_node_id,
                    now,
                    now,
                ],
            )?;

            // Register our node as an active seed in the target network
            target_conn.execute(
                "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(hash, peer_node_id) DO UPDATE SET last_seen_at = excluded.last_seen_at",
                params![&file.hash, our_node_id, now],
            )?;

            transferred_count += 1;
            total_bytes_transferred += file.size_bytes.max(0) as u64;
        }

        // Also copy virtual folder structure from source to target, preserving owner_node_id
        if let Ok(mut folder_stmt) = source_conn.prepare("SELECT path, owner_node_id FROM virtual_folders") {
            if let Ok(folder_rows) = folder_stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            }) {
                for (folder, owner_opt) in folder_rows.flatten() {
                    let canon_owner = owner_opt
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(to_canonical_node_id);
                    let _ = target_conn.execute(
                        "INSERT OR IGNORE INTO virtual_folders (path, created_at, owner_node_id) VALUES (?1, ?2, ?3)",
                        params![&folder, now, canon_owner],
                    );
                }
            }
        } else if let Ok(mut folder_stmt) = source_conn.prepare("SELECT path FROM virtual_folders") {
            if let Ok(folder_rows) = folder_stmt.query_map([], |r| r.get::<_, String>(0)) {
                for folder in folder_rows.flatten() {
                    let _ = target_conn.execute(
                        "INSERT OR IGNORE INTO virtual_folders (path, created_at) VALUES (?1, ?2)",
                        params![&folder, now],
                    );
                }
            }
        }

        drop(active_target_guard);
        drop(owned_target_conn);
        drop(_switch_guard);

        let _ = self.register_known_network(tgt_trimmed);

        Ok(TransferSummary {
            transferred_count,
            skipped_cloud_only_count,
            total_bytes_transferred,
        })
    }

    /// Delete a non-active network database.
    /// Returns `Ok(true)` if `network_generation` was incremented (caller must remount the P2P router).
    pub fn delete_network_database(&self, secret: &str) -> Result<bool> {
        let trimmed = secret.trim();
        let generation_bumped = {
            let _switch_guard = self
                .network_switch_lock
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let active = self.active_network_secret.lock().unwrap().clone();
            if trimmed == active {
                anyhow::bail!("Cannot delete the active network database. Switch to another network first.");
            }
            // Close any open background SQLite handle before removing the file on disk.
            let mut bg_guard = self.background_dbs.write().unwrap_or_else(|e| e.into_inner());
            let removed_bg = bg_guard.remove(trimmed).is_some();
            let mut sync_guard = self
                .sync_enabled_secrets
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let removed_sync = sync_guard.remove(trimmed);
            if removed_bg || removed_sync {
                self.persist_sync_workspaces(&sync_guard)?;
                self.network_generation.fetch_add(1, Ordering::SeqCst);
                true
            } else {
                false
            }
        };

        self.remove_network_database_files(trimmed);

        // Remove any custom display name stored for the deleted private workspace.
        if !trimmed.is_empty() {
            let key = hex::encode(swarm_id_for_secret(trimmed));
            let mut names_guard = self
                .workspace_names
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if names_guard.remove(&key).is_some() {
                let _ = self.persist_workspace_names(&names_guard);
            }
        }

        // Update known_networks.json
        let registry_path = self.data_dir.join("known_networks.json");
        if registry_path.exists() {
            let content = fs::read_to_string(&registry_path).unwrap_or_default();
            let mut known: Vec<String> = serde_json::from_str(&content).unwrap_or_default();
            known.retain(|s| s != trimmed);
            let json = serde_json::to_string_pretty(&known)?;
            let _ = Self::write_private_file(&registry_path, json.as_bytes());
        }

        Ok(generation_bumped)
    }

    /// Best-effort removal of a deleted workspace's SQLite files (`db`, `-wal`, `-shm`).
    /// Safe to invoke again after P2P router shutdown releases any in-flight `Arc<Database>` clones.
    pub fn remove_network_database_files(&self, secret: &str) {
        let trimmed = secret.trim();
        let db_path = self.get_network_db_path(trimmed);
        if db_path.exists() {
            let _ = fs::remove_file(&db_path);
            let _ = fs::remove_file(format!("{}-wal", db_path.display()));
            let _ = fs::remove_file(format!("{}-shm", db_path.display()));
        }
    }

    /// Clear all file catalog records, virtual folders, and seeds from the active network database.
    pub fn clear_active_database(&self) -> Result<()> {
        let hashes_to_purge: Vec<String> = {
            let conn = self.conn.lock().unwrap();
            let hashes = {
                let mut stmt = conn.prepare("SELECT hash FROM local_blobs")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                rows.filter_map(|r| r.ok()).collect::<Vec<String>>()
            };
            // SECURITY (AUDIT-39): Removed non-existent `DELETE FROM files;` and wrapped in a transaction.
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 DELETE FROM file_seeds;
                 DELETE FROM local_blobs;
                 DELETE FROM virtual_folders;
                 DELETE FROM file_delete_votes;
                 DELETE FROM file_keep_votes;
                 DELETE FROM file_ratings;
                 DELETE FROM file_stars;
                 DELETE FROM quarantine_reports;
                 DELETE FROM transfer_resume_queue;
                 DELETE FROM deleted_blobs;
                 DELETE FROM catalog_entry_senders;
                 COMMIT;",
            )?;
            hashes
        };

        // Explicitly delete disk blob files for every cleared hash not referenced by another
        // workspace so single-workspace installs wipe 100% of cleared blobs from disk, then
        // also run orphan cleanup for any stray disk files.
        let blob_dir = self.resolve_blob_dir();
        for h in &hashes_to_purge {
            if !self.is_hash_referenced_in_other_workspaces(h) {
                crate::storage::path_utils::delete_blob_files_from_disk(&blob_dir, h);
            }
        }
        let _ = crate::storage::path_utils::cleanup_orphaned_disk_blobs(&blob_dir, self);

        Ok(())
    }

    /// Return the base data directory for this database.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Resolve the active blob storage directory (respecting custom_blob_dir setting).
    /// Defense-in-depth: rejects UNC/SMB paths, null bytes, or `..` traversal in stored settings.
    pub fn resolve_blob_dir(&self) -> PathBuf {
        match self.get_setting("custom_blob_dir") {
            Ok(Some(custom)) => {
                let trimmed = custom.trim();
                let slash_norm = trimmed.replace('\\', "/");
                let p = PathBuf::from(trimmed);
                let unsafe_dir = trimmed.is_empty()
                    || trimmed.contains('\0')
                    || slash_norm.starts_with("//")
                    || p.components()
                        .any(|c| matches!(c, std::path::Component::ParentDir));
                if unsafe_dir {
                    self.data_dir.join("blobs")
                } else {
                    p
                }
            }
            _ => self.data_dir.join("blobs"),
        }
    }

    /// Retrieve a settings value by key. Returns `Ok(None)` if not set.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        if is_global_updater_key(key) {
            return Ok(self
                .updater_state
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(key)
                .cloned());
        }
        if key == ONBOARDING_COMPLETE_KEY {
            if let Some(global_val) = self.read_global_onboarding_complete() {
                return Ok(Some(global_val));
            }
        }
        let conn = self.lock();
        let result = conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        );
        match result {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Upsert a settings value.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        if is_global_updater_key(key) {
            let mut guard = self
                .updater_state
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let mut next = guard.clone();
            next.insert(key.to_string(), value.to_string());
            self.persist_updater_state(&next)?;
            *guard = next;
            return Ok(());
        }
        let value_to_store = if key == ONBOARDING_COMPLETE_KEY {
            let trimmed = value.trim();
            self.write_global_onboarding_complete(trimmed)?;
            trimmed
        } else {
            value
        };
        if key == "network_secret" {
            let trimmed = value_to_store.trim().to_string();
            let _switch_guard = self
                .network_switch_lock
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO settings(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value_to_store],
            )?;
            let mut secret_guard = self.active_network_secret.lock().unwrap();
            if *secret_guard != trimmed {
                *secret_guard = trimmed;
                self.network_generation.fetch_add(1, Ordering::SeqCst);
            }
            return Ok(());
        }
        if key == "network_profile_override" {
            let trimmed_ov = value_to_store.trim().to_string();
            let mut prof = self
                .shared_profile
                .write()
                .unwrap_or_else(|e| e.into_inner());
            prof.profile_override = if trimmed_ov.is_empty() {
                None
            } else {
                Some(trimmed_ov)
            };
            let _ = self.persist_global_profile(&prof);
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value_to_store],
        )?;
        Ok(())
    }

    /// Delete a settings value by key.
    pub fn delete_setting(&self, key: &str) -> Result<()> {
        if is_global_updater_key(key) {
            let mut guard = self
                .updater_state
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if !guard.contains_key(key) {
                return Ok(());
            }
            let mut next = guard.clone();
            next.remove(key);
            self.persist_updater_state(&next)?;
            *guard = next;
            return Ok(());
        }
        if key == ONBOARDING_COMPLETE_KEY {
            let path = self.onboarding_complete_path();
            if path.exists() {
                let _ = fs::remove_file(&path);
            }
        }
        if key == "network_profile_override" {
            let mut prof = self
                .shared_profile
                .write()
                .unwrap_or_else(|e| e.into_inner());
            prof.profile_override = None;
            let _ = self.persist_global_profile(&prof);
        }
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Clear all SSID classification rules and restore the default campus-only seed rows.
    /// Handles pre-Migration 0007 databases gracefully when `network_ssid_rules` does not exist.
    pub fn clear_network_ssid_rules(&self) -> Result<()> {
        {
            let mut prof = self
                .shared_profile
                .write()
                .unwrap_or_else(|e| e.into_inner());
            prof.profile_override = None;
            prof.ssid_rules.clear();
            for ssid in DEFAULT_CAMPUS_SSIDS {
                prof.ssid_rules
                    .insert((*ssid).to_string(), "campus".to_string());
            }
            let _ = self.persist_global_profile(&prof);
        }
        let mut conn = self.conn.lock().unwrap();
        let table_exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'network_ssid_rules')",
            [],
            |row| row.get(0),
        )?;
        if !table_exists {
            return Ok(());
        }

        let tx = conn.transaction()?;
        tx.execute("DELETE FROM network_ssid_rules", [])?;
        for ssid in DEFAULT_CAMPUS_SSIDS {
            tx.execute(
                "INSERT OR IGNORE INTO network_ssid_rules(ssid, profile, added_at)
                 VALUES (?1, 'campus', unixepoch())",
                params![ssid],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Checkpoints and truncates the SQLite WAL file to reclaim disk space and prevent WAL bloat.
    pub fn checkpoint_wal(&self) -> Result<()> {
        {
            let conn = self.conn.lock().unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        }
        let bg_handles: Vec<Arc<Database>> = self
            .background_dbs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for bg_db in bg_handles {
            let conn = bg_db.conn.lock().unwrap();
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        Ok(())
    }

    /// Checkpoints WAL and vacuums the active database to reclaim fragmented space.
    pub fn vacuum_db(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
        Ok(())
    }

    /// Return (db_file_bytes, wal_file_bytes) for the currently active database.
    pub fn get_database_sizes(&self) -> (u64, u64) {
        let secret = self.active_network_secret();
        let db_path = self.get_network_db_path(&secret);
        let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));

        let db_bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
        let wal_bytes = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        (db_bytes, wal_bytes)
    }

    /// Expose a reference to the inner connection for use by other modules.
    /// Callers must lock it themselves; this gives controlled access.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.lock_acquisitions.fetch_add(1, Ordering::Relaxed);
        self.conn.lock().unwrap()
    }

    /// Return the cumulative number of `Database::lock()` acquisitions on this instance.
    pub fn lock_count(&self) -> usize {
        self.lock_acquisitions.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_multi_network_database_isolation_and_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");
        let db = Database::open(&db_path).unwrap();

        assert_eq!(db.active_network_secret(), "");

        // Add 2 files to default network: one pinned (seedable), one cloud_only (not seedable)
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at)
                 VALUES ('hash_seedable_1', 1000, 100, 1, 'PinnedFile.pdf', 'node_1', 100)",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at)
                 VALUES ('hash_cloud_only_2', 2000, 100, 0, 'CloudOnly.pdf', 'node_remote', NULL)",
                [],
            ).unwrap();
        }

        // Check file counts in default network
        {
            let conn = db.lock();
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0)).unwrap();
            assert_eq!(count, 2);
        }

        // Switch to a new network: "course-cs-2026"
        db.switch_network("course-cs-2026").unwrap();
        assert_eq!(db.active_network_secret(), "course-cs-2026");

        // The new network database MUST be completely isolated (0 files)
        {
            let conn = db.lock();
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0)).unwrap();
            assert_eq!(count, 0, "New network database must be empty and isolated");
        }

        // List databases: should see default and course-cs-2026
        let dbs = db.list_network_databases().unwrap();
        assert!(dbs.len() >= 2);
        let default_db = dbs.iter().find(|d| d.network_secret.is_empty()).unwrap();
        assert_eq!(default_db.file_count, 2);
        assert_eq!(default_db.seedable_file_count, 1);

        let cs_db = dbs.iter().find(|d| d.network_secret == "course-cs-2026").unwrap();
        assert!(cs_db.is_active);
        assert_eq!(cs_db.file_count, 0);

        // Transfer files from default to course-cs-2026
        // Rule: Only transfer files you can actually seed (pinned or written_at set), and become owner!
        let summary = db.transfer_files_to_network("", "course-cs-2026", "my_node_id").unwrap();
        assert_eq!(summary.transferred_count, 1, "Only 1 file was seedable");
        assert_eq!(summary.skipped_cloud_only_count, 1, "Cloud-only file must be skipped");
        assert_eq!(summary.total_bytes_transferred, 1000);

        // Verify the transferred file in course-cs-2026
        {
            let conn = db.lock();
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM local_blobs", [], |r| r.get(0)).unwrap();
            assert_eq!(count, 1);

            let (owner, seed_count): (String, i64) = conn.query_row(
                "SELECT b.owner_node_id, (SELECT COUNT(*) FROM file_seeds s WHERE s.hash = b.hash AND s.peer_node_id = 'my_node_id')
                 FROM local_blobs b WHERE b.hash = 'hash_seedable_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            assert_eq!(owner, "my_node_id", "Transferred file must set our node as owner");
            assert_eq!(seed_count, 1, "Our node must be registered as seeder in target network");
        }

        // Switch back to default
        db.switch_network("").unwrap();
        assert_eq!(db.active_network_secret(), "");

        // Delete course-cs-2026 database
        db.delete_network_database("course-cs-2026").unwrap();
        let dbs_after = db.list_network_databases().unwrap();
        assert!(dbs_after.iter().all(|d| d.network_secret != "course-cs-2026"));
    }

    #[test]
    fn test_transfer_files_preserves_virtual_folder_owner_node_id() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();
        let folder_owner = iroh::SecretKey::generate().public().to_string();

        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO virtual_folders (path, created_at, owner_node_id) VALUES (?1, ?2, ?3)",
                params!["Course/Lectures", 1_700_000_000i64, &folder_owner],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO virtual_folders (path, created_at, owner_node_id) VALUES (?1, ?2, NULL)",
                params!["LegacyFolder", 1_700_000_000i64],
            )
            .unwrap();
        }

        db.switch_network("target-net").unwrap();
        db.transfer_files_to_network("", "target-net", "my_node_id")
            .unwrap();

        let conn = db.lock();
        let preserved_owner: Option<String> = conn
            .query_row(
                "SELECT owner_node_id FROM virtual_folders WHERE path = 'Course/Lectures'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved_owner.as_deref(), Some(folder_owner.as_str()));

        let legacy_owner: Option<String> = conn
            .query_row(
                "SELECT owner_node_id FROM virtual_folders WHERE path = 'LegacyFolder'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(legacy_owner, None);
    }

    fn explain_query_plan(conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Vec<String> {
        let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = conn.prepare(&explain_sql).expect("prepare EXPLAIN QUERY PLAN");
        stmt.query_map(params, |row| row.get::<_, String>(3))
            .expect("query EXPLAIN QUERY PLAN")
            .map(|r| r.expect("read plan detail"))
            .collect()
    }

    #[test]
    fn test_migration_0022_secondary_indexes_and_edge_cases() {
        let expected_indexes = [
            "idx_local_blobs_name",
            "idx_local_blobs_owner_written",
            "idx_local_blobs_quarantine_expires",
            "idx_file_seeds_last_seen_peer",
            "idx_peer_versions_last_seen_node",
            "idx_quarantine_reports_hash_reported",
        ];

        // 1. Fresh database + multi-network switch applies Migrations 0021..=0022 once per network DB
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");
        let db = Database::open(&db_path).unwrap();

        for (network_label, network_id) in [("default", ""), ("secondary", "course-index-test")] {
            if !network_id.is_empty() {
                db.switch_network(network_id).unwrap();
            }
            let conn = db.lock();
            let user_version: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(user_version, MIGRATIONS.len() as i64);

            for idx in &expected_indexes {
                let exists: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                        params![idx],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(exists, 1, "index {idx} missing in {network_label} network");
            }
        }

        // 2. Existing v21 database upgrade (already has M0021 idx_local_blobs_name) with NULL values
        //    in indexed columns + CREATE INDEX IF NOT EXISTS idempotency
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..21] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 21;").unwrap();

        // Seed rows with NULLs in name, owner_node_id, and quarantine_expires_at
        conn.execute(
            "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at, is_quarantined, quarantine_expires_at)
             VALUES ('h_nulls', 100, 1000, 0, NULL, NULL, NULL, 0, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at, is_quarantined, quarantine_expires_at)
             VALUES ('h_quar_null_exp', 200, 1000, 0, 'doc.pdf', 'owner_a', 0, 1, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at, is_quarantined, quarantine_expires_at)
             VALUES ('h_quar_expired', 300, 1000, 0, 'expired.pdf', 'owner_a', NULL, 1, 500)",
            [],
        )
        .unwrap();

        // Pre-create one Migration 0022 index to verify CREATE INDEX IF NOT EXISTS idempotency
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_local_blobs_owner_written ON local_blobs(owner_node_id, written_at);",
        )
        .unwrap();

        apply_migrations_to_conn(&conn).unwrap();
        // Calling a second time must be a clean no-op
        apply_migrations_to_conn(&conn).unwrap();

        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(user_version, MIGRATIONS.len() as i64);

        for idx in &expected_indexes {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    params![idx],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "index {idx} missing after v21 -> v22 upgrade");
        }

        // Confirm NULL values do not break queries on indexed columns
        let found: Option<String> = conn
            .query_row(
                "SELECT hash FROM local_blobs WHERE name = ?1 LIMIT 1",
                params!["doc.pdf"],
                |r| r.get(0),
            )
            .ok();
        assert_eq!(found.as_deref(), Some("h_quar_null_exp"));

        let uncached_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id = ?1 AND (written_at IS NULL OR written_at = 0)",
                params!["owner_a"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(uncached_count, 2);

        let updated = conn
            .execute(
                "UPDATE local_blobs
                 SET is_quarantined = 0, quarantine_expires_at = NULL
                 WHERE is_quarantined = 1 AND quarantine_expires_at IS NOT NULL AND quarantine_expires_at <= ?1",
                params![1000i64],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }

    #[test]
    fn test_hot_queries_use_secondary_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");
        let db = Database::open(&db_path).unwrap();
        let conn = db.lock();

        // Seed representative rows so SQLite's query planner has realistic table data
        conn.execute_batch("BEGIN TRANSACTION;").unwrap();
        for i in 0..200i64 {
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at, is_quarantined, quarantine_expires_at)
                 VALUES (?1, 1024, ?2, 0, ?3, ?4, ?5, ?6, ?7)",
                params![
                    format!("hash_{i}"),
                    10_000 + i,
                    format!("course/file_{i}.pdf"),
                    format!("owner_{}", i % 10),
                    if i % 2 == 0 { Some(0i64) } else { Some(10_000 + i) },
                    if i % 20 == 0 { 1i64 } else { 0i64 },
                    if i % 20 == 0 { Some(10_000 + i) } else { None },
                ],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)",
                params![format!("hash_{i}"), format!("peer_{}", i % 25), 10_000 + i],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO peer_versions (node_id, app_version, last_seen_at) VALUES (?1, '0.1.58', ?2)",
                params![format!("peer_{i}"), 10_000 + i],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO quarantine_reports (hash, reporter_node_id, reported_at) VALUES (?1, ?2, ?3)",
                params![format!("hash_{}", i % 5), format!("reporter_{i}"), 10_000 + i],
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT;").unwrap();

        // 1. upsert_blob_internal: name lookup (blob_tracker.rs:L828)
        let plan_name = explain_query_plan(
            &conn,
            "SELECT hash FROM local_blobs WHERE name = ?1 LIMIT 1",
            &[&"course/file_42.pdf"],
        );
        assert!(
            plan_name.iter().any(|d| d.contains("SEARCH local_blobs USING") && d.contains("idx_local_blobs_name")),
            "Expected SEARCH using idx_local_blobs_name, got: {plan_name:?}"
        );
        assert!(
            plan_name.iter().all(|d| !d.contains("SCAN local_blobs")),
            "Unexpected SCAN on local_blobs: {plan_name:?}"
        );

        // 2. upsert_blob_internal: owner_node_id uncached cap check (blob_tracker.rs:L893)
        let plan_owner = explain_query_plan(
            &conn,
            "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id = ?1 AND (written_at IS NULL OR written_at = 0)",
            &[&"owner_1"],
        );
        assert!(
            plan_owner.iter().any(|d| d.contains("SEARCH local_blobs USING") && d.contains("idx_local_blobs_owner_written")),
            "Expected SEARCH using idx_local_blobs_owner_written, got: {plan_owner:?}"
        );
        assert!(
            plan_owner.iter().all(|d| !d.contains("SCAN local_blobs")),
            "Unexpected SCAN on local_blobs: {plan_owner:?}"
        );

        // 3. list_all_blobs_filtered_for_node: auto-expire quarantines (blob_tracker.rs:L1185-L1190)
        let plan_quarantine = explain_query_plan(
            &conn,
            "UPDATE local_blobs
             SET is_quarantined = 0, quarantine_expires_at = NULL
             WHERE is_quarantined = 1 AND quarantine_expires_at IS NOT NULL AND quarantine_expires_at <= ?1",
            &[&10_100i64],
        );
        assert!(
            plan_quarantine.iter().any(|d| d.contains("SEARCH local_blobs USING") && d.contains("idx_local_blobs_quarantine_expires")),
            "Expected SEARCH using idx_local_blobs_quarantine_expires, got: {plan_quarantine:?}"
        );
        assert!(
            plan_quarantine.iter().all(|d| !d.contains("SCAN local_blobs")),
            "Unexpected SCAN on local_blobs: {plan_quarantine:?}"
        );

        // 4. get_quarantine_report_count (blob_tracker.rs:L1494)
        let plan_reports = explain_query_plan(
            &conn,
            "SELECT COUNT(DISTINCT reporter_node_id) FROM quarantine_reports WHERE hash = ?1 AND reported_at > (?2 - 3600)",
            &[&"hash_1", &12_000i64],
        );
        assert!(
            plan_reports.iter().any(|d| d.contains("SEARCH quarantine_reports USING") && d.contains("idx_quarantine_reports_hash_reported")),
            "Expected SEARCH using idx_quarantine_reports_hash_reported, got: {plan_reports:?}"
        );
        assert!(
            plan_reports.iter().all(|d| !d.contains("SCAN quarantine_reports")),
            "Unexpected SCAN on quarantine_reports: {plan_reports:?}"
        );

        // 5. get_storage_stats: active peers from file_seeds (storage_cmds.rs:L144)
        let plan_stats = explain_query_plan(
            &conn,
            "SELECT COUNT(DISTINCT peer_node_id) FROM file_seeds WHERE peer_node_id != ?1 AND last_seen_at >= ?2",
            &[&"my_node_id", &10_150i64],
        );
        assert!(
            plan_stats.iter().any(|d| d.contains("SEARCH file_seeds USING") && d.contains("idx_file_seeds_last_seen_peer")),
            "Expected SEARCH using idx_file_seeds_last_seen_peer, got: {plan_stats:?}"
        );
        assert!(
            plan_stats.iter().all(|d| !d.contains("SCAN file_seeds")),
            "Unexpected SCAN on file_seeds: {plan_stats:?}"
        );

        // 6. get_connection_status: UNION of file_seeds and peer_versions (storage_cmds.rs:L817-L821)
        let plan_conn = explain_query_plan(
            &conn,
            "SELECT COUNT(DISTINCT peer_id) FROM (
                SELECT peer_node_id AS peer_id, last_seen_at FROM file_seeds
                UNION
                SELECT node_id AS peer_id, last_seen_at FROM peer_versions
            ) WHERE peer_id != ?1 AND last_seen_at >= ?2",
            &[&"my_node_id", &10_150i64],
        );
        assert!(
            plan_conn.iter().any(|d| d.contains("SEARCH file_seeds USING") && d.contains("idx_file_seeds_last_seen_peer")),
            "Expected SEARCH file_seeds using idx_file_seeds_last_seen_peer, got: {plan_conn:?}"
        );
        assert!(
            plan_conn.iter().any(|d| d.contains("SEARCH peer_versions USING") && d.contains("idx_peer_versions_last_seen_node")),
            "Expected SEARCH peer_versions using idx_peer_versions_last_seen_node, got: {plan_conn:?}"
        );
        assert!(
            plan_conn.iter().all(|d| !d.contains("SCAN file_seeds") && !d.contains("SCAN peer_versions")),
            "Unexpected table SCAN in connection status query: {plan_conn:?}"
        );
    }

    #[test]
    fn test_secondary_indexes_benchmark_comparison() {
        use std::time::Instant;

        let conn = Connection::open_in_memory().unwrap();
        // Apply migrations 0001..=0020 (baseline without Migration 0021/0022 secondary indexes)
        for sql in &MIGRATIONS[..20] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 20;").unwrap();

        // Seed fixed dataset: 5,000 local_blobs and 10,000 file_seeds
        conn.execute_batch("BEGIN TRANSACTION;").unwrap();
        {
            let mut blob_stmt = conn
                .prepare(
                    "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at)
                     VALUES (?1, 4096, ?2, 0, ?3, ?4, ?5)",
                )
                .unwrap();
            for i in 0..5_000i64 {
                blob_stmt
                    .execute(params![
                        format!("blob_hash_{i:05}"),
                        1_700_000_000 + i,
                        format!("courses/cs101/lecture_{i:05}.pdf"),
                        format!("owner_peer_{:03}", i % 100),
                        if i % 3 == 0 { 0i64 } else { 1_700_000_000 + i },
                    ])
                    .unwrap();
            }

            let mut seed_stmt = conn
                .prepare("INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES (?1, ?2, ?3)")
                .unwrap();
            for i in 0..10_000i64 {
                seed_stmt
                    .execute(params![
                        format!("blob_hash_{:05}", i % 5_000),
                        format!("seeder_peer_{:03}", (i / 5_000) * 100 + (i % 100)),
                        1_700_000_000 + i,
                    ])
                    .unwrap();
            }
        }
        conn.execute_batch("COMMIT;").unwrap();

        let run_queries = |c: &Connection| -> (u128, u128, u128, usize, i64, i64) {
            let iterations = 100i64;

            // 1. Bulk name lookups
            let t0 = Instant::now();
            let mut found_names = 0usize;
            {
                let mut stmt = c
                    .prepare_cached("SELECT hash FROM local_blobs WHERE name = ?1 LIMIT 1")
                    .unwrap();
                for i in 0..iterations {
                    let target = format!("courses/cs101/lecture_{:05}.pdf", (i * 47) % 5_000);
                    let res: Option<String> = stmt.query_row(params![target], |r| r.get(0)).ok();
                    if res.is_some() {
                        found_names += 1;
                    }
                }
            }
            let name_us = t0.elapsed().as_micros();

            // 2. owner_node_id uncached cap checks
            let t1 = Instant::now();
            let mut total_uncached = 0i64;
            {
                let mut stmt = c
                    .prepare_cached(
                        "SELECT COUNT(*) FROM local_blobs WHERE owner_node_id = ?1 AND (written_at IS NULL OR written_at = 0)",
                    )
                    .unwrap();
                for i in 0..iterations {
                    let owner = format!("owner_peer_{:03}", i % 100);
                    let cnt: i64 = stmt.query_row(params![owner], |r| r.get(0)).unwrap();
                    total_uncached += cnt;
                }
            }
            let owner_us = t1.elapsed().as_micros();

            // 3. last_seen_at peer-count queries
            let t2 = Instant::now();
            let mut total_peers = 0i64;
            {
                let mut stmt = c
                    .prepare_cached(
                        "SELECT COUNT(DISTINCT peer_node_id) FROM file_seeds WHERE peer_node_id != ?1 AND last_seen_at >= ?2",
                    )
                    .unwrap();
                let cutoff = 1_700_009_900i64; // recent 100 rows out of 10,000
                for _ in 0..iterations {
                    let cnt: i64 = stmt.query_row(params!["self_node", cutoff], |r| r.get(0)).unwrap();
                    total_peers += cnt;
                }
            }
            let seed_us = t2.elapsed().as_micros();

            (name_us, owner_us, seed_us, found_names, total_uncached, total_peers)
        };

        let (base_name_us, base_owner_us, base_seed_us, base_found, base_uncached, base_peers) =
            run_queries(&conn);

        // Apply Migrations 0021..=0022
        apply_migrations_to_conn(&conn).unwrap();

        let (idx_name_us, idx_owner_us, idx_seed_us, idx_found, idx_uncached, idx_peers) =
            run_queries(&conn);

        eprintln!(
            "SQLite secondary index benchmark (5,000 local_blobs, 10,000 file_seeds, 100 queries each):\n\
             - name lookup:      baseline={}us -> indexed={}us ({:.1}x)\n\
             - owner cap check:  baseline={}us -> indexed={}us ({:.1}x)\n\
             - last_seen peers:  baseline={}us -> indexed={}us ({:.1}x)",
            base_name_us,
            idx_name_us,
            base_name_us as f64 / idx_name_us.max(1) as f64,
            base_owner_us,
            idx_owner_us,
            base_owner_us as f64 / idx_owner_us.max(1) as f64,
            base_seed_us,
            idx_seed_us,
            base_seed_us as f64 / idx_seed_us.max(1) as f64,
        );

        // Exact result parity
        assert_eq!(base_found, idx_found);
        assert_eq!(base_uncached, idx_uncached);
        assert_eq!(base_peers, idx_peers);

        // Indexed queries should be strictly faster than full-table scans
        assert!(
            idx_name_us < base_name_us,
            "Expected indexed name lookup ({idx_name_us}us) < baseline ({base_name_us}us)"
        );
        assert!(
            idx_owner_us < base_owner_us,
            "Expected indexed owner cap check ({idx_owner_us}us) < baseline ({base_owner_us}us)"
        );
        assert!(
            idx_seed_us < base_seed_us,
            "Expected indexed last_seen peer count ({idx_seed_us}us) < baseline ({base_seed_us}us)"
        );
    }

    #[test]
    fn test_incremental_migrations_from_v1_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_v1.db");
        let conn = Connection::open(&db_path).unwrap();

        // Seed database at PRAGMA user_version = 1 (Migration 0001 only)
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch("PRAGMA user_version = 1;").unwrap();

        // Insert a legacy local_blobs row before written_at / catalog_first_seen_at existed
        conn.execute(
            "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned)
             VALUES ('legacy_hash_1', 4242, 1700000123, 1)",
            [],
        )
        .unwrap();

        // Run all remaining migrations (2..=latest)
        apply_migrations_to_conn(&conn).unwrap();

        // Verify final user_version matches MIGRATIONS.len()
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);

        // Verify preserved row + written_at (M0009) and catalog_first_seen_at (M0012) backfills
        let (size, last_acc, pinned, written_at, catalog_first_seen_at): (i64, i64, i64, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT size_bytes, last_accessed_at, is_pinned, written_at, catalog_first_seen_at
                 FROM local_blobs WHERE hash = 'legacy_hash_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(size, 4242);
        assert_eq!(last_acc, 1_700_000_123);
        assert_eq!(pinned, 1);
        assert_eq!(written_at, Some(1_700_000_123));
        assert_eq!(catalog_first_seen_at, Some(1_700_000_123));

        // Verify relay_url updated from '' -> Iroh 1.4 EU relay (M0015 & M0016)
        let relay_url: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'relay_url'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(relay_url, "https://euc1-1.relay.n0.iroh.link/");

        // Verify public safety default setting (M0018)
        let auto_host: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'auto_host_public_files'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(auto_host, "false");

        // Re-running apply_migrations_to_conn at latest version is idempotent
        apply_migrations_to_conn(&conn).unwrap();
        let version_after: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version_after, MIGRATIONS.len() as i64);
    }

    #[test]
    fn test_incremental_migrations_from_v14_relay_and_receipt_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_v14.db");
        let conn = Connection::open(&db_path).unwrap();

        // Seed database at PRAGMA user_version = 14 (Migrations 0001..=0014)
        for sql in &MIGRATIONS[0..14] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 14;").unwrap();

        // Set legacy US relay URL that should be migrated by M0015 -> M0016
        conn.execute(
            "UPDATE settings SET value = 'https://use1-1.relay.iroh.network/' WHERE key = 'relay_url'",
            [],
        )
        .unwrap();

        // Seed duplicate seeding_receipts with identical signature (before M0020 UNIQUE index)
        conn.execute(
            "INSERT INTO seeding_receipts (hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
             VALUES ('h1', 'seeder_a', 'recip_a', 1000, 100, 'dup_sig_1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO seeding_receipts (hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
             VALUES ('h1', 'seeder_a', 'recip_a', 9999, 200, 'dup_sig_1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO seeding_receipts (hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
             VALUES ('h2', 'seeder_b', 'recip_b', 2000, 300, 'unique_sig_2')",
            [],
        )
        .unwrap();

        // Apply migrations 15..=latest
        apply_migrations_to_conn(&conn).unwrap();

        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);

        // Relay URL upgraded to Iroh 1.4 EU endpoint
        let relay_url: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'relay_url'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(relay_url, "https://euc1-1.relay.n0.iroh.link/");

        // Duplicate signature deduplicated, keeping MIN(id) row (bytes_transferred = 1000)
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM seeding_receipts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);

        let kept_bytes: i64 = conn
            .query_row(
                "SELECT bytes_transferred FROM seeding_receipts WHERE signature = 'dup_sig_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept_bytes, 1000);

        // UNIQUE(signature) index now rejects duplicate signatures
        let dup_insert = conn.execute(
            "INSERT INTO seeding_receipts (hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
             VALUES ('h1', 'seeder_a', 'recip_a', 500, 400, 'dup_sig_1')",
            [],
        );
        assert!(dup_insert.is_err(), "UNIQUE(signature) index must reject duplicates");

        // M0019 quarantine_reports.reason column exists and accepts values
        conn.execute(
            "INSERT INTO quarantine_reports (hash, reporter_node_id, reported_at, reason)
             VALUES ('h1', 'rep_1', 500, 'malware')",
            [],
        )
        .unwrap();

        // Verify custom user relay URL is NOT overwritten by M0015/M0016
        let custom_conn = Connection::open(dir.path().join("legacy_v14_custom.db")).unwrap();
        for sql in &MIGRATIONS[0..14] {
            custom_conn.execute_batch(sql).unwrap();
        }
        custom_conn.execute_batch("PRAGMA user_version = 14;").unwrap();
        custom_conn
            .execute(
                "UPDATE settings SET value = 'https://custom-campus-relay.example.edu/' WHERE key = 'relay_url'",
                [],
            )
            .unwrap();
        apply_migrations_to_conn(&custom_conn).unwrap();
        let custom_relay: String = custom_conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'relay_url'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(custom_relay, "https://custom-campus-relay.example.edu/");
    }

    fn encode_base32_nopad(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
        let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
        let mut acc: u32 = 0;
        let mut bits: u32 = 0;
        for &b in bytes {
            acc = (acc << 8) | u32::from(b);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                out.push(ALPHABET[((acc >> bits) & 0x1F) as usize] as char);
            }
        }
        if bits > 0 {
            out.push(ALPHABET[((acc << (5 - bits)) & 0x1F) as usize] as char);
        }
        out
    }

    #[test]
    fn test_canonicalize_node_ids_all_tables_and_pk_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("canon_test.db")).unwrap();
        apply_migrations_to_conn(&conn).unwrap();

        // Generate real EndpointIds and construct legacy base32 non-canonical forms
        let id_a = iroh::SecretKey::generate().public();
        let id_b = iroh::SecretKey::generate().public();
        let canon_a = id_a.to_string();
        let non_canon_a = encode_base32_nopad(id_a.as_bytes());
        let canon_b = id_b.to_string();
        let non_canon_b = encode_base32_nopad(id_b.as_bytes());
        assert_ne!(canon_a, non_canon_a);
        assert_eq!(non_canon_a.parse::<iroh::EndpointId>().unwrap(), id_a);
        assert_eq!(non_canon_b.parse::<iroh::EndpointId>().unwrap(), id_b);

        // 1. local_blobs.owner_node_id
        conn.execute(
            "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, owner_node_id)
             VALUES ('h1', 100, 1000, 0, ?1)",
            params![&non_canon_a],
        )
        .unwrap();

        // 2. file_seeds.peer_node_id (both single non-canonical row and PK conflict with canonical row)
        conn.execute(
            "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES ('h1', ?1, 1000)",
            params![&canon_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES ('h1', ?1, 1001)",
            params![&non_canon_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at) VALUES ('h2', ?1, 1002)",
            params![&non_canon_b],
        )
        .unwrap();

        // 3. file_delete_votes, file_keep_votes, file_ratings (each with PK conflict + standalone non-canonical)
        for (table, extra_col, extra_val) in [
            ("file_delete_votes", "", ""),
            ("file_keep_votes", "", ""),
            ("file_ratings", ", rating", ", 1"),
        ] {
            conn.execute(
                &format!("INSERT INTO {table} (hash, voter_node_id, voted_at{extra_col}) VALUES ('h1', ?1, 1000{extra_val})"),
                params![&canon_a],
            )
            .unwrap();
            conn.execute(
                &format!("INSERT INTO {table} (hash, voter_node_id, voted_at{extra_col}) VALUES ('h1', ?1, 1001{extra_val})"),
                params![&non_canon_a],
            )
            .unwrap();
            conn.execute(
                &format!("INSERT INTO {table} (hash, voter_node_id, voted_at{extra_col}) VALUES ('h2', ?1, 1002{extra_val})"),
                params![&non_canon_b],
            )
            .unwrap();
        }

        // 4. quarantine_reports (PK conflict + standalone)
        conn.execute(
            "INSERT INTO quarantine_reports (hash, reporter_node_id, reported_at) VALUES ('h1', ?1, 1000)",
            params![&canon_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO quarantine_reports (hash, reporter_node_id, reported_at) VALUES ('h1', ?1, 1001)",
            params![&non_canon_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO quarantine_reports (hash, reporter_node_id, reported_at) VALUES ('h2', ?1, 1002)",
            params![&non_canon_b],
        )
        .unwrap();

        // 5. seeding_receipts (seeder_node_id & recipient_node_id)
        conn.execute(
            "INSERT INTO seeding_receipts (hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
             VALUES ('h1', ?1, ?2, 500, 1000, 'sig_canon_test')",
            params![&non_canon_a, &non_canon_b],
        )
        .unwrap();

        // 6. peer_versions (PK conflict + standalone)
        conn.execute(
            "INSERT INTO peer_versions (node_id, app_version, last_seen_at) VALUES (?1, '0.1.60', 1000)",
            params![&canon_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO peer_versions (node_id, app_version, last_seen_at) VALUES (?1, '0.1.61', 1001)",
            params![&non_canon_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO peer_versions (node_id, app_version, last_seen_at) VALUES (?1, '0.1.62', 1002)",
            params![&non_canon_b],
        )
        .unwrap();

        // 7. settings.bootstrap_peer (with whitespace + non-canonical uppercase)
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('bootstrap_peer', ?1)",
            params![format!("  {non_canon_a}  ")],
        )
        .unwrap();

        // 8. deleted_blobs.owner_node_id (legacy base32 and whitespace-padded non-canonical rows)
        conn.execute(
            "INSERT INTO deleted_blobs (hash, owner_node_id, deleted_at, signature)
             VALUES ('h_del_1', ?1, 1000, 'sig_del_1')",
            params![&non_canon_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deleted_blobs (hash, owner_node_id, deleted_at, signature)
             VALUES ('h_del_2', ?1, 1001, 'sig_del_2')",
            params![format!("  {non_canon_b}  ")],
        )
        .unwrap();

        // Run canonicalization
        canonicalize_node_ids_in_conn(&conn).unwrap();

        // Verify 1: local_blobs
        let owner: String = conn
            .query_row("SELECT owner_node_id FROM local_blobs WHERE hash = 'h1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owner, canon_a);

        // Verify 2: file_seeds deduplicated on h1 and normalized on h2
        let seeds_h1: Vec<String> = {
            let mut stmt = conn.prepare("SELECT peer_node_id FROM file_seeds WHERE hash = 'h1'").unwrap();
            stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(seeds_h1, vec![canon_a.clone()]);
        let seed_h2: String = conn
            .query_row("SELECT peer_node_id FROM file_seeds WHERE hash = 'h2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seed_h2, canon_b);

        // Verify 3: file_delete_votes, file_keep_votes, file_ratings
        for table in ["file_delete_votes", "file_keep_votes", "file_ratings"] {
            let voters_h1: Vec<String> = {
                let mut stmt = conn
                    .prepare(&format!("SELECT voter_node_id FROM {table} WHERE hash = 'h1'"))
                    .unwrap();
                stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
            };
            assert_eq!(voters_h1, vec![canon_a.clone()], "PK conflict failed for {table}");
            let voter_h2: String = conn
                .query_row(
                    &format!("SELECT voter_node_id FROM {table} WHERE hash = 'h2'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(voter_h2, canon_b, "Normalization failed for {table}");
        }

        // Verify 4: quarantine_reports
        let reporters_h1: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT reporter_node_id FROM quarantine_reports WHERE hash = 'h1'")
                .unwrap();
            stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(reporters_h1, vec![canon_a.clone()]);
        let reporter_h2: String = conn
            .query_row(
                "SELECT reporter_node_id FROM quarantine_reports WHERE hash = 'h2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reporter_h2, canon_b);

        // Verify 5: seeding_receipts
        let (seeder, recipient): (String, String) = conn
            .query_row(
                "SELECT seeder_node_id, recipient_node_id FROM seeding_receipts WHERE signature = 'sig_canon_test'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(seeder, canon_a);
        assert_eq!(recipient, canon_b);

        // Verify 6: peer_versions
        let mut versions: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT node_id FROM peer_versions ORDER BY node_id")
                .unwrap();
            stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
        };
        let mut expected_versions = vec![canon_a.clone(), canon_b.clone()];
        versions.sort();
        expected_versions.sort();
        assert_eq!(versions, expected_versions);

        // Verify 7: settings.bootstrap_peer
        let bootstrap: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'bootstrap_peer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bootstrap, canon_a);

        // Verify 8: deleted_blobs.owner_node_id
        let del_owner_1: String = conn
            .query_row(
                "SELECT owner_node_id FROM deleted_blobs WHERE hash = 'h_del_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(del_owner_1, canon_a);
        let del_owner_2: String = conn
            .query_row(
                "SELECT owner_node_id FROM deleted_blobs WHERE hash = 'h_del_2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(del_owner_2, canon_b);
    }

    #[test]
    fn test_resolve_blob_dir_default_and_custom() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();
        let default_blobs = dir.path().join("blobs");

        // Unset custom_blob_dir falls back to <data_dir>/blobs
        assert_eq!(db.resolve_blob_dir(), default_blobs);

        // Whitespace-only custom_blob_dir falls back to <data_dir>/blobs
        db.set_setting("custom_blob_dir", "   \t  ").unwrap();
        assert_eq!(db.resolve_blob_dir(), default_blobs);

        // Non-empty custom_blob_dir is trimmed and returned
        let custom_path = dir.path().join("custom_blobs_dir");
        db.set_setting("custom_blob_dir", &format!("  {}  ", custom_path.display()))
            .unwrap();
        assert_eq!(db.resolve_blob_dir(), custom_path);

        // Deleting custom_blob_dir restores default fallback
        db.delete_setting("custom_blob_dir").unwrap();
        assert_eq!(db.resolve_blob_dir(), default_blobs);
    }

    #[test]
    fn test_onboarding_complete_fresh_install_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();

        assert_eq!(
            db.get_setting("onboarding_complete").unwrap().as_deref(),
            Some("false")
        );
        assert!(
            !dir.path().join(ONBOARDING_COMPLETE_FILE).exists(),
            "fresh install should not create a global onboarding_complete marker"
        );
    }

    #[test]
    fn test_onboarding_complete_persists_across_switch_network_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");

        {
            let db = Database::open(&db_path).unwrap();
            assert_eq!(
                db.get_setting("onboarding_complete").unwrap().as_deref(),
                Some("false")
            );

            // Complete onboarding in public workspace
            db.set_setting("onboarding_complete", "true").unwrap();

            // Verify global marker file exists (and has 0o600 permissions on Unix)
            let marker = dir.path().join(ONBOARDING_COMPLETE_FILE);
            assert!(marker.exists());
            assert_eq!(fs::read_to_string(&marker).unwrap().trim(), "true");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&marker).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }

            // Verify write was mirrored into active SQLite settings table
            {
                let conn = db.lock();
                let sqlite_val: String = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'onboarding_complete'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(sqlite_val, "true");
            }

            // Switch to a brand-new private workspace
            db.switch_network("private-study-group-2026").unwrap();
            assert_eq!(db.active_network_secret(), "private-study-group-2026");
            assert_eq!(
                db.get_setting("onboarding_complete").unwrap().as_deref(),
                Some("true")
            );
        }

        // Simulate app restart via Database::open
        let reopened = Database::open(&db_path).unwrap();
        assert_eq!(reopened.active_network_secret(), "private-study-group-2026");
        assert_eq!(
            reopened
                .get_setting("onboarding_complete")
                .unwrap()
                .as_deref(),
            Some("true")
        );
    }

    #[test]
    fn test_onboarding_complete_migrates_from_v0_1_64_default_db_while_on_private_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");

        // Simulate v0.1.64 state:
        // 1. Default public DB (`p2pstud.db`) has onboarding_complete = 'true'
        // 2. Private workspace DB has onboarding_complete = 'false'
        // 3. `active_network.txt` points to the private workspace
        // 4. No `onboarding_complete.txt` global marker exists
        {
            let public_conn = Connection::open(&db_path).unwrap();
            apply_migrations_to_conn(&public_conn).unwrap();
            public_conn
                .execute(
                    "UPDATE settings SET value = 'true' WHERE key = 'onboarding_complete'",
                    [],
                )
                .unwrap();

            let secret = "legacy-private-cohort";
            let hash = iroh_blobs::Hash::new(format!("p2pstud-net-secret:{secret}").as_bytes());
            let short = &hash.to_hex()[..16];
            let private_db_path = dir.path().join(format!("p2pstud_net_{short}.db"));
            let private_conn = Connection::open(&private_db_path).unwrap();
            apply_migrations_to_conn(&private_conn).unwrap();
            // Explicitly ensure private DB still has 'false' (Migration 0008 default)
            let val: String = private_conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'onboarding_complete'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(val, "false");

            fs::write(dir.path().join("active_network.txt"), secret).unwrap();
        }

        assert!(!dir.path().join(ONBOARDING_COMPLETE_FILE).exists());

        // Opening the database should detect completion in p2pstud.db and migrate globally
        let db = Database::open(&db_path).unwrap();
        assert_eq!(db.active_network_secret(), "legacy-private-cohort");
        assert_eq!(
            db.get_setting("onboarding_complete").unwrap().as_deref(),
            Some("true")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(ONBOARDING_COMPLETE_FILE))
                .unwrap()
                .trim(),
            "true"
        );
    }

    #[test]
    fn test_onboarding_complete_migrates_from_known_networks_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");

        // Simulate state where an inactive known private DB has onboarding_complete = 'true',
        // while the active private DB and default DB both have 'false' and no global marker exists.
        {
            let completed_secret = "completed-cohort";
            let completed_hash = iroh_blobs::Hash::new(
                format!("p2pstud-net-secret:{completed_secret}").as_bytes(),
            );
            let completed_path = dir
                .path()
                .join(format!("p2pstud_net_{}.db", &completed_hash.to_hex()[..16]));
            let completed_conn = Connection::open(&completed_path).unwrap();
            apply_migrations_to_conn(&completed_conn).unwrap();
            completed_conn
                .execute(
                    "UPDATE settings SET value = 'true' WHERE key = 'onboarding_complete'",
                    [],
                )
                .unwrap();

            let active_secret = "active-uncompleted-cohort";
            let active_hash = iroh_blobs::Hash::new(
                format!("p2pstud-net-secret:{active_secret}").as_bytes(),
            );
            let active_path = dir
                .path()
                .join(format!("p2pstud_net_{}.db", &active_hash.to_hex()[..16]));
            let active_conn = Connection::open(&active_path).unwrap();
            apply_migrations_to_conn(&active_conn).unwrap();

            fs::write(dir.path().join("active_network.txt"), active_secret).unwrap();
            fs::write(
                dir.path().join("known_networks.json"),
                serde_json::to_string(&vec![completed_secret, active_secret]).unwrap(),
            )
            .unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        assert_eq!(db.active_network_secret(), "active-uncompleted-cohort");
        assert_eq!(
            db.get_setting("onboarding_complete").unwrap().as_deref(),
            Some("true")
        );
        assert!(dir.path().join(ONBOARDING_COMPLETE_FILE).exists());
    }

    #[test]
    fn test_migration_0024_seeds_campus_2_4_ssids_on_fresh_upgrade_and_clear() {
        // 1. Fresh DB seeds all four default campus SSIDs
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("fresh.db")).unwrap();
        {
            let conn = db.lock();
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, MIGRATIONS.len() as i64);

            for ssid in DEFAULT_CAMPUS_SSIDS {
                let profile: String = conn
                    .query_row(
                        "SELECT profile FROM network_ssid_rules WHERE ssid = ?1",
                        params![ssid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(profile, "campus", "Expected {ssid} seeded as campus");
            }
        }

        // 2. clear_network_ssid_rules removes custom rules and restores all four defaults
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO network_ssid_rules(ssid, profile, added_at) VALUES ('HomeWiFi', 'trusted', unixepoch())",
                [],
            )
            .unwrap();
            conn.execute(
                "DELETE FROM network_ssid_rules WHERE ssid = 'campusroam-2.4'",
                [],
            )
            .unwrap();
        }
        db.clear_network_ssid_rules().unwrap();
        {
            let conn = db.lock();
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM network_ssid_rules", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, DEFAULT_CAMPUS_SSIDS.len() as i64);

            for ssid in DEFAULT_CAMPUS_SSIDS {
                let profile: String = conn
                    .query_row(
                        "SELECT profile FROM network_ssid_rules WHERE ssid = ?1",
                        params![ssid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    profile, "campus",
                    "Expected {ssid} restored as campus after clear_network_ssid_rules"
                );
            }
        }

        // 3. Incremental upgrade from user_version = 23 seeds missing 2.4 GHz rules and
        //    preserves any existing custom rule via INSERT OR IGNORE
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..23] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 23;").unwrap();

        // Simulate a user who already customized eduroam-2.4 before upgrading
        conn.execute(
            "INSERT INTO network_ssid_rules(ssid, profile, added_at)
             VALUES ('eduroam-2.4', 'trusted', 1700000000)",
            [],
        )
        .unwrap();

        apply_migrations_to_conn(&conn).unwrap();
        // Re-running is idempotent
        apply_migrations_to_conn(&conn).unwrap();

        let upgraded_version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(upgraded_version, MIGRATIONS.len() as i64);

        let eduroam_24_profile: String = conn
            .query_row(
                "SELECT profile FROM network_ssid_rules WHERE ssid = 'eduroam-2.4'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            eduroam_24_profile, "trusted",
            "Migration 0024 must preserve pre-existing custom rule via INSERT OR IGNORE"
        );

        let campusroam_24_profile: String = conn
            .query_row(
                "SELECT profile FROM network_ssid_rules WHERE ssid = 'campusroam-2.4'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(campusroam_24_profile, "campus");
    }

    #[test]
    fn test_migration_0025_normalizes_uppercase_hashes_and_deduplicates_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");

        let h1_lower = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let h1_upper = h1_lower.to_ascii_uppercase();
        let h2_lower = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let h2_upper = h2_lower.to_ascii_uppercase();

        {
            let conn = Connection::open(&db_path).unwrap();
            for sql in &MIGRATIONS[..24] {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute_batch("PRAGMA user_version = 24;").unwrap();

            // local_blobs: lowercase unquarantined + uppercase quarantined & pinned collision
            conn.execute(
                "INSERT INTO local_blobs(hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at, is_quarantined, quarantine_expires_at)
                 VALUES(?1, 100, 1000, 0, 'notes.pdf', 'owner_a', 0, 0, NULL)",
                params![h1_lower],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO local_blobs(hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at, is_quarantined, quarantine_expires_at)
                 VALUES(?1, 100, 2000, 1, 'spoof.pdf', 'owner_b', 1500, 1, 9999999999)",
                params![h1_upper],
            )
            .unwrap();
            // Uppercase-only row
            conn.execute(
                "INSERT INTO local_blobs(hash, size_bytes, last_accessed_at, is_pinned, name, owner_node_id, written_at, is_quarantined)
                 VALUES(?1, 200, 1500, 0, 'upper_only.pdf', 'owner_a', 1500, 0)",
                params![h2_upper],
            )
            .unwrap();

            // blocked_blobs: collision + uppercase-only
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES(?1, 100, 'local reason')",
                params![h1_lower],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES(?1, 200, 'upper reason')",
                params![h1_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO blocked_blobs(hash, blocked_at, reason) VALUES(?1, 300, 'blocked upper')",
                params![h2_upper],
            )
            .unwrap();

            // deleted_blobs: older lowercase + newer uppercase collision
            conn.execute(
                "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature) VALUES(?1, 'owner_a', 100, 'sig_old')",
                params![h1_lower],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO deleted_blobs(hash, owner_node_id, deleted_at, signature) VALUES(?1, 'owner_a', 200, 'sig_new')",
                params![h1_upper],
            )
            .unwrap();

            // quarantine_reports, votes, seeds, ratings, stars, resume queue, senders, receipts
            conn.execute(
                "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason) VALUES(?1, 'rep1', 100, 'spam')",
                params![h1_lower],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason) VALUES(?1, 'rep1', 200, 'malware')",
                params![h1_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_delete_votes(hash, voter_node_id, voted_at) VALUES(?1, 'v1', 100)",
                params![h1_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_keep_votes(hash, voter_node_id, voted_at) VALUES(?1, 'v1', 100)",
                params![h1_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at) VALUES(?1, 'p1', 100)",
                params![h1_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at) VALUES(?1, 'v1', 1, 100)",
                params![h1_lower],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at) VALUES(?1, 'v1', -1, 200)",
                params![h1_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_stars(hash, starred_at) VALUES(?1, 100)",
                params![h1_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO transfer_resume_queue(hash, name, total_bytes, received_bytes, source_peer, created_at, updated_at)
                 VALUES(?1, 'notes.pdf', 100, 50, 'p1', 100, 200)",
                params![h1_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO catalog_entry_senders(hash, sender_peer_id) VALUES(?1, 'sender_a')",
                params![h2_upper],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO seeding_receipts(hash, seeder_node_id, recipient_node_id, bytes_transferred, issued_at, signature)
                 VALUES(?1, 's1', 'r1', 100, 100, 'sig1')",
                params![h1_upper],
            )
            .unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        let conn = db.lock();

        for table in [
            "local_blobs",
            "blocked_blobs",
            "deleted_blobs",
            "quarantine_reports",
            "file_delete_votes",
            "file_keep_votes",
            "file_seeds",
            "file_ratings",
            "file_stars",
            "transfer_resume_queue",
            "catalog_entry_senders",
            "seeding_receipts",
        ] {
            let non_lower: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE hash != LOWER(hash)"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(non_lower, 0, "table {table} must contain only lowercase hashes");
        }

        // Verify stricter quarantine, pinned, written_at, and lowercase name/owner retained
        let (name, owner, pinned, written_at, is_quar, quar_exp): (
            Option<String>,
            Option<String>,
            i64,
            Option<i64>,
            i64,
            Option<i64>,
        ) = conn
            .query_row(
                "SELECT name, owner_node_id, is_pinned, written_at, is_quarantined, quarantine_expires_at
                 FROM local_blobs WHERE hash = ?1",
                params![h1_lower],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(name.as_deref(), Some("notes.pdf"));
        assert_eq!(owner.as_deref(), Some("owner_a"));
        assert_eq!(pinned, 1);
        assert_eq!(written_at, Some(1500));
        assert_eq!(is_quar, 1);
        assert_eq!(quar_exp, Some(9999999999));

        // Verify blocked_blobs deduplicated & retained
        let blocked_at: i64 = conn
            .query_row(
                "SELECT blocked_at FROM blocked_blobs WHERE hash = ?1",
                params![h1_lower],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blocked_at, 200);
        let h2_blocked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM blocked_blobs WHERE hash = ?1",
                params![h2_lower],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(h2_blocked, 1);

        // Verify deleted_blobs preserved the existing lowercase-signed tuple over the uppercase variant
        let (del_at, sig): (i64, String) = conn
            .query_row(
                "SELECT deleted_at, signature FROM deleted_blobs WHERE hash = ?1",
                params![h1_lower],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(del_at, 100);
        assert_eq!(sig, "sig_old");
    }

    #[test]
    fn test_bundled_sqlite_version_at_least_3_54_0() {
        // RUSTSEC-2026-0459 / CVE-2026-119375 is fixed in SQLite 3.54.0 (3054000).
        let version_num = rusqlite::version_number();
        assert!(
            version_num >= 3_054_000,
            "bundled SQLite version_number() must be >= 3054000 (3.54.0), got {version_num}"
        );

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();
        let conn = db.lock();
        let version_str: String = conn
            .query_row("SELECT sqlite_version()", [], |r| r.get(0))
            .unwrap();
        let parts: Vec<u32> = version_str
            .split('.')
            .map(|p| p.parse::<u32>().expect("numeric SQLite version component"))
            .collect();
        assert!(
            parts.len() >= 3 && (parts[0], parts[1], parts[2]) >= (3, 54, 0),
            "SELECT sqlite_version() must be >= 3.54.0, got {version_str}"
        );
    }

    #[test]
    fn test_multi_workspace_sync_pool_persistence_switching_and_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");
        let db = std::sync::Arc::new(Database::open(&db_path).unwrap());

        // By default, only the active workspace ("") is sync-enabled.
        assert!(db.is_workspace_sync_enabled(""));
        assert_eq!(db.enabled_sync_secrets(), vec!["".to_string()]);
        assert_eq!(db.enabled_sync_workspaces().len(), 1);

        // Create two private workspaces with isolated files, then return to public.
        db.switch_network("course-alpha").unwrap();
        crate::storage::blob_tracker::upsert_blob(&db, "hash_alpha", Some("alpha.pdf"), 100, true, None).unwrap();
        db.switch_network("course-beta").unwrap();
        crate::storage::blob_tracker::upsert_blob(&db, "hash_beta", Some("beta.pdf"), 200, true, None).unwrap();
        db.switch_network("").unwrap();

        // Enable background sync on course-alpha while viewing public.
        db.set_workspace_sync_enabled("course-alpha", true).unwrap();
        let enabled = db.enabled_sync_workspaces();
        assert_eq!(enabled.len(), 2);
        assert!(db.is_workspace_sync_enabled(""));
        assert!(db.is_workspace_sync_enabled("course-alpha"));
        assert!(!db.is_workspace_sync_enabled("course-beta"));

        // Verify list_network_databases reports accurate sync_enabled flags.
        let list = db.list_network_databases().unwrap();
        let public_info = list.iter().find(|n| n.network_secret.is_empty()).unwrap();
        let alpha_info = list.iter().find(|n| n.network_secret == "course-alpha").unwrap();
        let beta_info = list.iter().find(|n| n.network_secret == "course-beta").unwrap();
        assert!(public_info.is_active && public_info.sync_enabled);
        assert!(!alpha_info.is_active && alpha_info.sync_enabled && alpha_info.file_count == 1);
        assert!(!beta_info.is_active && !beta_info.sync_enabled && beta_info.file_count == 1);

        // Disabling the currently active workspace must be rejected.
        assert!(db.set_workspace_sync_enabled("", false).is_err());

        // Switching active view to course-alpha MUST NOT implicitly enable background sync on
        // the workspace we just left (""). Only course-alpha was explicitly opted in.
        db.switch_network("course-alpha").unwrap();
        assert_eq!(db.active_network_secret(), "course-alpha");
        assert!(db.is_workspace_sync_enabled("course-alpha"));
        assert!(
            !db.is_workspace_sync_enabled(""),
            "switching to a background-synced workspace must not implicitly enable background sync on the previous workspace"
        );
        assert_eq!(db.enabled_sync_workspaces().len(), 1);
        let list_after_switch = db.list_network_databases().unwrap();
        let pub_after = list_after_switch.iter().find(|n| n.network_secret.is_empty()).unwrap();
        assert!(!pub_after.is_active && !pub_after.sync_enabled);

        // Switching back to public preserves course-alpha's explicit background sync opt-in.
        db.switch_network("").unwrap();
        assert!(db.is_workspace_sync_enabled(""));
        assert!(db.is_workspace_sync_enabled("course-alpha"));
        assert_eq!(db.enabled_sync_workspaces().len(), 2);

        // Explicitly enabling background sync on public while viewing course-alpha keeps BOTH syncing across restart.
        db.switch_network("course-alpha").unwrap();
        db.set_workspace_sync_enabled("", true).unwrap();
        assert!(db.is_workspace_sync_enabled("course-alpha"));
        assert!(db.is_workspace_sync_enabled(""));
        assert_eq!(db.enabled_sync_workspaces().len(), 2);

        // Verify persistence across Database::open() restart.
        drop(db);
        let reopened = std::sync::Arc::new(Database::open(&db_path).unwrap());
        assert_eq!(reopened.active_network_secret(), "course-alpha");
        assert!(reopened.is_workspace_sync_enabled("course-alpha"));
        assert!(reopened.is_workspace_sync_enabled(""));
        assert_eq!(reopened.enabled_sync_workspaces().len(), 2);

        // Switch back to public, disable course-alpha, and disable public? Public is active so disable course-alpha only.
        reopened.switch_network("").unwrap();
        reopened.set_workspace_sync_enabled("course-alpha", false).unwrap();
        assert!(!reopened.is_workspace_sync_enabled("course-alpha"));
        assert_eq!(reopened.enabled_sync_workspaces().len(), 1);

        // Restarting while active ("") is in sync_workspaces.json keeps "" opted-in if we later switch away.
        reopened.set_workspace_sync_enabled("course-alpha", true).unwrap();
        assert!(reopened.is_workspace_sync_enabled("course-alpha"));
        let bumped = reopened.delete_network_database("course-alpha").unwrap();
        assert!(bumped, "deleting a sync-enabled workspace must report generation bump");
        assert!(!reopened.is_workspace_sync_enabled("course-alpha"));
        assert_eq!(reopened.enabled_sync_workspaces().len(), 1);
    }

    #[test]
    fn test_private_workspace_assignable_names_validation_persistence_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");
        let db = std::sync::Arc::new(Database::open(&db_path).unwrap());

        let secret_a = "cs301-passphrase-2026";
        let secret_b = "thesis-passphrase-2026";
        db.switch_network(secret_a).unwrap();
        db.switch_network(secret_b).unwrap();
        db.switch_network("").unwrap();

        // Default names before assignment
        let initial = db.list_network_databases().unwrap();
        let a_init = initial.iter().find(|n| n.network_secret == secret_a).unwrap();
        assert!(a_init.custom_name.is_none());
        assert!(a_init.display_name.starts_with("Private Workspace #"));

        // Validation guards: open swarm, passphrase equality (AUDIT-57), length, control & Bidi/RTLO
        assert!(db.set_workspace_name("", "Public Alias").is_err());
        assert!(db.set_workspace_name(secret_a, secret_a).is_err());
        assert!(db.set_workspace_name(secret_a, &"A".repeat(MAX_WORKSPACE_NAME_LEN + 1)).is_err());
        assert!(db.set_workspace_name(secret_a, "Bad\nName").is_err());
        assert!(db.set_workspace_name(secret_a, "Spoof\u{202E}fdp").is_err());
        assert!(db.set_workspace_name(secret_a, "Spoof\u{2066}iso").is_err());

        // Assign custom names to both private workspaces
        let assigned = db.set_workspace_name(secret_a, "  Algorithms CS301  ").unwrap();
        assert_eq!(assigned.as_deref(), Some("Algorithms CS301"));
        db.set_workspace_name(secret_b, "Thesis Lab").unwrap();

        let listed = db.list_network_databases().unwrap();
        let a_info = listed.iter().find(|n| n.network_secret == secret_a).unwrap();
        let b_info = listed.iter().find(|n| n.network_secret == secret_b).unwrap();
        assert_eq!(a_info.display_name, "Algorithms CS301");
        assert_eq!(a_info.custom_name.as_deref(), Some("Algorithms CS301"));
        assert_eq!(b_info.display_name, "Thesis Lab");
        assert_eq!(b_info.custom_name.as_deref(), Some("Thesis Lab"));

        // Verify workspace_names.json persists across restart and NEVER stores plaintext secrets
        let names_json = fs::read_to_string(dir.path().join(WORKSPACE_NAMES_FILE)).unwrap();
        assert!(!names_json.contains(secret_a));
        assert!(!names_json.contains(secret_b));
        assert!(names_json.contains("Algorithms CS301"));

        drop(db);
        let reopened = std::sync::Arc::new(Database::open(&db_path).unwrap());
        assert_eq!(
            reopened.get_workspace_name(secret_a).as_deref(),
            Some("Algorithms CS301")
        );
        assert_eq!(
            reopened.get_workspace_name(secret_b).as_deref(),
            Some("Thesis Lab")
        );

        // Clearing name with empty/whitespace reverts to safe default
        assert_eq!(reopened.set_workspace_name(secret_a, "   ").unwrap(), None);
        let after_clear = reopened.list_network_databases().unwrap();
        let a_cleared = after_clear.iter().find(|n| n.network_secret == secret_a).unwrap();
        assert!(a_cleared.custom_name.is_none());
        assert!(a_cleared.display_name.starts_with("Private Workspace #"));

        // Deleting a private workspace removes its stored custom name
        reopened.delete_network_database(secret_b).unwrap();
        assert!(reopened.get_workspace_name(secret_b).is_none());
        assert!(
            !dir.path().join(WORKSPACE_NAMES_FILE).exists(),
            "workspace_names.json should be removed once all custom names are cleared/deleted"
        );
    }

    #[test]
    fn test_multi_workspace_security_invariants_and_regressions() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");
        let db = std::sync::Arc::new(Database::open(&db_path).unwrap());

        let secret_a = "super-secret-cohort-alpha-2026";
        let secret_b = "super-secret-cohort-beta-2026";
        let shared_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        // 1. Seed shared hash in Public and Private Alpha; verify cross-workspace reference guard (HIGH-1)
        crate::storage::blob_tracker::upsert_blob(&db, shared_hash, Some("shared.pdf"), 100, true, None).unwrap();
        assert!(!db.is_hash_referenced_in_other_workspaces(shared_hash));

        db.switch_network(secret_a).unwrap();
        crate::storage::blob_tracker::upsert_blob(&db, shared_hash, Some("shared.pdf"), 100, true, None).unwrap();
        assert!(
            db.is_hash_referenced_in_other_workspaces(shared_hash),
            "Public DB still references shared_hash; must not physically delete from shared FsStore"
        );

        // 2. AUDIT-57 / F-03 / MEDIUM-3: display_name and Debug must NEVER expose plaintext passphrase
        let list = db.list_network_databases().unwrap();
        let alpha_info = list.iter().find(|n| n.network_secret == secret_a).unwrap();
        assert!(!alpha_info.display_name.contains(secret_a));
        assert!(alpha_info.display_name.starts_with("Private Workspace #"));
        let dbg = format!("{alpha_info:?}");
        assert!(!dbg.contains(secret_a), "Debug output leaked plaintext secret: {dbg}");
        assert!(dbg.contains("[REDACTED]"));

        // 3. HIGH-2: Background workspace handle shares app-global network profile (cannot clobber Campus)
        db.set_setting("network_profile_override", "campus").unwrap();
        db.switch_network("").unwrap();
        db.set_workspace_sync_enabled(secret_a, true).unwrap();
        let workspaces = db.enabled_sync_workspaces();
        let (_, alpha_bg) = workspaces.iter().find(|(s, _)| s == secret_a).unwrap();
        assert_eq!(
            alpha_bg.global_network_profile_override().as_deref(),
            Some("campus")
        );
        // Flipping global override on active DB immediately propagates to background handle
        db.set_setting("network_profile_override", "trusted").unwrap();
        assert_eq!(
            alpha_bg.global_network_profile_override().as_deref(),
            Some("trusted")
        );
        db.set_setting("network_profile_override", "campus").unwrap();
        assert_eq!(
            alpha_bg.global_network_profile_override().as_deref(),
            Some("campus")
        );

        // 4. MEDIUM-4: Switching view to an un-enabled workspace (secret_b) must NOT permanently enroll it
        db.switch_network(secret_b).unwrap();
        assert!(db.is_workspace_sync_enabled(secret_b)); // active is syncing while viewed
        db.switch_network("").unwrap();
        assert!(
            !db.is_workspace_sync_enabled(secret_b),
            "merely viewing secret_b must not enroll it permanently into background sync"
        );
        assert!(db.is_workspace_sync_enabled(secret_a));

        // 5. HIGH-5: transfer_files_to_network targeting the active workspace must NOT bump network_generation
        let gen_before = db.network_generation();
        let summary = db.transfer_files_to_network(secret_a, "", "node_local").unwrap();
        assert_eq!(summary.transferred_count, 1);
        assert_eq!(
            db.network_generation(),
            gen_before,
            "transferring into active DB must not bump network_generation and brick P2P router"
        );

        // 6. HIGH-4: Enforce MAX_SYNC_WORKSPACES and MAX_NETWORK_SECRET_LEN
        assert!(db.set_workspace_sync_enabled(&"x".repeat(MAX_NETWORK_SECRET_LEN + 1), true).is_err());
        for i in 0..(MAX_SYNC_WORKSPACES - 2) {
            db.set_workspace_sync_enabled(&format!("cap-ws-{i}"), true).unwrap();
        }
        assert!(
            db.set_workspace_sync_enabled("cap-ws-overflow", true).is_err(),
            "enabling more than MAX_SYNC_WORKSPACES simultaneous workspaces must fail"
        );
    }

    #[test]
    fn startup_sweeps_orphaned_quarantine_reports_and_file_ratings() {
        let dir = tempfile::tempdir().unwrap();
        let live_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let orphan_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        {
            let db = Database::open(dir.path()).unwrap();
            let conn = db.lock();
            conn.execute(
                "INSERT INTO local_blobs(hash, size_bytes, last_accessed_at, is_pinned)
                 VALUES(?1, 128, 1000, 0)",
                params![live_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO quarantine_reports(hash, reporter_node_id, reported_at, reason)
                 VALUES(?1, 'rep_live', 1000, 'live'), (?2, 'rep_orphan', 1000, 'orphan')",
                params![live_hash, orphan_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_ratings(hash, voter_node_id, rating, voted_at)
                 VALUES(?1, 'voter_live', 1, 1000), (?2, 'voter_orphan', -1, 1000)",
                params![live_hash, orphan_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_delete_votes(hash, voter_node_id, voted_at)
                 VALUES(?1, 'dv_live', 1000), (?2, 'dv_orphan', 1000)",
                params![live_hash, orphan_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_keep_votes(hash, voter_node_id, voted_at)
                 VALUES(?1, 'kv_live', 1000), (?2, 'kv_orphan', 1000)",
                params![live_hash, orphan_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_seeds(hash, peer_node_id, last_seen_at)
                 VALUES(?1, 'seed_live', 1000), (?2, 'seed_orphan', 1000)",
                params![live_hash, orphan_hash],
            )
            .unwrap();
        }

        // Reopening the database must sweep orphaned metadata across all 5 tables while keeping live rows intact
        let reopened = Database::open(dir.path()).unwrap();
        let conn = reopened.lock();
        for table in [
            "quarantine_reports",
            "file_ratings",
            "file_delete_votes",
            "file_keep_votes",
            "file_seeds",
        ] {
            let live_count: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE hash = ?1"),
                    params![live_hash],
                    |r| r.get(0),
                )
                .unwrap();
            let orphan_count: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE hash = ?1"),
                    params![orphan_hash],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(live_count, 1, "live row must remain in {table}");
            assert_eq!(orphan_count, 0, "orphan row must be swept from {table}");
        }
    }

    #[test]
    fn test_global_updater_state_persistence_permissions_and_batch_updates() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");
        let db = std::sync::Arc::new(Database::open(&db_path).unwrap());

        let updater_file = dir.path().join(UPDATER_STATE_FILE);
        assert!(
            !updater_file.exists(),
            "fresh database with no updater writes should not create updater_state.json yet"
        );

        // Write all 10 global updater keys via set_setting / update_global_updater_settings
        db.set_setting("update_target_version", "9.9.9").unwrap();
        db.set_setting(
            "update_download_url",
            "https://github.com/warior456/p2pstud/releases/download/v9.9.9/p2pstud_9.9.9.AppImage",
        )
        .unwrap();
        db.set_setting("update_asset_name", "p2pstud_9.9.9.AppImage")
            .unwrap();
        db.set_setting("update_asset_size", "42000").unwrap();
        db.update_global_updater_settings(&[
            ("update_installer_path", Some("/tmp/updates/p2pstud_9.9.9.AppImage")),
            ("update_installer_hash", Some("blake3-digest")),
            ("update_installer_sig", Some("ed25519-sig")),
            ("update_installer_sha256", Some("SHA256DIGEST")),
            ("update_pending", Some("true")),
            ("update_dismissed_session", Some("true")),
        ])
        .unwrap();

        assert!(updater_file.exists(), "updater_state.json should be created");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&updater_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "updater_state.json must be owner-only (0600)");
        }

        // Verify none of the 10 keys were written to SQLite settings
        {
            let conn = db.lock();
            for &key in GLOBAL_UPDATER_KEYS {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM settings WHERE key = ?1",
                        params![key],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 0, "global updater key {key} must not be stored in SQLite");
            }
        }

        // Batch API must reject non-updater keys without mutating state
        assert!(db
            .update_global_updater_settings(&[
                ("update_pending", Some("false")),
                ("network_profile_override", Some("trusted")),
            ])
            .is_err());
        assert_eq!(
            db.get_setting("update_pending").unwrap().as_deref(),
            Some("true")
        );

        // Share across workspace switch and background workspace handles
        let private_ws = "updater-test-workspace-alpha";
        db.switch_network(private_ws).unwrap();
        assert_eq!(
            db.get_setting("update_download_url").unwrap().as_deref(),
            Some("https://github.com/warior456/p2pstud/releases/download/v9.9.9/p2pstud_9.9.9.AppImage")
        );
        db.set_workspace_sync_enabled("", true).unwrap();
        let bg_handles = db.enabled_sync_workspaces();
        let (_, public_bg) = bg_handles.iter().find(|(s, _)| s.is_empty()).unwrap();
        assert_eq!(
            public_bg.get_setting("update_pending").unwrap().as_deref(),
            Some("true")
        );

        // Mutations on active DB immediately reflect on background handles and persist across restart
        db.delete_setting("update_dismissed_session").unwrap();
        assert!(public_bg
            .get_setting("update_dismissed_session")
            .unwrap()
            .is_none());

        drop(db);
        let reopened = Database::open(&db_path).unwrap();
        assert_eq!(
            reopened.get_setting("update_target_version").unwrap().as_deref(),
            Some("9.9.9")
        );
        assert_eq!(
            reopened.get_setting("update_pending").unwrap().as_deref(),
            Some("true")
        );
        assert!(reopened
            .get_setting("update_dismissed_session")
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_global_updater_state_migration_and_corrupt_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("p2pstud.db");
        let updater_file = dir.path().join(UPDATER_STATE_FILE);

        // Seed legacy SQLite rows before updater_state.json exists
        {
            let db = Database::open(&db_path).unwrap();
            let conn = db.lock();
            for (k, v) in [
                ("update_target_version", "2.0.0"),
                ("update_pending", "true"),
                ("update_installer_path", "/tmp/legacy-installer.AppImage"),
            ] {
                conn.execute(
                    "INSERT INTO settings(key, value) VALUES(?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![k, v],
                )
                .unwrap();
            }
        }
        assert!(!updater_file.exists());

        // First launch after upgrade migrates legacy rows into updater_state.json and deletes them from SQLite
        {
            let db = Database::open(&db_path).unwrap();
            assert!(updater_file.exists(), "migration should create updater_state.json");
            assert_eq!(
                db.get_setting("update_target_version").unwrap().as_deref(),
                Some("2.0.0")
            );
            assert_eq!(
                db.get_setting("update_pending").unwrap().as_deref(),
                Some("true")
            );
            assert_eq!(
                db.get_setting("update_installer_path").unwrap().as_deref(),
                Some("/tmp/legacy-installer.AppImage")
            );

            let conn = db.lock();
            for key in [
                "update_target_version",
                "update_pending",
                "update_installer_path",
            ] {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM settings WHERE key = ?1",
                        params![key],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 0, "migrated legacy key {key} must be deleted from SQLite");
            }

            // Inject a rogue SQLite row while updater_state.json already exists
            conn.execute(
                "INSERT INTO settings(key, value) VALUES('update_download_url', 'https://evil.example/x.exe')",
                [],
            )
            .unwrap();
        }

        // Subsequent launch must NOT import the rogue SQLite row and must scrub it
        {
            let db = Database::open(&db_path).unwrap();
            assert!(db.get_setting("update_download_url").unwrap().is_none());
            assert_eq!(
                db.get_setting("update_target_version").unwrap().as_deref(),
                Some("2.0.0")
            );
            let conn = db.lock();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM settings WHERE key = 'update_download_url'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 0);
        }

        // Empty file falls back gracefully to empty map without panicking
        fs::write(&updater_file, "").unwrap();
        {
            let db = Database::open(&db_path).unwrap();
            assert!(db.get_setting("update_target_version").unwrap().is_none());
            assert!(db.get_setting("update_pending").unwrap().is_none());
        }

        // Corrupted JSON falls back gracefully to empty map without panicking
        fs::write(&updater_file, "{corrupted json").unwrap();
        {
            let db = Database::open(&db_path).unwrap();
            assert!(db.get_setting("update_target_version").unwrap().is_none());
            assert!(db.get_setting("update_pending").unwrap().is_none());
        }
    }

    #[test]
    fn test_transfer_files_registers_new_target_in_known_networks_without_auto_sync() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();

        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, written_at)
                 VALUES ('hash_seed_1', 2048, 1700000000, 1, 'notes.pdf', 1700000000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name, written_at)
                 VALUES ('hash_cloud_1', 4096, 1700000000, 0, 'remote.pdf', NULL)",
                [],
            )
            .unwrap();
        }

        // Transfer to a brand-new passphrase with surrounding whitespace
        let summary = db
            .transfer_files_to_network("", "  brand-new-target-2026  ", "node_local")
            .unwrap();
        assert_eq!(summary.transferred_count, 1);
        assert_eq!(summary.skipped_cloud_only_count, 1);
        assert_eq!(summary.total_bytes_transferred, 2048);

        // New trimmed passphrase must appear in list_network_databases with transferred count and opt-in sync disabled
        let listed = db.list_network_databases().unwrap();
        let target_info = listed
            .iter()
            .find(|d| d.network_secret == "brand-new-target-2026")
            .expect("newly created transfer destination must be registered in list_network_databases");
        assert_eq!(target_info.file_count, 1);
        assert_eq!(target_info.seedable_file_count, 1);
        assert!(!target_info.is_active);
        assert!(
            !target_info.sync_enabled,
            "transfer target registration must preserve opt-in background sync default"
        );

        // Reopen from disk to confirm known_networks.json persisted the trimmed destination
        drop(db);
        let reopened = Database::open(&dir.path().join("p2pstud.db")).unwrap();
        let reopened_list = reopened.list_network_databases().unwrap();
        let persisted_info = reopened_list
            .iter()
            .find(|d| d.network_secret == "brand-new-target-2026")
            .expect("transfer destination must persist in known_networks.json across restart");
        assert_eq!(persisted_info.file_count, 1);
        assert!(!persisted_info.sync_enabled);

        // Failed transfer must not register invalid destination
        let oversized = "z".repeat(MAX_NETWORK_SECRET_LEN + 1);
        assert!(reopened
            .transfer_files_to_network("", &oversized, "node_local")
            .is_err());
        let after_err = reopened.list_network_databases().unwrap();
        assert!(after_err.iter().all(|d| d.network_secret != oversized));
    }

    #[test]
    fn test_delete_non_syncing_and_syncing_workspaces_return_expected_generation_flag() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();

        db.switch_network("inactive-nosync-2026").unwrap();
        db.switch_network("inactive-syncing-2026").unwrap();
        db.switch_network("").unwrap();
        db.set_workspace_sync_enabled("inactive-syncing-2026", true)
            .unwrap();

        // Deleting a non-syncing inactive workspace returns Ok(false) and removes it from registry
        let bumped_nosync = db.delete_network_database("inactive-nosync-2026").unwrap();
        assert!(!bumped_nosync);
        let list_mid = db.list_network_databases().unwrap();
        assert!(list_mid
            .iter()
            .all(|d| d.network_secret != "inactive-nosync-2026"));

        // Deleting a syncing inactive workspace returns Ok(true) and removes it from registry
        let bumped_sync = db.delete_network_database("inactive-syncing-2026").unwrap();
        assert!(bumped_sync);
        let list_after = db.list_network_databases().unwrap();
        assert!(list_after
            .iter()
            .all(|d| d.network_secret != "inactive-syncing-2026"));

        // Deleting the active workspace fails
        assert!(db.delete_network_database("").is_err());
    }

    #[test]
    fn clear_active_database_wipes_all_9_catalog_tables_and_orphans_preserving_settings_and_other_networks() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();
        let blob_dir = db.resolve_blob_dir();
        let data_dir = blob_dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let active_hash = format!("{:064x}", 0x1111u64);
        let other_hash = format!("{:064x}", 0x2222u64);
        let active_blob_path = data_dir.join(format!("{active_hash}.data"));
        let other_blob_path = data_dir.join(format!("{other_hash}.data"));

        // Seed a separate private network database with its own blob & disk file.
        db.switch_network("other-private-workspace").unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name)
                 VALUES (?1, 128, 1000, 0, 'other.pdf')",
                params![&other_hash],
            )
            .unwrap();
        }
        std::fs::write(&other_blob_path, b"other-workspace-bytes").unwrap();

        // Switch back to the default public workspace and populate all 9 catalog tables + custom settings.
        db.switch_network("").unwrap();
        db.set_setting("cache_limit_bytes", "987654321").unwrap();
        db.set_setting("theme", "dark").unwrap();
        std::fs::write(&active_blob_path, b"active-workspace-bytes").unwrap();

        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name)
                 VALUES (?1, 256, 2000, 0, 'active.pdf')",
                params![&active_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_seeds (hash, peer_node_id, last_seen_at)
                 VALUES (?1, 'peer_1', 2000)",
                params![&active_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO virtual_folders (path, created_at) VALUES ('CS101/Lectures', 2000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_keep_votes (hash, voter_node_id, voted_at)
                 VALUES (?1, 'voter_1', 2000)",
                params![&active_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_ratings (hash, voter_node_id, rating, voted_at)
                 VALUES (?1, 'voter_1', 1, 2000)",
                params![&active_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_stars (hash, starred_at) VALUES (?1, 2000)",
                params![&active_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO quarantine_reports (hash, reporter_node_id, reported_at, reason)
                 VALUES (?1, 'reporter_1', 2000, 'spam')",
                params![&active_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO transfer_resume_queue (hash, name, total_bytes, received_bytes, source_peer, created_at, updated_at)
                 VALUES (?1, 'active.pdf', 256, 64, 'peer_1', 2000, 2000)",
                params![&active_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO deleted_blobs (hash, owner_node_id, deleted_at, signature)
                 VALUES (?1, 'owner_1', 2000, 'sig_abc')",
                params![&active_hash],
            )
            .unwrap();
        }

        // Execute clear_active_database on the public workspace.
        db.clear_active_database().unwrap();

        // All 9 catalog tables in the active DB must be empty.
        let catalog_tables = [
            "file_seeds",
            "local_blobs",
            "virtual_folders",
            "file_keep_votes",
            "file_ratings",
            "file_stars",
            "quarantine_reports",
            "transfer_resume_queue",
            "deleted_blobs",
        ];
        {
            let conn = db.lock();
            for table in catalog_tables {
                let count: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, 0, "expected table {table} to be cleared");
            }
        }

        // Settings in the active DB must be preserved.
        assert_eq!(
            db.get_setting("cache_limit_bytes").unwrap().as_deref(),
            Some("987654321")
        );
        assert_eq!(db.get_setting("theme").unwrap().as_deref(), Some("dark"));

        // Active-only disk blob was purged, while the other workspace's disk blob survives.
        assert!(
            !active_blob_path.exists(),
            "orphaned active workspace disk blob must be removed"
        );
        assert!(
            other_blob_path.exists(),
            "other workspace's disk blob must not be removed"
        );

        // Other workspace's SQLite database must be completely untouched.
        db.switch_network("other-private-workspace").unwrap();
        let other_count: i64 = {
            let conn = db.lock();
            conn.query_row(
                "SELECT COUNT(*) FROM local_blobs WHERE hash = ?1",
                params![&other_hash],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            other_count, 1,
            "other network database records must remain intact"
        );
    }

    #[test]
    fn clear_active_database_single_workspace_wipes_disk_blobs_delete_votes_and_senders() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("p2pstud.db")).unwrap();
        let blob_dir = db.resolve_blob_dir();
        let data_dir = blob_dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let h1 = format!("{:064x}", 0xaaaa_1111u64);
        let h2 = format!("{:064x}", 0xbbbb_2222u64);
        let h1_data = data_dir.join(format!("{h1}.data"));
        let h1_obao = data_dir.join(format!("{h1}.obao4"));
        let h2_data = data_dir.join(format!("{h2}.data"));
        std::fs::write(&h1_data, b"single-workspace-blob-1").unwrap();
        std::fs::write(&h1_obao, b"outboard-1").unwrap();
        std::fs::write(&h2_data, b"single-workspace-blob-2").unwrap();

        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO local_blobs (hash, size_bytes, last_accessed_at, is_pinned, name)
                 VALUES (?1, 128, 1000, 0, 'doc1.pdf'), (?2, 256, 1000, 1, 'doc2.pdf')",
                params![&h1, &h2],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_delete_votes (hash, voter_node_id, voted_at)
                 VALUES (?1, 'voter_1', 1000)",
                params![&h1],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO catalog_entry_senders (hash, sender_peer_id)
                 VALUES (?1, 'sender_1'), (?2, 'sender_2')",
                params![&h1, &h2],
            )
            .unwrap();
        }

        // Single-workspace clear must wipe disk files AND file_delete_votes + catalog_entry_senders
        db.clear_active_database().unwrap();

        assert!(!h1_data.exists(), "h1 .data file must be wiped on single-workspace clear");
        assert!(!h1_obao.exists(), "h1 .obao4 file must be wiped on single-workspace clear");
        assert!(!h2_data.exists(), "h2 .data file must be wiped on single-workspace clear");

        let conn = db.lock();
        for table in ["local_blobs", "file_delete_votes", "catalog_entry_senders"] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0, "expected {table} to be empty after clear_active_database");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_database_open_restricts_real_private_files_and_skips_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let data_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();

        // Real private file inside data_dir with permissive 0o644 mode should be tightened to 0o600.
        let real_known = data_dir.path().join("known_networks.json");
        fs::write(&real_known, "[]").unwrap();
        fs::set_permissions(&real_known, fs::Permissions::from_mode(0o644)).unwrap();

        // External target outside data_dir referenced via symlink inside data_dir must NOT be chmodded.
        let external_target = outside_dir.path().join("external_secret.txt");
        fs::write(&external_target, "").unwrap();
        fs::set_permissions(&external_target, fs::Permissions::from_mode(0o644)).unwrap();
        let symlinked_active = data_dir.path().join("active_network.txt");
        symlink(&external_target, &symlinked_active).unwrap();

        let db_path = data_dir.path().join("p2pstud.db");
        let _db = Database::open(&db_path).unwrap();

        let real_mode = fs::metadata(&real_known).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            real_mode, 0o600,
            "real private file in data_dir must be tightened to 0o600 on Database::open"
        );

        let db_file = data_dir.path().join("p2pstud_default.db");
        let db_mode = fs::metadata(&db_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            db_mode, 0o600,
            "opened workspace SQLite database must be tightened to 0o600"
        );

        let external_mode = fs::metadata(&external_target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            external_mode, 0o644,
            "restrict_existing_private_file must not mutate permissions on external symlink targets"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_symlinked_updater_state_falls_back_to_empty_and_scrubs_legacy_rows() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let data_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let db_path = data_dir.path().join("p2pstud.db");

        // Seed legacy update_* rows directly in SQLite before creating a symlinked updater_state.json.
        {
            let db = Database::open(&db_path).unwrap();
            let conn = db.lock();
            for (k, v) in [
                ("update_target_version", "2.5.0"),
                ("update_pending", "true"),
                ("update_installer_path", "/tmp/legacy.AppImage"),
            ] {
                conn.execute(
                    "INSERT INTO settings(key, value) VALUES(?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![k, v],
                )
                .unwrap();
            }
        }

        // Create an external updater_state.json target with untrusted values and 0o644 permissions,
        // and point data_dir/updater_state.json to it via symlink.
        let external_updater = outside_dir.path().join("external_updater_state.json");
        fs::write(
            &external_updater,
            r#"{"update_target_version":"9.9.9","update_pending":"true","update_installer_path":"/tmp/evil.AppImage"}"#,
        )
        .unwrap();
        fs::set_permissions(&external_updater, fs::Permissions::from_mode(0o644)).unwrap();

        let symlinked_updater = data_dir.path().join(UPDATER_STATE_FILE);
        symlink(&external_updater, &symlinked_updater).unwrap();

        // Database::open must refuse to follow the symlink, return an empty updater state,
        // leave the external target's permissions untouched, and scrub legacy SQLite rows.
        let reopened = Database::open(&db_path).unwrap();
        assert!(
            reopened.get_setting("update_target_version").unwrap().is_none(),
            "symlinked updater_state.json must not load external target values"
        );
        assert!(
            reopened.get_setting("update_pending").unwrap().is_none(),
            "symlinked updater_state.json must fall back to empty map"
        );
        assert!(
            reopened.get_setting("update_installer_path").unwrap().is_none(),
            "symlinked updater_state.json must not expose external installer path"
        );

        let external_mode = fs::metadata(&external_updater).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            external_mode, 0o644,
            "symlinked updater_state.json target must keep its original permissions"
        );

        let conn = reopened.lock();
        for key in [
            "update_target_version",
            "update_pending",
            "update_installer_path",
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM settings WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                count, 0,
                "legacy SQLite key {key} must be scrubbed even when updater_state.json is a symlink"
            );
        }
    }

    #[test]
    fn wave2_migration_step_rolls_back_atomically_on_error_and_indexes_uncached_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("wave2_mig.db")).unwrap();
        let initial_version = MIGRATIONS.len() as i64;

        let conn = db.lock();
        // 1. Failing migration step rolls back all partial DDL/DML and preserves PRAGMA user_version.
        let failing_sql = "
            CREATE TABLE _should_roll_back (id INTEGER PRIMARY KEY);
            INSERT INTO _should_roll_back(id) VALUES (1);
            SELECT * FROM definitely_nonexistent_table_xyz;
        ";
        assert!(
            apply_migration_step_in_tx(&conn, MIGRATIONS.len() + 1, failing_sql).is_err(),
            "failing migration must return Err"
        );
        let version_after_fail: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            version_after_fail, initial_version,
            "PRAGMA user_version must remain unchanged when a migration step rolls back"
        );
        let rolled_back_table: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_should_roll_back'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rolled_back_table, 0,
            "DDL executed before the failing statement must be rolled back"
        );

        // 2. Migration 0028 partial expression index exists and is selected by SQLite for per-owner uncached cap counts.
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM local_blobs \
                 WHERE LOWER(TRIM(owner_node_id)) = ?1 AND (written_at IS NULL OR written_at = 0)",
            )
            .unwrap()
            .query_map(params!["abc"], |r| r.get::<_, String>(3))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(
            plan.iter().any(|line| line.contains("idx_local_blobs_uncached_owner_norm")),
            "expected SQLite query planner to use idx_local_blobs_uncached_owner_norm, got: {plan:?}"
        );
    }
}
