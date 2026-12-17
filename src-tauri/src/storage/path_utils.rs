// src-tauri/src/storage/path_utils.rs
// Path sanitization utilities to prevent directory traversal attacks.
// All user-supplied paths and filenames must go through `safe_join` before use.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use unicode_normalization::UnicodeNormalization;

fn strip_unc_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped.to_string());
        }
    }
    path
}

/// Join `base` with `user_input` and verify the result stays within `base`.
/// Returns an error on any path traversal attempt (e.g., "../../../etc/passwd").
pub fn safe_join(base: &Path, user_input: &str) -> Result<PathBuf> {
    // Reject null bytes — they would truncate paths on C-backed syscalls.
    if user_input.contains('\0') {
        bail!("path contains null byte");
    }

    let joined = base.join(user_input);

    // Canonicalize requires the path to exist on disk.
    let canonical = strip_unc_prefix(
        joined
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("path does not exist or cannot be resolved: {e}"))?,
    );

    let canonical_base = strip_unc_prefix(
        base.canonicalize()
            .map_err(|e| anyhow::anyhow!("base path cannot be resolved: {e}"))?,
    );

    if !canonical.starts_with(&canonical_base) {
        bail!(
            "path traversal attempt: '{}' is outside base '{}'",
            canonical.display(),
            canonical_base.display()
        );
    }
    Ok(canonical)
}

/// Like `safe_join`, but for paths that may not yet exist on disk.
/// Rejects null bytes, Bidi chars, Windows ADS (`:`), trailing dots/spaces,
/// lexical traversal, and symlink/junction escapes on any existing ancestor (AUDIT-33).
pub fn safe_join_new(base: &Path, user_input: &str) -> Result<PathBuf> {
    if user_input.contains('\0') {
        bail!("path contains null byte");
    }
    if user_input.chars().any(|c| BIDI_CONTROL_CHARS.contains(&c)) {
        bail!("path contains forbidden bidirectional formatting characters");
    }
    if user_input.contains(':') {
        bail!("path contains forbidden colon / Windows ADS stream separator");
    }

    // Reject trailing dots/spaces on any path segment (Windows CreateFileW strips them,
    // which could bypass extension/masquerading checks — AUDIT-33).
    for segment in user_input.split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            continue;
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            bail!("path component '{}' has forbidden trailing dot or space", segment);
        }
    }

    // The canonical base must exist (we only relax requirements for the child).
    let canonical_base = strip_unc_prefix(
        base.canonicalize()
            .map_err(|e| anyhow::anyhow!("base path cannot be resolved: {e}"))?,
    );

    let joined = canonical_base.join(user_input);
    let normalized = normalize_path(&joined);

    if !normalized.starts_with(&canonical_base) {
        bail!(
            "path traversal attempt: '{}' is outside base '{}'",
            normalized.display(),
            canonical_base.display()
        );
    }

    // SECURITY (AUDIT-33): Canonicalize the deepest existing ancestor to defeat
    // symlink and NTFS junction escapes inside `base`.
    let mut probe = normalized.as_path();
    while !probe.exists() {
        match probe.parent() {
            Some(p) => probe = p,
            None => break,
        }
    }
    if probe.exists() {
        let canonical_ancestor = strip_unc_prefix(
            probe
                .canonicalize()
                .map_err(|e| anyhow::anyhow!("ancestor path cannot be resolved: {e}"))?,
        );
        if !canonical_ancestor.starts_with(&canonical_base) {
            bail!(
                "symlink/junction escape detected: '{}' resolves outside base '{}'",
                canonical_ancestor.display(),
                canonical_base.display()
            );
        }
    }

    Ok(normalized)
}

/// Lexically normalize a path by resolving `.` and `..` components without
/// hitting the filesystem. This is conservative — it does not follow symlinks.
fn normalize_path(path: &Path) -> PathBuf {
    let mut components: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                // Pop the last real component (if any) — this removes `..`.
                components.pop();
            }
            std::path::Component::CurDir => {
                // Skip `.` — it adds nothing.
            }
            c => {
                components.push(c.as_os_str().to_owned());
            }
        }
    }
    components.iter().collect()
}

/// Bidirectional formatting and override characters (e.g. Right-to-Left Override U+202E)
/// which can be abused to spoof executable extensions (e.g. document[U+202E]fdp.exe).
pub const BIDI_CONTROL_CHARS: &[char] = &[
    '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', // LRE, RLE, PDF, LRO, RLO
    '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',             // LRI, RLI, FSI, PDI
    '\u{200E}', '\u{200F}',                                     // LRM, RLM
    '\u{061C}',                                                 // ALM
];

/// Validate and sanitize a virtual workspace path/filename.
/// Ensures the path is strictly relative, normalized with forward slashes `/`,
/// does not contain directory traversal (`..`), null bytes, Windows drive prefixes,
/// reserved device names, bidirectional overrides, or invalid filename characters.
pub fn sanitize_virtual_path(raw: &str) -> Result<String> {
    if raw.contains('\0') {
        bail!("path contains null byte");
    }

    if raw.chars().any(|c| BIDI_CONTROL_CHARS.contains(&c)) {
        bail!("path contains forbidden bidirectional/override formatting characters");
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("path cannot be empty");
    }

    // Reject Windows drive letters (e.g. "C:", "D:\")
    if trimmed.len() >= 2 && trimmed.chars().nth(1) == Some(':') {
        bail!("absolute drive paths not permitted");
    }

    // Convert Windows backslashes to standard forward slashes
    let normalized = trimmed.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();

    if parts.is_empty() {
        bail!("path contains no valid components");
    }

    const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];
    const RESERVED_NAMES: &[&str] = &[
        "CON", "PRN", "AUX", "NUL",
        "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];

    let mut clean_parts = Vec::with_capacity(parts.len());
    for segment in &parts {
        let raw_seg = segment.trim();
        if raw_seg == "." || raw_seg == ".." {
            bail!("directory traversal '..' detected in path");
        }
        // Strip trailing dots and whitespace to prevent Windows CreateFileW extension/MotW bypasses (AUDIT-02).
        let seg = raw_seg.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
        if seg.is_empty() || seg == "." || seg == ".." {
            bail!("invalid path component '{raw_seg}'");
        }
        if seg
            .chars()
            .any(|c| FORBIDDEN_CHARS.contains(&c) || c.is_control() || BIDI_CONTROL_CHARS.contains(&c))
        {
            bail!("invalid characters in path component '{seg}'");
        }
        let base_name = seg.split('.').next().unwrap_or(seg).trim().to_ascii_uppercase();
        if RESERVED_NAMES.contains(&base_name.as_str()) {
            bail!("reserved system filename '{seg}' not permitted");
        }
        clean_parts.push(seg);
    }

    Ok(clean_parts.join("/"))
}

/// Normalize and validate a virtual file path component for cross-platform safety.
/// Returns Err if any rule is violated; returns Ok(normalized) on success.
///
/// Rules applied in order:
/// 1. Apply NFC Unicode normalization.
/// 2. Reject strings containing null bytes (\0).
/// 3. Reject strings containing Windows-illegal characters: < > : " \ | ? *
/// 4. Reject strings whose last path component (after final '/') matches a Windows reserved
///    device name (case-insensitive): CON, PRN, AUX, NUL, COM0-COM9, LPT0-LPT9.
/// 5. Reject paths exceeding 200 characters total.
/// 6. Strip leading and trailing whitespace and dots from each path component.
/// 7. After normalization, perform a case-insensitive uniqueness check against existing
///    entries in the same virtual folder. Return Err if a case-insensitive match is found.
pub fn normalize_virtual_path(input: &str, folder_sibling_names: &[&str]) -> Result<String, String> {
    // 1. Apply NFC Unicode normalization
    let nfc_input: String = input.nfc().collect();

    // 2. Reject strings containing null bytes
    if nfc_input.contains('\0') {
        return Err("Path contains null byte".to_string());
    }

    // 2b. Reject strings containing bidirectional override or embedding characters
    if nfc_input.chars().any(|c| BIDI_CONTROL_CHARS.contains(&c)) {
        return Err("Path contains forbidden bidirectional/override formatting characters".to_string());
    }

    // 3. Reject strings containing Windows-illegal characters
    const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '\\', '|', '?', '*'];
    if nfc_input.chars().any(|c| FORBIDDEN_CHARS.contains(&c) || c.is_control()) {
        return Err("Path contains illegal characters: < > : \" \\ | ? *".to_string());
    }

    // Split components by forward slash
    let raw_components: Vec<&str> = nfc_input.split('/').collect();
    if raw_components.is_empty() {
        return Err("Path cannot be empty".to_string());
    }

    // 6. Strip leading and trailing whitespace and dots from each path component
    let mut normalized_components = Vec::new();
    for comp in raw_components {
        let trimmed = comp.trim();
        if trimmed == ".." {
            return Err("Directory traversal '..' is not allowed".to_string());
        }
        let cleaned = trimmed.trim_matches(|c: char| c == '.' || c.is_whitespace());
        if cleaned.is_empty() {
            continue;
        }
        normalized_components.push(cleaned.to_string());
    }

    if normalized_components.is_empty() {
        return Err("Path contains no valid components".to_string());
    }

    // 4. Check Windows reserved device names on every component (including stems with spaces before dots)
    const RESERVED_NAMES: &[&str] = &[
        "CON", "PRN", "AUX", "NUL",
        "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];

    for comp in &normalized_components {
        let base_name = comp.split('.').next().unwrap_or(comp).trim().to_ascii_uppercase();
        if RESERVED_NAMES.contains(&base_name.as_str()) {
            return Err(format!("Reserved system device name '{comp}' is not allowed"));
        }
    }

    let normalized_path = normalized_components.join("/");

    // 5. Reject paths exceeding 200 characters total
    if normalized_path.len() > 200 {
        return Err("Path exceeds maximum length of 200 characters".to_string());
    }

    // 7. Case-insensitive uniqueness check against siblings
    let target_name = normalized_components.last().unwrap().as_str();
    for sibling in folder_sibling_names {
        let sibling_name = sibling.split('/').next_back().unwrap_or(sibling).trim();
        if sibling_name.eq_ignore_ascii_case(target_name) {
            return Err(format!("Case collision detected with existing file '{sibling}'"));
        }
    }

    Ok(normalized_path)
}

/// Recursively calculate the total byte size of all files in a directory.
pub fn calculate_dir_size(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&current) {
            for entry in entries.flatten() {
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        total += meta.len();
                    } else if meta.is_dir() {
                        stack.push(entry.path());
                    }
                }
            }
        }
    }
    total
}

/// Default refresh window for cached blob directory size reads.
pub const DEFAULT_DISK_SIZE_REFRESH_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(60);

#[derive(Debug)]
struct DiskSizeCacheInner {
    bytes: u64,
    dirty: bool,
    generation: u64,
    last_refreshed: Option<std::time::Instant>,
    refresh_in_flight: bool,
    cached_dir: Option<PathBuf>,
    refresh_window: std::time::Duration,
}

/// Shared O(1) cache for the blob storage directory's total byte size.
///
/// Serves `get_storage_stats` without walking the filesystem on Tokio worker threads,
/// and triggers asynchronous `spawn_blocking` refreshes only when marked dirty or past
/// its refresh window.
#[derive(Debug)]
pub struct DiskSizeCache {
    inner: std::sync::Mutex<DiskSizeCacheInner>,
}

impl Default for DiskSizeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DiskSizeCache {
    pub fn new() -> Self {
        Self::with_refresh_window(DEFAULT_DISK_SIZE_REFRESH_WINDOW)
    }

    pub fn with_refresh_window(refresh_window: std::time::Duration) -> Self {
        Self {
            inner: std::sync::Mutex::new(DiskSizeCacheInner {
                bytes: 0,
                dirty: true,
                generation: 0,
                last_refreshed: None,
                refresh_in_flight: false,
                cached_dir: None,
                refresh_window,
            }),
        }
    }

    /// Mark the cached directory size as stale so the next read or refresh recalculates it.
    pub fn mark_dirty(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.dirty = true;
            guard.generation = guard.generation.wrapping_add(1);
        }
    }

    /// Record a freshly computed directory size directly into the cache.
    pub fn update(&self, blob_dir: PathBuf, bytes: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.bytes = bytes;
            guard.cached_dir = Some(blob_dir);
            guard.dirty = false;
            guard.last_refreshed = Some(std::time::Instant::now());
            guard.refresh_in_flight = false;
        }
    }

    /// Return the currently cached byte count in O(1) time without triggering a refresh.
    pub fn get_cached(&self) -> u64 {
        self.inner.lock().map(|g| g.bytes).unwrap_or(0)
    }

    /// Return whether the cache is currently marked dirty.
    pub fn is_dirty(&self) -> bool {
        self.inner.lock().map(|g| g.dirty).unwrap_or(true)
    }

    /// Return the cached byte count in O(1) time and spawn a background `spawn_blocking`
    /// directory scan only when the cache is dirty, the blob directory changed, or the
    /// refresh window has elapsed.
    pub fn get_or_trigger_refresh(self: &std::sync::Arc<Self>, blob_dir: PathBuf) -> u64 {
        let (cached_bytes, should_refresh, started_gen) = {
            let Ok(mut guard) = self.inner.lock() else {
                return 0;
            };
            let stale_window = guard
                .last_refreshed
                .map_or(true, |t| t.elapsed() >= guard.refresh_window);
            let dir_changed = guard.cached_dir.as_ref() != Some(&blob_dir);
            let needs_refresh = !guard.refresh_in_flight && (guard.dirty || dir_changed || stale_window);
            if needs_refresh {
                guard.refresh_in_flight = true;
            }
            (guard.bytes, needs_refresh, guard.generation)
        };

        if should_refresh {
            let cache = std::sync::Arc::clone(self);
            tokio::spawn(async move {
                let scan_dir = blob_dir.clone();
                let res = tokio::task::spawn_blocking(move || calculate_dir_size(&scan_dir)).await;
                if let Ok(mut guard) = cache.inner.lock() {
                    guard.refresh_in_flight = false;
                    if let Ok(size) = res {
                        guard.bytes = size;
                        guard.cached_dir = Some(blob_dir);
                        guard.last_refreshed = Some(std::time::Instant::now());
                        if guard.generation == started_gen {
                            guard.dirty = false;
                        }
                    }
                }
            });
        }

        cached_bytes
    }

    /// Explicitly recalculate the blob directory size on a blocking thread and update the cache.
    pub async fn refresh_now(self: &std::sync::Arc<Self>, blob_dir: PathBuf) -> u64 {
        let started_gen = {
            let Ok(mut guard) = self.inner.lock() else {
                return 0;
            };
            guard.refresh_in_flight = true;
            guard.generation
        };

        let scan_dir = blob_dir.clone();
        let res = tokio::task::spawn_blocking(move || calculate_dir_size(&scan_dir)).await;

        let Ok(mut guard) = self.inner.lock() else {
            return res.unwrap_or(0);
        };
        guard.refresh_in_flight = false;
        match res {
            Ok(size) => {
                guard.bytes = size;
                guard.cached_dir = Some(blob_dir);
                guard.last_refreshed = Some(std::time::Instant::now());
                if guard.generation == started_gen {
                    guard.dirty = false;
                }
                size
            }
            Err(_) => guard.bytes,
        }
    }
}

/// Validate that a blob hash is strictly a 64-character ASCII hexadecimal BLAKE3 digest.
/// Rejects path separators, traversal sequences, whitespace, and malformed strings.
pub fn is_valid_blob_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Remove physical blob files (.data, .obao4, .sizes4, .bitfield) from disk.
pub fn delete_blob_files_from_disk(blob_dir: &Path, hash: &str) {
    if !is_valid_blob_hash(hash) {
        tracing::warn!(hash = %hash, "Refusing to delete disk blob files for invalid hash");
        return;
    }
    let extensions = ["data", "obao4", "sizes4", "bitfield"];
    let data_dir = blob_dir.join("data");
    for ext in extensions {
        let file_name = format!("{hash}.{ext}");
        if let Ok(p1) = safe_join(&data_dir, &file_name) {
            let _ = std::fs::remove_file(p1);
        }
        if let Ok(p2) = safe_join(blob_dir, &file_name) {
            let _ = std::fs::remove_file(p2);
        }
    }
}

/// Redact OS user home directory names from paths before emitting to logs or diagnostics.
/// Masks `/Users/<name>/...`, `/home/<name>/...`, and `C:\Users\<name>\...`.
pub fn redact_sensitive_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    let parts: Vec<&str> = raw.split(['/', '\\']).collect();
    let sep = if raw.contains('\\') { '\\' } else { '/' };

    let mut i = 0;
    while i < parts.len() {
        let part = parts[i];
        if i > 0 {
            out.push(sep);
        }
        out.push_str(part);
        if (part.eq_ignore_ascii_case("users") || part.eq_ignore_ascii_case("home"))
            && i + 1 < parts.len()
            && !parts[i + 1].is_empty()
        {
            out.push(sep);
            out.push_str("[USER]");
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

/// Scan blob storage directory and prune any orphaned physical files (.data, .obao4, etc.)
/// that do not exist in the active `local_blobs` database table.
pub fn cleanup_orphaned_disk_blobs(
    blob_dir: &Path,
    db: &crate::storage::db::Database,
) -> Result<u64> {
    let data_dir = blob_dir.join("data");
    if !data_dir.exists() {
        return Ok(0);
    }

    let mut known_hashes: std::collections::HashSet<String> = {
        let conn = db.lock();
        let mut stmt = conn.prepare("SELECT hash FROM local_blobs")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.flatten().collect()
    };

    // Cross-check all network databases in data_dir so we never purge blobs belonging to another network!
    // SECURITY (AUDIT-59): Fail closed if any existing other-network DB cannot be opened/queried
    // so we never risk deleting blobs that belong to an temporarily unreadable network DB.
    if let Ok(entries) = std::fs::read_dir(db.data_dir()) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if name.starts_with("p2pstud") && name.ends_with(".db") {
                    let conn = match rusqlite::Connection::open_with_flags(
                        &p,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            tracing::warn!("Aborting orphan blob pruning: could not open network DB '{}': {e}", name);
                            return Ok(0);
                        }
                    };
                    let mut stmt = match conn.prepare("SELECT hash FROM local_blobs") {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!("Aborting orphan blob pruning: could not query network DB '{}': {e}", name);
                            return Ok(0);
                        }
                    };
                    let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) {
                        Ok(r) => r,
                        Err(e) => {
                            tracing::warn!("Aborting orphan blob pruning: failed reading hashes from '{}': {e}", name);
                            return Ok(0);
                        }
                    };
                    for h in rows.flatten() {
                        known_hashes.insert(h);
                    }
                }
            }
        }
    }

    // Safety guard: if no known hashes are found across any database, do not perform destructive pruning
    if known_hashes.is_empty() {
        return Ok(0);
    }

    let mut freed_bytes = 0u64;

    // Scan data_dir
    if let Ok(entries) = std::fs::read_dir(&data_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(file_name) = path.file_name().and_then(|f| f.to_str()) {
                if let Some(hash_candidate) = file_name.split('.').next() {
                    if hash_candidate.len() == 64
                        && hash_candidate.chars().all(|c| c.is_ascii_hexdigit())
                        && !known_hashes.contains(hash_candidate)
                    {
                        if let Ok(meta) = entry.metadata() {
                            freed_bytes += meta.len();
                        }
                        let _ = std::fs::remove_file(&path);
                        tracing::info!(hash = %hash_candidate, "Removed orphaned blob file from disk: {:?}", path);
                    }
                }
            }
        }
    }

    // Also scan root blob_dir for legacy un-nested .data files
    if let Ok(entries) = std::fs::read_dir(blob_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(file_name) = path.file_name().and_then(|f| f.to_str()) {
                    if let Some(hash_candidate) = file_name.split('.').next() {
                        if hash_candidate.len() == 64
                            && hash_candidate.chars().all(|c| c.is_ascii_hexdigit())
                            && !known_hashes.contains(hash_candidate)
                        {
                            if let Ok(meta) = entry.metadata() {
                                freed_bytes += meta.len();
                            }
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
            }
        }
    }

    Ok(freed_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn path_within_base_accepted() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("subdir");
        std::fs::create_dir(&sub).unwrap();
        let result = safe_join(dir.path(), "subdir");
        assert!(result.is_ok());
        let expected = strip_unc_prefix(dir.path().canonicalize().unwrap());
        assert!(result.unwrap().starts_with(&expected));
    }

    #[test]
    fn path_traversal_rejected() {
        let dir = TempDir::new().unwrap();
        let result = safe_join(dir.path(), "../../etc/passwd");
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("traversal") || msg.contains("outside") || msg.contains("does not exist"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn null_byte_rejected() {
        let dir = TempDir::new().unwrap();
        let result = safe_join(dir.path(), "file\0name");
        assert!(result.is_err());
    }

    #[test]
    fn new_file_safe_join_accepted() {
        let dir = TempDir::new().unwrap();
        // File doesn't exist yet — safe_join_new should still work.
        let result = safe_join_new(dir.path(), "new_document.md");
        assert!(result.is_ok());
    }

    #[test]
    fn new_file_traversal_rejected() {
        let dir = TempDir::new().unwrap();
        let result = safe_join_new(dir.path(), "../outside.txt");
        assert!(result.is_err());
    }

    #[test]
    fn virtual_path_sanitization() {
        assert_eq!(sanitize_virtual_path("folder/sub/file.pdf").unwrap(), "folder/sub/file.pdf");
        assert_eq!(sanitize_virtual_path(r"folder\sub\file.pdf").unwrap(), "folder/sub/file.pdf");
        assert_eq!(sanitize_virtual_path("/root/file.txt").unwrap(), "root/file.txt");

        assert!(sanitize_virtual_path("../evil.txt").is_err());
        assert!(sanitize_virtual_path("folder/../../evil.txt").is_err());
        assert!(sanitize_virtual_path("C:\\Windows\\System32").is_err());
        assert!(sanitize_virtual_path("file\0name.txt").is_err());
        assert!(sanitize_virtual_path("COM1.txt").is_err());
        assert!(sanitize_virtual_path("CON").is_err());
        assert!(sanitize_virtual_path("bad*char.txt").is_err());
    }

    #[test]
    fn test_normalize_virtual_path_rules() {
        assert!(normalize_virtual_path("CON.pdf", &[]).is_err());
        assert!(normalize_virtual_path("notes<1>.md", &[]).is_err());
        assert!(normalize_virtual_path("notes.md", &["Notes.md"]).is_err());
        assert_eq!(
            normalize_virtual_path("  .folder. / ..file.txt.. ", &[]).unwrap(),
            "folder/file.txt"
        );
        assert!(normalize_virtual_path("file\0name.txt", &[]).is_err());
        assert!(normalize_virtual_path(&"a".repeat(201), &[]).is_err());
    }

    #[test]
    fn bidi_rtlo_rejected() {
        // RTLO character U+202E disguises an .exe as a .pdf
        let evil_virtual = "lecture_\u{202E}fdp.exe";
        assert!(sanitize_virtual_path(evil_virtual).is_err());
        assert!(normalize_virtual_path(evil_virtual, &[]).is_err());

        // LRO character U+202D
        let lro_path = "document_\u{202D}test.txt";
        assert!(sanitize_virtual_path(lro_path).is_err());
        assert!(normalize_virtual_path(lro_path, &[]).is_err());
    }

    #[test]
    fn redact_sensitive_path_masks_usernames() {
        let win = Path::new(r"C:\Users\alice\AppData\Roaming\p2pstud\p2pstud.db");
        let redacted_win = redact_sensitive_path(win);
        assert!(!redacted_win.contains("alice"));
        assert!(redacted_win.contains("[USER]"));

        let mac = Path::new("/Users/bob/Library/Application Support/p2pstud");
        let redacted_mac = redact_sensitive_path(mac);
        assert!(!redacted_mac.contains("bob"));
        assert!(redacted_mac.contains("[USER]"));

        let linux = Path::new("/home/charlie/.local/share/p2pstud");
        let redacted_linux = redact_sensitive_path(linux);
        assert!(!redacted_linux.contains("charlie"));
        assert!(redacted_linux.contains("[USER]"));
    }

    #[test]
    fn audit_01_delete_blob_files_rejects_traversal_hash() {
        let dir = TempDir::new().unwrap();
        let victim = dir.path().join("victim.data");
        std::fs::write(&victim, b"important").unwrap();
        let blobs = dir.path().join("blobs");
        std::fs::create_dir_all(blobs.join("data")).unwrap();

        assert!(!is_valid_blob_hash("../victim"));
        assert!(!is_valid_blob_hash("./0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"));
        delete_blob_files_from_disk(&blobs, "../victim");
        assert!(victim.exists(), "Traversal hash must never delete files outside blob_dir");
    }

    #[test]
    fn audit_02_and_09_trailing_dots_and_reserved_stems() {
        // Trailing dots and spaces stripped so Windows CreateFileW cannot bypass extension checks
        assert_eq!(sanitize_virtual_path("payload.exe.").unwrap(), "payload.exe");
        assert_eq!(sanitize_virtual_path("folder./payload.exe.  ").unwrap(), "folder/payload.exe");
        assert!(sanitize_virtual_path("...").is_err());

        // Space before dot on reserved device names and COM0/LPT0
        assert!(sanitize_virtual_path("CON .txt").is_err());
        assert!(sanitize_virtual_path("COM0.pdf").is_err());
        assert!(sanitize_virtual_path("LPT0").is_err());
        assert!(normalize_virtual_path("COM0/notes.txt", &[]).is_err());
        assert!(normalize_virtual_path("CON .txt", &[]).is_err());
        assert!(normalize_virtual_path("folder/../escape.txt", &[]).is_err());
    }
}
