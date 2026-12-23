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

/// Windows DOS reserved device names (with or without extensions).
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL",
    "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Returns `true` for Windows reparse tags that redirect filesystem paths
/// (symlinks, directory junctions / mount points, and WSL symlinks), while
/// allowing benign cloud or filesystem reparse attributes (e.g., OneDrive placeholders,
/// Windows Container Isolation, NTFS deduplication).
#[cfg(any(windows, test))]
pub(crate) fn is_blocked_windows_reparse_tag(tag: u32) -> bool {
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    const IO_REPARSE_TAG_LX_SYMLINK: u32 = 0xA000_001D;
    matches!(
        tag,
        IO_REPARSE_TAG_MOUNT_POINT | IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_LX_SYMLINK
    )
}

/// Returns `true` if `path` exists as a symlink or (on Windows) a link / mount-point reparse point
/// (NTFS junction, symlink, or WSL symlink), while allowing benign cloud or filesystem reparse
/// attributes (such as OneDrive placeholders or Windows Container Isolation) on ancestor directories.
/// Uses `symlink_metadata` so dangling symlinks are also detected.
pub(crate) fn is_symlink_or_junction(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
    #[cfg(windows)]
    {
        if meta.file_type().is_symlink() {
            return true;
        }
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            while matches!(wide.last(), Some(&0x5C | &0x2F)) {
                wide.pop();
            }
            // Drive roots (e.g. `C:\` -> `C:`) cannot be queried via `FindFirstFileW`.
            if wide.is_empty() || wide.ends_with(&[b':' as u16]) {
                return false;
            }
            wide.push(0);

            #[repr(C)]
            #[allow(dead_code)]
            struct FileTime {
                dw_low_date_time: u32,
                dw_high_date_time: u32,
            }

            #[repr(C)]
            #[allow(dead_code)]
            struct Win32FindDataW {
                dw_file_attributes: u32,
                ft_creation_time: FileTime,
                ft_last_access_time: FileTime,
                ft_last_write_time: FileTime,
                n_file_size_high: u32,
                n_file_size_low: u32,
                dw_reserved0: u32,
                dw_reserved1: u32,
                c_file_name: [u16; 260],
                c_alternate_file_name: [u16; 14],
            }

            #[link(name = "kernel32")]
            extern "system" {
                fn FindFirstFileW(
                    lp_file_name: *const u16,
                    lp_find_file_data: *mut Win32FindDataW,
                ) -> isize;
                fn FindClose(h_find_file: isize) -> i32;
            }

            const INVALID_HANDLE_VALUE: isize = -1;
            let mut find_data = std::mem::MaybeUninit::<Win32FindDataW>::zeroed();
            let handle = unsafe { FindFirstFileW(wide.as_ptr(), find_data.as_mut_ptr()) };
            if handle == INVALID_HANDLE_VALUE {
                // Fail closed if we cannot inspect a non-root reparse point's tag.
                return true;
            }
            let reparse_tag = unsafe {
                let data = find_data.assume_init();
                FindClose(handle);
                data.dw_reserved0
            };
            return is_blocked_windows_reparse_tag(reparse_tag);
        }
        false
    }
}

/// Validate a relative filesystem sub-path after NFC Unicode normalization.
/// Rejects null bytes, Bidi/RTLO chars, control chars, UNC/device prefixes, absolute paths,
/// double slashes, colons/ADS (`::$DATA`), `..`/`.` segments, trailing dots or spaces,
/// and Windows DOS reserved names (with or without extensions).
fn validate_relative_fs_input(user_input: &str) -> Result<Vec<String>> {
    let nfc: String = user_input.nfc().collect();
    if nfc.is_empty() {
        bail!("path cannot be empty");
    }
    if nfc.contains('\0') {
        bail!("path contains null byte");
    }
    if nfc.chars().any(|c| BIDI_CONTROL_CHARS.contains(&c)) {
        bail!("path contains forbidden bidirectional formatting characters");
    }
    if nfc.chars().any(|c| c.is_control()) {
        bail!("path contains forbidden control characters");
    }
    if nfc.contains(':') {
        bail!("path contains forbidden colon / Windows ADS stream separator");
    }

    let slash_norm = nfc.replace('\\', "/");
    if slash_norm.starts_with("//") {
        bail!("UNC or device paths are not permitted");
    }
    if slash_norm.starts_with('/') {
        bail!("absolute paths are not permitted");
    }
    if slash_norm.contains("//") {
        bail!("double slashes are not permitted in path");
    }

    const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];
    let mut segments = Vec::new();
    for segment in slash_norm.split('/') {
        if segment.is_empty() {
            bail!("empty path component is not permitted");
        }
        if segment == "." || segment == ".." {
            bail!("path traversal segment '{}' is not permitted", segment);
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            bail!("path component '{}' has forbidden trailing dot or space", segment);
        }
        if segment.chars().any(|c| FORBIDDEN_CHARS.contains(&c)) {
            bail!("path component '{}' contains forbidden characters", segment);
        }
        let stem = segment
            .split('.')
            .next()
            .unwrap_or(segment)
            .trim()
            .to_ascii_uppercase();
        if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
            bail!("reserved Windows device name '{}' is not permitted", segment);
        }
        segments.push(segment.to_string());
    }

    Ok(segments)
}

/// Join `base` with `user_input` and verify the result stays within `base`.
/// Returns an error on any path traversal, ADS, DOS reserved name, UNC path,
/// trailing dot/space, Bidi override, or symlink/reparse-point attempt.
pub fn safe_join(base: &Path, user_input: &str) -> Result<PathBuf> {
    let segments = validate_relative_fs_input(user_input)?;

    let canonical_base = strip_unc_prefix(
        base.canonicalize()
            .map_err(|e| anyhow::anyhow!("base path cannot be resolved: {e}"))?,
    );

    // Walk every component from `canonical_base` and reject any symlink or junction.
    let mut cur = canonical_base.clone();
    for seg in &segments {
        cur.push(seg);
        if is_symlink_or_junction(&cur) {
            bail!(
                "symlink/reparse-point escape detected at '{}'",
                cur.display()
            );
        }
    }

    // Canonicalize requires the path to exist on disk.
    let canonical = strip_unc_prefix(
        cur.canonicalize()
            .map_err(|e| anyhow::anyhow!("path does not exist or cannot be resolved: {e}"))?,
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
/// Normalizes with NFC and rejects null bytes, Bidi chars, UNC/device paths,
/// Windows ADS (`:`), trailing dots/spaces, DOS reserved names, double slashes,
/// `..` traversal, and live or dangling symlink/junction/reparse-point escapes (AUDIT-33).
pub fn safe_join_new(base: &Path, user_input: &str) -> Result<PathBuf> {
    let segments = validate_relative_fs_input(user_input)?;

    // The canonical base must exist (we only relax requirements for the child).
    let canonical_base = strip_unc_prefix(
        base.canonicalize()
            .map_err(|e| anyhow::anyhow!("base path cannot be resolved: {e}"))?,
    );

    // Walk every segment from `canonical_base` down to the leaf, checking `symlink_metadata`
    // so both live AND dangling symlinks/junctions are rejected before any file is created.
    let mut cur = canonical_base.clone();
    let mut deepest_existing = canonical_base.clone();
    for seg in &segments {
        cur.push(seg);
        if is_symlink_or_junction(&cur) {
            bail!(
                "symlink/reparse-point escape detected at '{}'",
                cur.display()
            );
        }
        if std::fs::symlink_metadata(&cur).is_ok() {
            deepest_existing = cur.clone();
        }
    }

    let normalized = normalize_path(&cur);
    if !normalized.starts_with(&canonical_base) {
        bail!(
            "path traversal attempt: '{}' is outside base '{}'",
            normalized.display(),
            canonical_base.display()
        );
    }

    let canonical_ancestor = strip_unc_prefix(
        deepest_existing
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

/// Maximum allowed Unicode character length for a sanitized virtual path.
pub const MAX_VIRTUAL_PATH_CHARS: usize = 256;

/// Maximum allowed directory nesting depth (number of `/` segments) for a virtual path.
pub const MAX_VIRTUAL_PATH_DEPTH: usize = 16;

/// Validate and sanitize a virtual workspace path/filename.
/// Ensures the path is strictly relative, normalized with forward slashes `/`,
/// bounded in total length and segment depth, and does not contain directory
/// traversal (`..`), null bytes, Windows drive prefixes, reserved device names,
/// bidirectional overrides, or invalid filename characters.
pub fn sanitize_virtual_path(raw: &str) -> Result<String> {
    // Early raw byte bound to avoid allocating/normalizing multi-MiB hostile inputs.
    if raw.len() > MAX_VIRTUAL_PATH_CHARS * 8 {
        bail!("virtual path exceeds maximum length of {MAX_VIRTUAL_PATH_CHARS} characters");
    }

    let nfc_raw: String = raw.nfc().collect();

    if nfc_raw.contains('\0') {
        bail!("path contains null byte");
    }

    if nfc_raw.chars().any(|c| BIDI_CONTROL_CHARS.contains(&c)) {
        bail!("path contains forbidden bidirectional/override formatting characters");
    }

    let trimmed = nfc_raw.trim();
    if trimmed.is_empty() {
        bail!("path cannot be empty");
    }

    // Reject Windows drive letters (e.g. "C:", "D:\")
    if trimmed.len() >= 2 && trimmed.chars().nth(1) == Some(':') {
        bail!("absolute drive paths not permitted");
    }

    // Convert Windows backslashes to standard forward slashes
    let normalized = trimmed.replace('\\', "/");

    // Reject UNC/device paths (`\\?\`, `\\.\`, `\\server\share`, `//server/share`) and double slashes
    if normalized.starts_with("//") {
        bail!("UNC or device paths not permitted");
    }
    if normalized.contains("//") {
        bail!("double slashes not permitted in virtual path");
    }

    let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();

    if parts.is_empty() {
        bail!("path contains no valid components");
    }
    if parts.len() > MAX_VIRTUAL_PATH_DEPTH {
        bail!("virtual path exceeds maximum depth of {MAX_VIRTUAL_PATH_DEPTH} segments");
    }

    const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];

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
        if WINDOWS_RESERVED_NAMES.contains(&base_name.as_str()) {
            bail!("reserved system filename '{seg}' not permitted");
        }
        clean_parts.push(seg);
    }

    let sanitized = clean_parts.join("/");
    if sanitized.chars().count() > MAX_VIRTUAL_PATH_CHARS {
        bail!("virtual path exceeds maximum length of {MAX_VIRTUAL_PATH_CHARS} characters");
    }

    Ok(sanitized)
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

    /// Return the current invalidation generation counter.
    pub fn generation(&self) -> u64 {
        self.inner.lock().map(|g| g.generation).unwrap_or(0)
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

    /// Record a freshly computed directory size only if no concurrent invalidation occurred
    /// since `expected_generation` was captured before the directory scan.
    pub fn update_if_current(&self, blob_dir: PathBuf, bytes: u64, expected_generation: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.bytes = bytes;
            guard.cached_dir = Some(blob_dir);
            if guard.generation == expected_generation {
                guard.dirty = false;
            }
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
                .is_none_or(|t| t.elapsed() >= guard.refresh_window);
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

/// Validate that a blob hash is strictly a 64-character canonical lowercase ASCII hexadecimal BLAKE3 digest.
/// Rejects uppercase A-F, path separators, traversal sequences, whitespace, and malformed strings.
pub fn is_valid_blob_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Open a trusted destination directory root once as a `cap_std::fs::Dir` handle
/// so subsequent subdirectory creation, file writes, and deletions are OS-confined
/// within that directory (blocking `..`, absolute paths, and symlink escapes).
pub fn open_contained_dir(root: &Path) -> Result<cap_std::fs::Dir> {
    std::fs::create_dir_all(root).map_err(|e| {
        anyhow::anyhow!("failed to ensure root directory '{}': {e}", root.display())
    })?;
    cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority()).map_err(|e| {
        anyhow::anyhow!("failed to open contained directory '{}': {e}", root.display())
    })
}

/// Validate a relative filesystem sub-path using all OS-specific rules (NFC, no null bytes,
/// no Bidi/RTLO, no ADS `:`, no `..`/`.`, no absolute/UNC prefixes, no trailing dots/spaces,
/// no Windows DOS reserved names) and return a strictly relative `PathBuf`.
pub fn validate_relative_fs_path(user_input: &str) -> Result<PathBuf> {
    let segments = validate_relative_fs_input(user_input)?;
    let mut rel = PathBuf::new();
    for seg in segments {
        rel.push(seg);
    }
    Ok(rel)
}

/// Create parent subdirectories (if any) and create/truncate a file strictly inside `root_dir`.
/// Combines OS-specific filename sanitization with `cap-std` OS-level folder containment.
pub fn create_contained_file(
    root_dir: &cap_std::fs::Dir,
    rel_path: &str,
) -> Result<(cap_std::fs::File, PathBuf)> {
    create_contained_file_inner(root_dir, rel_path, None)
}

/// Like `create_contained_file`, but applies `unix_mode` atomically at `open(O_CREAT, mode)`
/// time on Unix so private files never experience a default-umask permission window.
pub fn create_private_contained_file(
    root_dir: &cap_std::fs::Dir,
    rel_path: &str,
    #[cfg_attr(not(unix), allow(unused_variables))] unix_mode: u32,
) -> Result<(cap_std::fs::File, PathBuf)> {
    #[cfg(unix)]
    let mode = Some(unix_mode);
    #[cfg(not(unix))]
    let mode = None;
    create_contained_file_inner(root_dir, rel_path, mode)
}

fn create_contained_file_inner(
    root_dir: &cap_std::fs::Dir,
    rel_path: &str,
    unix_mode: Option<u32>,
) -> Result<(cap_std::fs::File, PathBuf)> {
    let rel = validate_relative_fs_path(rel_path)?;
    if let Some(parent) = rel.parent() {
        if !parent.as_os_str().is_empty() {
            root_dir.create_dir_all(parent).map_err(|e| {
                anyhow::anyhow!(
                    "failed to create subdirectory '{}': {e}",
                    parent.display()
                )
            })?;
        }
    }
    if let Ok(meta) = root_dir.symlink_metadata(&rel) {
        if meta.file_type().is_symlink() {
            bail!("symlink escape detected at '{}'", rel.display());
        }
    }
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use cap_std::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = unix_mode;
    let file = root_dir.open_with(&rel, &opts).map_err(|e| {
        anyhow::anyhow!("failed to create contained file '{}': {e}", rel.display())
    })?;
    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use cap_std::fs::PermissionsExt;
        file.set_permissions(cap_std::fs::Permissions::from_mode(mode))
            .map_err(|e| {
                anyhow::anyhow!(
                    "failed to tighten permissions on contained file '{}': {e}",
                    rel.display()
                )
            })?;
    }
    Ok((file, rel))
}

/// Write `bytes` to `rel_path` strictly inside `root_dir`.
pub fn write_contained_file(
    root_dir: &cap_std::fs::Dir,
    rel_path: &str,
    bytes: &[u8],
) -> Result<PathBuf> {
    use std::io::Write;
    let (mut file, rel) = create_contained_file(root_dir, rel_path)?;
    file.write_all(bytes).map_err(|e| {
        anyhow::anyhow!("failed to write contained file '{}': {e}", rel.display())
    })?;
    file.flush().map_err(|e| {
        anyhow::anyhow!("failed to flush contained file '{}': {e}", rel.display())
    })?;
    Ok(rel)
}

/// Remove `rel_path` strictly inside `root_dir`.
pub fn remove_contained_file(root_dir: &cap_std::fs::Dir, rel_path: &str) -> Result<()> {
    let rel = validate_relative_fs_path(rel_path)?;
    root_dir.remove_file(&rel).map_err(|e| {
        anyhow::anyhow!("failed to remove contained file '{}': {e}", rel.display())
    })
}

/// Remove physical blob files (.data, .obao4, .sizes4, .bitfield) from disk using a
/// capability-scoped `cap_std::fs::Dir` handle rooted at `blob_dir`.
pub fn delete_blob_files_from_disk(blob_dir: &Path, hash: &str) {
    let hash = hash.to_ascii_lowercase();
    if !is_valid_blob_hash(&hash) {
        tracing::warn!(hash = %hash, "Refusing to delete disk blob files for invalid hash");
        return;
    }
    let Ok(blob_cap) = cap_std::fs::Dir::open_ambient_dir(blob_dir, cap_std::ambient_authority())
    else {
        return;
    };
    let data_cap = blob_cap.open_dir("data").ok();
    let extensions = ["data", "obao4", "sizes4", "bitfield"];
    for ext in extensions {
        let file_name = format!("{hash}.{ext}");
        if let Some(ref d) = data_cap {
            let _ = d.remove_file(&file_name);
        }
        let _ = blob_cap.remove_file(&file_name);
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

    let Ok(blob_cap) = cap_std::fs::Dir::open_ambient_dir(blob_dir, cap_std::ambient_authority())
    else {
        return Ok(0);
    };

    // Scan data_dir through capability-scoped Dir handle
    if let Ok(data_cap) = blob_cap.open_dir("data") {
        if let Ok(entries) = data_cap.entries() {
            for entry in entries.flatten() {
                let file_name = entry.file_name();
                if let Some(name_str) = file_name.to_str() {
                    if let Some(hash_candidate) = name_str.split('.').next() {
                        if hash_candidate.len() == 64
                            && hash_candidate.chars().all(|c| c.is_ascii_hexdigit())
                            && !known_hashes.contains(hash_candidate)
                        {
                            if let Ok(meta) = entry.metadata() {
                                if meta.is_file() && data_cap.remove_file(&file_name).is_ok() {
                                    freed_bytes += meta.len();
                                    tracing::info!(
                                        hash = %hash_candidate,
                                        "Removed orphaned blob file from disk: {:?}",
                                        data_dir.join(&file_name)
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Also scan root blob_dir for legacy un-nested .data files through capability-scoped Dir handle
    if let Ok(entries) = blob_cap.entries() {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let file_name = entry.file_name();
                    if let Some(name_str) = file_name.to_str() {
                        if let Some(hash_candidate) = name_str.split('.').next() {
                            if hash_candidate.len() == 64
                                && hash_candidate.chars().all(|c| c.is_ascii_hexdigit())
                                && !known_hashes.contains(hash_candidate)
                                && blob_cap.remove_file(&file_name).is_ok()
                            {
                                freed_bytes += meta.len();
                            }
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

    #[test]
    fn track4_ads_dos_unc_double_slash_bidi_and_nfc_sanitization() {
        let dir = TempDir::new().unwrap();
        let existing = dir.path().join("notes.txt");
        std::fs::write(&existing, b"hello").unwrap();

        // Windows Alternate Data Streams (ADS) and colons
        for ads in ["notes.txt::$DATA", "sub/doc.pdf:Zone.Identifier", "a:b"] {
            assert!(safe_join(dir.path(), ads).is_err(), "safe_join must reject ADS: {ads}");
            assert!(safe_join_new(dir.path(), ads).is_err(), "safe_join_new must reject ADS: {ads}");
            assert!(sanitize_virtual_path(ads).is_err(), "sanitize_virtual_path must reject ADS: {ads}");
        }

        // Windows DOS reserved device names (with and without extensions)
        for dos in ["CON", "PRN", "AUX", "NUL", "COM1", "COM9.txt", "LPT1.pdf", "LPT9", "sub/CON .txt"] {
            assert!(safe_join(dir.path(), dos).is_err(), "safe_join must reject DOS name: {dos}");
            assert!(safe_join_new(dir.path(), dos).is_err(), "safe_join_new must reject DOS name: {dos}");
            assert!(sanitize_virtual_path(dos).is_err(), "sanitize_virtual_path must reject DOS name: {dos}");
        }

        // UNC / device paths and double slashes
        for unc in [
            r"\\?\C:\Windows\win.ini",
            r"\\.\PhysicalDrive0",
            r"\\attacker\share\payload.pdf",
            "//attacker/share/payload.pdf",
            r"\/attacker\share",
            "folder//file.txt",
            r"folder\\file.txt",
        ] {
            assert!(safe_join(dir.path(), unc).is_err(), "safe_join must reject UNC/double-slash: {unc}");
            assert!(safe_join_new(dir.path(), unc).is_err(), "safe_join_new must reject UNC/double-slash: {unc}");
            assert!(sanitize_virtual_path(unc).is_err(), "sanitize_virtual_path must reject UNC/double-slash: {unc}");
        }

        // Bidi/RTLO and trailing dots/spaces in safe_join / safe_join_new
        for bad in ["notes.txt.", "notes.txt ", "sub./ok.txt", "doc\u{202E}fdp.exe", "doc\u{2066}x.txt"] {
            assert!(safe_join(dir.path(), bad).is_err(), "safe_join must reject: {bad:?}");
            assert!(safe_join_new(dir.path(), bad).is_err(), "safe_join_new must reject: {bad:?}");
        }

        // Unicode NFC normalization (NFD "cafe\u{0301}.pdf" -> NFC "caf\u{00E9}.pdf")
        let nfd = "folder/cafe\u{0301}.pdf";
        let nfc = "folder/caf\u{00E9}.pdf";
        assert_eq!(sanitize_virtual_path(nfd).unwrap(), nfc);
        let joined = safe_join_new(dir.path(), nfd).unwrap();
        assert_eq!(joined.file_name().unwrap().to_string_lossy(), "caf\u{00E9}.pdf");
    }

    #[test]
    fn track4_dangling_and_live_symlink_escape_rejected() {
        let base_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let outside_existing = outside_dir.path().join("secret.txt");
        std::fs::write(&outside_existing, b"secret").unwrap();
        let outside_nonexistent = outside_dir.path().join("does_not_exist_yet.txt");

        let live_link = base_dir.path().join("live_link.txt");
        let dangling_link = base_dir.path().join("dangling_link.txt");

        #[cfg(unix)]
        let created_links = std::os::unix::fs::symlink(&outside_existing, &live_link).is_ok()
            && std::os::unix::fs::symlink(&outside_nonexistent, &dangling_link).is_ok();

        #[cfg(windows)]
        let created_links = std::os::windows::fs::symlink_file(&outside_existing, &live_link).is_ok()
            && std::os::windows::fs::symlink_file(&outside_nonexistent, &dangling_link).is_ok();

        if created_links {
            assert!(
                safe_join(base_dir.path(), "live_link.txt").is_err(),
                "safe_join must reject live symlink"
            );
            assert!(
                safe_join_new(base_dir.path(), "live_link.txt").is_err(),
                "safe_join_new must reject live symlink"
            );
            assert!(
                safe_join_new(base_dir.path(), "dangling_link.txt").is_err(),
                "safe_join_new must reject dangling symlink pointing outside base"
            );
        }
    }

    #[test]
    fn sanitize_virtual_path_enforces_depth_and_length_limits() {
        // Exactly MAX_VIRTUAL_PATH_DEPTH segments is allowed
        let exact_depth = (0..MAX_VIRTUAL_PATH_DEPTH)
            .map(|i| format!("d{i}"))
            .collect::<Vec<_>>()
            .join("/");
        assert_eq!(sanitize_virtual_path(&exact_depth).unwrap(), exact_depth);

        // Exceeding MAX_VIRTUAL_PATH_DEPTH segments is rejected
        let too_deep = (0..=MAX_VIRTUAL_PATH_DEPTH)
            .map(|i| format!("d{i}"))
            .collect::<Vec<_>>()
            .join("/");
        assert!(
            sanitize_virtual_path(&too_deep).is_err(),
            "path with {} segments must be rejected",
            MAX_VIRTUAL_PATH_DEPTH + 1
        );

        // Exactly MAX_VIRTUAL_PATH_CHARS characters is allowed
        let exact_len = "a".repeat(MAX_VIRTUAL_PATH_CHARS);
        assert_eq!(sanitize_virtual_path(&exact_len).unwrap(), exact_len);

        // Exceeding MAX_VIRTUAL_PATH_CHARS characters is rejected
        let too_long = "a".repeat(MAX_VIRTUAL_PATH_CHARS + 1);
        assert!(sanitize_virtual_path(&too_long).is_err());

        // Huge hostile payload is rejected
        let huge = "a/".repeat(20_000);
        assert!(sanitize_virtual_path(&huge).is_err());
    }

    #[test]
    fn is_valid_blob_hash_requires_canonical_lowercase_hex_and_disk_cleanup_normalizes() {
        let lower = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let upper = lower.to_ascii_uppercase();
        let mixed = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeF";

        assert!(is_valid_blob_hash(lower));
        assert!(!is_valid_blob_hash(&upper));
        assert!(!is_valid_blob_hash(mixed));
        assert!(!is_valid_blob_hash(&lower[..63]));
        assert!(!is_valid_blob_hash(&format!("{lower}0")));

        // Disk cleanup should normalize uppercase hash to delete canonical lowercase blob files.
        let dir = TempDir::new().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let data_file = data_dir.join(format!("{lower}.data"));
        let obao_file = dir.path().join(format!("{lower}.obao4"));
        std::fs::write(&data_file, b"payload").unwrap();
        std::fs::write(&obao_file, b"outboard").unwrap();

        delete_blob_files_from_disk(dir.path(), &upper);
        assert!(!data_file.exists(), "lowercase .data file should be removed");
        assert!(!obao_file.exists(), "lowercase .obao4 file should be removed");
    }

    #[test]
    fn windows_reparse_tag_classification_blocks_links_and_allows_benign_tags() {
        // Blocked: mount point / junction, NTFS symlink, WSL symlink
        assert!(is_blocked_windows_reparse_tag(0xA000_0003));
        assert!(is_blocked_windows_reparse_tag(0xA000_000C));
        assert!(is_blocked_windows_reparse_tag(0xA000_001D));

        // Allowed: OneDrive / Cloud Files placeholders, WCI, NTFS deduplication, ProjFS
        assert!(!is_blocked_windows_reparse_tag(0x9000_001A));
        assert!(!is_blocked_windows_reparse_tag(0x9000_101A));
        assert!(!is_blocked_windows_reparse_tag(0x8000_0018));
        assert!(!is_blocked_windows_reparse_tag(0x9000_1018));
        assert!(!is_blocked_windows_reparse_tag(0x8000_0013));
        assert!(!is_blocked_windows_reparse_tag(0x9000_001C));
    }

    #[test]
    fn cap_std_containment_rejects_traversal_absolute_os_hazards_and_allows_nested_writes() {
        let root_tmp = TempDir::new().unwrap();
        let outside_tmp = TempDir::new().unwrap();
        let root_dir = open_contained_dir(root_tmp.path()).unwrap();

        // Valid nested write and remove succeed through Dir handle.
        let rel = write_contained_file(&root_dir, "nested/sub/lecture.txt", b"hello").unwrap();
        assert_eq!(rel, PathBuf::from("nested/sub/lecture.txt"));
        assert_eq!(
            std::fs::read(root_tmp.path().join("nested/sub/lecture.txt")).unwrap(),
            b"hello"
        );
        remove_contained_file(&root_dir, "nested/sub/lecture.txt").unwrap();
        assert!(!root_tmp.path().join("nested/sub/lecture.txt").exists());

        // Traversal (`../`), absolute paths, and UNC paths rejected.
        let abs_outside = outside_tmp.path().join("pwn.txt").to_string_lossy().to_string();
        for bad in [
            "../escape.txt",
            "nested/../../escape.txt",
            "/etc/passwd",
            r"C:\Windows\win.ini",
            r"\\server\share\file.txt",
            abs_outside.as_str(),
        ] {
            assert!(
                write_contained_file(&root_dir, bad, b"bad").is_err(),
                "expected cap-std containment to reject: {bad}"
            );
            assert!(
                remove_contained_file(&root_dir, bad).is_err(),
                "expected cap-std remove to reject: {bad}"
            );
        }

        // OS-specific hazards remain enforced alongside cap-std.
        for hazard in [
            "CON",
            "NUL.txt",
            "file.txt::$DATA",
            "trailing.",
            "trailing ",
            "doc\u{202E}fdp.exe",
        ] {
            assert!(
                write_contained_file(&root_dir, hazard, b"bad").is_err(),
                "expected OS hazard to be rejected: {hazard:?}"
            );
        }
        assert!(!outside_tmp.path().join("pwn.txt").exists());
    }

    #[test]
    fn cap_std_containment_rejects_symlink_pointing_outside_root() {
        let root_tmp = TempDir::new().unwrap();
        let outside_tmp = TempDir::new().unwrap();
        let secret = outside_tmp.path().join("secret.txt");
        std::fs::write(&secret, b"original").unwrap();
        let link = root_tmp.path().join("escape_link.txt");
        let dir_link = root_tmp.path().join("escape_dir");

        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&secret, &link).is_ok()
            && std::os::unix::fs::symlink(outside_tmp.path(), &dir_link).is_ok();

        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&secret, &link).is_ok()
            && std::os::windows::fs::symlink_dir(outside_tmp.path(), &dir_link).is_ok();

        if created {
            let root_dir = open_contained_dir(root_tmp.path()).unwrap();
            // Both our wrapper AND raw cap_std::fs::Dir must block symlink escapes.
            assert!(write_contained_file(&root_dir, "escape_link.txt", b"overwrite").is_err());
            assert!(root_dir.create("escape_link.txt").is_err());
            assert!(write_contained_file(&root_dir, "escape_dir/pwn.txt", b"pwn").is_err());
            assert!(root_dir.create("escape_dir/pwn.txt").is_err());
            assert_eq!(std::fs::read(&secret).unwrap(), b"original");
            assert!(!outside_tmp.path().join("pwn.txt").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn create_private_contained_file_tightens_existing_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root_tmp = TempDir::new().unwrap();
        let existing = root_tmp.path().join("secret.bak");
        std::fs::write(&existing, b"old-data").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let root_dir = open_contained_dir(root_tmp.path()).unwrap();
        let (file, _) = create_private_contained_file(&root_dir, "secret.bak", 0o600).unwrap();
        drop(file);

        assert_eq!(
            std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o600,
            "truncating an existing file via create_private_contained_file must tighten mode to 0600"
        );
    }
}
