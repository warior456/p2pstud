// src-tauri/src/commands/mod.rs
pub mod backup_cmds;
pub mod diagnostic_cmds;
pub mod file_cmds;
pub mod peer_cmds;
pub mod storage_cmds;

/// Sanitize internal backend errors before returning them over Tauri IPC to the WebView.
///
/// Logs the full error detail via `tracing::warn!` for local diagnostics while returning a
/// safe, generic message to JavaScript so OS paths, usernames, and SQLite schemas are never
/// disclosed across the host/WebView boundary.
pub(crate) fn sanitize_ipc_error(context: &str, err: impl std::fmt::Display) -> String {
    tracing::warn!(context = context, error = %err, "IPC command failed");
    format!("{context} failed. Check application logs for details.")
}

#[cfg(test)]
mod tests {
    use super::sanitize_ipc_error;

    #[test]
    fn sanitize_ipc_error_strips_paths_usernames_and_sql_details() {
        let sensitive = "SQLite error: no such column in table local_blobs at C:\\Users\\alice\\AppData\\Roaming\\p2pstud\\p2pstud.db";
        let sanitized = sanitize_ipc_error("Load workspace settings", sensitive);
        assert_eq!(
            sanitized,
            "Load workspace settings failed. Check application logs for details."
        );
        assert!(!sanitized.contains("alice"));
        assert!(!sanitized.contains("AppData"));
        assert!(!sanitized.contains("local_blobs"));
        assert!(!sanitized.contains("SQLite"));
    }
}
