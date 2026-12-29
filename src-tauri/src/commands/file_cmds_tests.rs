use super::*;
use std::io::Write;
use std::time::Duration;

fn make_exif_jpeg() -> Vec<u8> {
    let mut jpeg = Vec::new();
    // SOI
    jpeg.extend_from_slice(&[0xFF, 0xD8]);
    // APP0 (JFIF) - kept
    jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x06, b'J', b'F', b'I', b'F']);
    // APP1 (EXIF) - stripped
    jpeg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x08, b'E', b'x', b'i', b'f', 0x00, 0x00]);
    // COM (Comment) - stripped
    jpeg.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x06, b'u', b's', b'e', b'r']);
    // SOS + dummy scan + EOI - kept
    jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, 0xAA, 0xBB, 0xFF, 0xD9]);
    jpeg
}

fn make_malformed_jpeg() -> Vec<u8> {
    // SOI followed by truncated APP1 segment length
    vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0xFF]
}

fn make_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            z.start_file(*name, opts).expect("start_file");
            z.write_all(data).expect("write_all");
        }
        z.finish().expect("finish zip");
    }
    buf.into_inner()
}

async fn seed_blob_with_disk_and_tag(
    state: &AppState,
    owner_node_id: Option<&str>,
    name: &str,
    bytes: &[u8],
    pinned: bool,
) -> (String, std::path::PathBuf) {
    let store = resolve_local_store(state).await.expect("local store");
    let tag_info = store
        .blobs()
        .add_bytes(bytes::Bytes::copy_from_slice(bytes))
        .await
        .expect("add_bytes");
    let hash = tag_info.hash.to_hex().to_string();
    let _ = store.tags().set(hash.as_bytes(), tag_info).await;

    let blob_data_dir = state.db.resolve_blob_dir().join("data");
    std::fs::create_dir_all(&blob_data_dir).expect("create blob data dir");
    let disk_file = blob_data_dir.join(format!("{hash}.data"));
    std::fs::write(&disk_file, bytes).expect("write cached disk blob");

    upsert_blob(
        &state.db,
        &hash,
        Some(name),
        bytes.len() as u64,
        pinned,
        owner_node_id,
    )
    .expect("upsert_blob");
    (hash, disk_file)
}

fn count_tombstones(state: &AppState, hash: &str) -> i64 {
    let conn = state.db.lock();
    conn.query_row(
        "SELECT COUNT(*) FROM deleted_blobs WHERE hash = ?1",
        rusqlite::params![hash],
        |r| r.get(0),
    )
    .expect("count tombstones")
}

// ---------------------------------------------------------------------------
// Moves & Folders
// ---------------------------------------------------------------------------

#[tokio::test]
async fn move_file_enforces_owner_fail_closed_and_renames_owned_blob() {
    let (state, _dir) = AppState::new_for_test().await;
    let (owner_id, _, _) = resolve_identity_context(&state).await.expect("identity");
    let foreign_owner = iroh::SecretKey::generate().public().to_string();

    let (owned_hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "notes/old.md",
        b"owned note content",
        false,
    )
    .await;
    let (foreign_hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&foreign_owner),
        "notes/foreign.md",
        b"foreign note content",
        false,
    )
    .await;
    let (null_owner_hash, _) = seed_blob_with_disk_and_tag(
        &state,
        None,
        "notes/orphan.md",
        b"legacy null-owner content",
        false,
    )
    .await;

    // Owner can move/rename their own file.
    move_file_impl(owned_hash.clone(), "archive/renamed.md".to_string(), &state)
        .await
        .expect("owner move must succeed");
    let updated = get_blob(&state.db, &owned_hash).unwrap().unwrap();
    assert_eq!(updated.name.as_deref(), Some("archive/renamed.md"));

    // Foreign-owned file must be rejected (fail-closed).
    let err = move_file_impl(foreign_hash.clone(), "hijacked.md".to_string(), &state)
        .await
        .unwrap_err();
    assert!(err.contains("Permission denied"), "unexpected err: {err}");
    assert_eq!(
        get_blob(&state.db, &foreign_hash).unwrap().unwrap().name.as_deref(),
        Some("notes/foreign.md")
    );

    // NULL-owned file must also be rejected (fail-closed).
    let err = move_file_impl(null_owner_hash.clone(), "claimed.md".to_string(), &state)
        .await
        .unwrap_err();
    assert!(err.contains("Permission denied"), "unexpected err: {err}");
    assert_eq!(
        get_blob(&state.db, &null_owner_hash).unwrap().unwrap().name.as_deref(),
        Some("notes/orphan.md")
    );

    // Missing file and invalid destination path fail cleanly.
    let missing_hash = iroh_blobs::Hash::new(b"does-not-exist").to_hex().to_string();
    let missing_err = move_file_impl(missing_hash, "valid.txt".to_string(), &state)
        .await
        .unwrap_err();
    assert!(missing_err.contains("not found"), "unexpected err: {missing_err}");

    let bad_path_err = move_file_impl(owned_hash, "../escape.txt".to_string(), &state)
        .await
        .unwrap_err();
    assert!(
        bad_path_err.contains("Invalid destination path"),
        "unexpected err: {bad_path_err}"
    );
}

#[tokio::test]
async fn batch_move_files_moves_only_owned_creates_folder_and_supports_root() {
    let (state, _dir) = AppState::new_for_test().await;
    let (owner_id, _, _) = resolve_identity_context(&state).await.expect("identity");
    let foreign_owner = iroh::SecretKey::generate().public().to_string();

    let (owned_a, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "inbox/a.txt",
        b"file a",
        false,
    )
    .await;
    let (owned_b, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "b.txt",
        b"file b",
        false,
    )
    .await;
    let (foreign_hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&foreign_owner),
        "inbox/foreign.txt",
        b"foreign",
        false,
    )
    .await;
    let (null_owner_hash, _) = seed_blob_with_disk_and_tag(
        &state,
        None,
        "inbox/null_owner.txt",
        b"null owner",
        false,
    )
    .await;

    let moved = batch_move_files_impl(
        vec![
            owned_a.clone(),
            owned_b.clone(),
            foreign_hash.clone(),
            null_owner_hash.clone(),
        ],
        "/courses/math/".to_string(),
        &state,
    )
    .await
    .expect("batch_move_files_impl should succeed");

    assert_eq!(moved, vec![owned_a.clone(), owned_b.clone()]);
    assert_eq!(
        get_blob(&state.db, &owned_a).unwrap().unwrap().name.as_deref(),
        Some("courses/math/a.txt")
    );
    assert_eq!(
        get_blob(&state.db, &owned_b).unwrap().unwrap().name.as_deref(),
        Some("courses/math/b.txt")
    );
    // Foreign and NULL-owned files remain untouched.
    assert_eq!(
        get_blob(&state.db, &foreign_hash).unwrap().unwrap().name.as_deref(),
        Some("inbox/foreign.txt")
    );
    assert_eq!(
        get_blob(&state.db, &null_owner_hash).unwrap().unwrap().name.as_deref(),
        Some("inbox/null_owner.txt")
    );
    // Target folder was auto-created.
    let folders = list_folders_impl(&state).await.expect("list_folders");
    assert!(folders.contains(&"courses/math".to_string()), "folders: {folders:?}");

    // Moving back to root ("") strips the folder prefix.
    let moved_root = batch_move_files_impl(vec![owned_a.clone()], "".to_string(), &state)
        .await
        .expect("move to root");
    assert_eq!(moved_root, vec![owned_a.clone()]);
    assert_eq!(
        get_blob(&state.db, &owned_a).unwrap().unwrap().name.as_deref(),
        Some("a.txt")
    );
}

#[tokio::test]
async fn create_list_and_delete_folder_cover_non_recursive_and_recursive_tombstones() {
    let (state, _dir) = AppState::new_for_test().await;
    let (owner_id, _, _) = resolve_identity_context(&state).await.expect("identity");
    let foreign_owner = iroh::SecretKey::generate().public().to_string();

    // Missing path parameter fails cleanly.
    let missing_err = create_folder_impl(None, None, &state).await.unwrap_err();
    assert!(missing_err.contains("Missing folder path"), "got: {missing_err}");
    let del_missing_err = delete_folder_impl(None, None, Some(false), &state)
        .await
        .unwrap_err();
    assert!(del_missing_err.contains("Missing folder path"), "got: {del_missing_err}");

    // Create via folder_path and via virtual_path fallback.
    create_folder_impl(Some("semester1/physics".to_string()), None, &state)
        .await
        .expect("create folder_path");
    create_folder_impl(None, Some("semester1/chemistry".to_string()), &state)
        .await
        .expect("create virtual_path");

    let folders = list_folders_impl(&state).await.expect("list_folders");
    assert!(folders.contains(&"semester1/physics".to_string()));
    assert!(folders.contains(&"semester1/chemistry".to_string()));

    // Non-recursive delete refuses a non-empty folder (leaving both folder and file intact),
    // and succeeds on an empty folder.
    let (chem_hash, chem_disk) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "semester1/chemistry/lab1.pdf",
        b"%PDF-1.7 chem lab",
        false,
    )
    .await;
    let non_empty_err = delete_folder_impl(
        Some("semester1/chemistry".to_string()),
        None,
        Some(false),
        &state,
    )
    .await
    .unwrap_err();
    assert!(!non_empty_err.is_empty());
    let folders_after_reject = list_folders_impl(&state).await.expect("list_folders");
    assert!(folders_after_reject.contains(&"semester1/chemistry".to_string()));
    assert!(get_blob(&state.db, &chem_hash).unwrap().is_some());
    assert!(chem_disk.exists());
    assert_eq!(count_tombstones(&state, &chem_hash), 0);

    create_folder_impl(Some("semester1/empty_dir".to_string()), None, &state)
        .await
        .expect("create empty_dir");
    delete_folder_impl(
        Some("semester1/empty_dir".to_string()),
        None,
        Some(false),
        &state,
    )
    .await
    .expect("non-recursive delete_folder should succeed on empty folder");
    let folders_after_nonrec = list_folders_impl(&state).await.expect("list_folders");
    assert!(!folders_after_nonrec.contains(&"semester1/empty_dir".to_string()));

    // Recursive delete removes owned files, writes signed tombstones, and cleans orphaned disk blobs.
    let (phys_hash, phys_disk) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "semester1/physics/notes.md",
        b"# Physics lecture 1",
        false,
    )
    .await;
    delete_folder_impl(
        Some("semester1/physics".to_string()),
        None,
        Some(true),
        &state,
    )
    .await
    .expect("recursive delete_folder");
    let folders_after_rec = list_folders_impl(&state).await.expect("list_folders");
    assert!(!folders_after_rec.contains(&"semester1/physics".to_string()));
    assert!(get_blob(&state.db, &phys_hash).unwrap().is_none());
    assert!(!phys_disk.exists(), "orphaned disk blob should be cleaned up");
    assert_eq!(count_tombstones(&state, &phys_hash), 1);

    // Recursive delete refuses when folder contains a foreign-owned file.
    create_folder_impl(Some("shared_dir".to_string()), None, &state)
        .await
        .expect("create shared_dir");
    let (foreign_hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&foreign_owner),
        "shared_dir/other.txt",
        b"foreign peer file",
        false,
    )
    .await;
    let err = delete_folder_impl(Some("shared_dir".to_string()), None, Some(true), &state)
        .await
        .unwrap_err();
    assert!(
        err.contains("Delete folder") || err.contains("other peers"),
        "unexpected err: {err}"
    );
    assert!(get_blob(&state.db, &foreign_hash).unwrap().is_some());
    assert_eq!(count_tombstones(&state, &foreign_hash), 0);
}

// ---------------------------------------------------------------------------
// Sole-Seed Eviction
// ---------------------------------------------------------------------------

#[tokio::test]
async fn evict_local_file_rejects_sole_seed_and_evicts_when_remote_seed_exists() {
    let (state, _dir) = AppState::new_for_test().await;
    let (owner_id, _, _) = resolve_identity_context(&state).await.expect("identity");
    let store = resolve_local_store(&state).await.expect("store");

    let (hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "lectures/slides.pdf",
        b"sole seed slide deck",
        false,
    )
    .await;
    assert!(store.tags().get(hash.as_bytes()).await.unwrap().is_some());

    // With remote_seeds == 0, eviction MUST fail closed and keep the local tag intact.
    let err = evict_local_file_impl(hash.clone(), &state).await.unwrap_err();
    assert!(
        err.contains("ONLY active seed"),
        "expected sole-seed guard error, got: {err}"
    );
    assert!(
        store.tags().get(hash.as_bytes()).await.unwrap().is_some(),
        "local tag must remain when sole-seed guard rejects eviction"
    );

    // Once another peer seeds the blob, eviction succeeds and removes the local tag.
    let remote_peer = iroh::SecretKey::generate().public().to_string();
    crate::storage::blob_tracker::record_peer_seed(&state.db, &hash, &remote_peer)
        .expect("record remote peer seed");

    evict_local_file_impl(hash.clone(), &state)
        .await
        .expect("eviction should succeed when remote seed exists");
    assert!(
        store.tags().get(hash.as_bytes()).await.unwrap().is_none(),
        "local tag must be deleted after eviction"
    );
}

// ---------------------------------------------------------------------------
// Disk Reconciliation (list_files_impl)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_files_heals_valid_disk_blob_purges_corrupt_and_resets_ghost_record() {
    let (state, _dir) = AppState::new_for_test().await;
    let (owner_id, _, _) = resolve_identity_context(&state).await.expect("identity");
    let store = resolve_local_store(&state).await.expect("store");
    let data_dir = state.db.resolve_blob_dir().join("data");
    std::fs::create_dir_all(&data_dir).expect("create blob data dir");

    // 1. Valid disk file not yet in FsStore -> should be detected as cached, marked local,
    //    and auto-healed into FsStore after BLAKE3 verification.
    let heal_bytes = b"valid disk blob waiting to be healed into FsStore";
    let heal_hash_parsed = iroh_blobs::Hash::new(heal_bytes);
    let heal_hash = heal_hash_parsed.to_hex().to_string();
    let heal_disk_file = data_dir.join(format!("{heal_hash}.data"));
    std::fs::write(&heal_disk_file, heal_bytes).expect("write valid disk blob");
    upsert_blob(
        &state.db,
        &heal_hash,
        Some("reconcile/heal.txt"),
        heal_bytes.len() as u64,
        false,
        Some(&owner_id),
    )
    .unwrap();
    assert!(!is_blob_cached(&store, &heal_hash_parsed).await);

    // 2. Corrupted disk file failing BLAKE3 check -> should be asynchronously purged from disk
    //    and never added to FsStore.
    let corrupt_expected_hash_parsed = iroh_blobs::Hash::new(b"original uncorrupted content");
    let corrupt_hash = corrupt_expected_hash_parsed.to_hex().to_string();
    let corrupt_disk_file = data_dir.join(format!("{corrupt_hash}.data"));
    std::fs::write(&corrupt_disk_file, b"CORRUPTED_BYTES_MISMATCH")
        .expect("write corrupt disk blob");
    upsert_blob(
        &state.db,
        &corrupt_hash,
        Some("reconcile/corrupt.txt"),
        28,
        false,
        Some(&owner_id),
    )
    .unwrap();

    // 3. Ghost SQLite record (written_at > 0, missing from both FsStore and disk) ->
    //    should be reconciled back to remote status (is_cached = false, written_at = 0).
    let ghost_hash = iroh_blobs::Hash::new(b"ghost-blob-missing-everywhere")
        .to_hex()
        .to_string();
    upsert_blob(
        &state.db,
        &ghost_hash,
        Some("reconcile/ghost.txt"),
        29,
        false,
        Some(&owner_id),
    )
    .unwrap();
    crate::storage::blob_tracker::mark_blob_local(&state.db, &ghost_hash)
        .expect("mark ghost local");
    assert!(
        get_blob(&state.db, &ghost_hash)
            .unwrap()
            .unwrap()
            .written_at
            .unwrap_or(0)
            > 0
    );

    let files = list_files_impl(&state).await.expect("list_files_impl");

    let heal_rec = files
        .iter()
        .find(|b| b.hash == heal_hash)
        .expect("heal record present");
    assert!(heal_rec.is_cached, "valid disk blob should report is_cached");
    assert!(
        heal_rec.written_at.unwrap_or(0) > 0,
        "healed blob should be marked local"
    );

    let ghost_rec = files
        .iter()
        .find(|b| b.hash == ghost_hash)
        .expect("ghost record present");
    assert!(!ghost_rec.is_cached, "ghost record must not be cached");
    assert_eq!(
        ghost_rec.written_at,
        Some(0),
        "ghost record must be reset to written_at = 0"
    );
    assert_eq!(
        get_blob(&state.db, &ghost_hash).unwrap().unwrap().written_at,
        Some(0),
        "SQLite ghost record must be persisted as remote (written_at = 0)"
    );

    // Poll until the spawned async BLAKE3 heal and corrupt-purge tasks complete.
    let mut healed = false;
    let mut purged = false;
    for _ in 0..150 {
        healed = is_blob_cached(&store, &heal_hash_parsed).await;
        purged = !corrupt_disk_file.exists();
        if healed && purged {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(healed, "valid disk blob was not auto-healed into FsStore");
    assert!(purged, "corrupted disk blob was not purged from disk");
    assert!(
        !is_blob_cached(&store, &corrupt_expected_hash_parsed).await,
        "corrupted disk blob must never be indexed into FsStore"
    );
}

// ---------------------------------------------------------------------------
// Uploads & ZIP Imports
// ---------------------------------------------------------------------------

#[tokio::test]
async fn upload_file_bytes_strips_exif_rejects_malformed_image_and_invalid_name() {
    let (state, _dir) = AppState::new_for_test().await;
    let store = resolve_local_store(&state).await.expect("store");

    // 1. Valid JPEG with EXIF & COM metadata is stripped before storage.
    let raw_jpeg = make_exif_jpeg();
    let hash = upload_file_bytes_impl(None, "photos/board.jpg".to_string(), raw_jpeg.clone(), &state)
        .await
        .expect("upload valid JPEG should succeed");

    let parsed: iroh_blobs::Hash = hash.parse().expect("valid hash");
    let stored = store.blobs().get_bytes(parsed).await.expect("read stored blob");
    assert!(stored.len() < raw_jpeg.len(), "EXIF/COM bytes must be stripped");
    assert!(stored.windows(4).any(|w| w == b"JFIF"));
    assert!(!stored.windows(4).any(|w| w == b"Exif"));
    assert!(!stored.windows(4).any(|w| w == b"user"));

    let rec = get_blob(&state.db, &hash).unwrap().expect("blob persisted");
    assert_eq!(rec.name.as_deref(), Some("photos/board.jpg"));
    assert_eq!(rec.size_bytes, stored.len() as u64);

    // 2. Malformed JPEG fails closed before storing.
    let malformed = make_malformed_jpeg();
    let err = upload_file_bytes_impl(None, "photos/broken.jpg".to_string(), malformed, &state)
        .await
        .unwrap_err();
    assert!(!err.is_empty(), "malformed image must be rejected");

    // 3. Path traversal filename is rejected.
    let bad_name_err = upload_file_bytes_impl(
        None,
        "../outside.txt".to_string(),
        b"hello".to_vec(),
        &state,
    )
    .await
    .unwrap_err();
    assert!(
        bad_name_err.contains("Invalid filename"),
        "unexpected err: {bad_name_err}"
    );
}

#[tokio::test]
async fn upload_file_path_enforces_approval_strips_exif_and_rejects_malformed_or_dir() {
    let (state, dir) = AppState::new_for_test().await;
    let store = resolve_local_store(&state).await.expect("store");

    // Write a JPEG renamed to .bin to verify magic-byte EXIF stripping.
    let raw_jpeg = make_exif_jpeg();
    let img_path = dir.path().join("renamed_photo.bin");
    std::fs::write(&img_path, &raw_jpeg).expect("write jpeg");
    let img_path_str = img_path.to_string_lossy().to_string();

    // 1. Unapproved path must be rejected.
    let unapproved_err = upload_file_path_impl(None, img_path_str.clone(), None, &state)
        .await
        .unwrap_err();
    assert!(
        unapproved_err.contains("native file picker"),
        "unexpected err: {unapproved_err}"
    );

    // 2. Wrong ApprovalPurpose (ReadImportZip only) must also be rejected.
    state.approve_path_for(crate::ApprovalPurpose::ReadImportZip, &img_path_str);
    let wrong_purpose_err = upload_file_path_impl(None, img_path_str.clone(), None, &state)
        .await
        .unwrap_err();
    assert!(
        wrong_purpose_err.contains("native file picker"),
        "unexpected err: {wrong_purpose_err}"
    );

    // 3. Approved with ReadUploadFile succeeds, strips EXIF, consumes single-use approval,
    //    and revokes any paired ReadImportZip approval.
    state.approve_path_for(crate::ApprovalPurpose::ReadUploadFile, &img_path_str);
    let hash = upload_file_path_impl(
        None,
        img_path_str.clone(),
        Some("uploads/board.bin".to_string()),
        &state,
    )
    .await
    .expect("approved upload_file_path should succeed");

    let parsed: iroh_blobs::Hash = hash.parse().expect("valid hash");
    let stored = store.blobs().get_bytes(parsed).await.expect("read stored blob");
    assert!(!stored.windows(4).any(|w| w == b"Exif"));
    assert!(!stored.windows(4).any(|w| w == b"user"));
    assert!(stored.windows(4).any(|w| w == b"JFIF"));

    // Single-use approval is consumed and paired ReadImportZip was revoked.
    assert!(
        !state.consume_approved_path_for(crate::ApprovalPurpose::ReadUploadFile, &img_path_str)
    );
    assert!(
        !state.consume_approved_path_for(crate::ApprovalPurpose::ReadImportZip, &img_path_str)
    );

    // 4. Malformed JPEG on disk fails closed.
    let bad_img_path = dir.path().join("corrupt.jpg");
    std::fs::write(&bad_img_path, make_malformed_jpeg()).expect("write malformed jpeg");
    let bad_img_str = bad_img_path.to_string_lossy().to_string();
    state.approve_path_for(crate::ApprovalPurpose::ReadUploadFile, &bad_img_str);
    let malformed_err = upload_file_path_impl(None, bad_img_str, None, &state)
        .await
        .unwrap_err();
    assert!(!malformed_err.is_empty());

    // 5. Directory path is rejected as not a regular file.
    let subdir = dir.path().join("a_directory");
    std::fs::create_dir_all(&subdir).expect("create subdir");
    let subdir_str = subdir.to_string_lossy().to_string();
    state.approve_path_for(crate::ApprovalPurpose::ReadUploadFile, &subdir_str);
    let dir_err = upload_file_path_impl(None, subdir_str, None, &state)
        .await
        .unwrap_err();
    assert!(
        dir_err.contains("not a regular file"),
        "unexpected err: {dir_err}"
    );
}

#[tokio::test]
async fn import_zip_bytes_imports_into_target_folder_and_rejects_corrupt_zip() {
    let (state, _dir) = AppState::new_for_test().await;

    let zip_bytes = make_zip_bytes(&[
        ("week1/intro.txt", b"welcome to week 1"),
        ("week1/photo.jpg", &make_exif_jpeg()),
    ]);

    let summary = import_zip_bytes_impl(
        None,
        zip_bytes,
        Some("cs101".to_string()),
        &state,
    )
    .await
    .expect("import_zip_bytes_impl should succeed");

    assert_eq!(summary.files_imported, 2);
    assert!(summary.errors.is_empty(), "unexpected errors: {:?}", summary.errors);

    let files = list_files_impl(&state).await.expect("list_files");
    let names: Vec<&str> = files.iter().filter_map(|b| b.name.as_deref()).collect();
    assert!(names.contains(&"cs101/week1/intro.txt"), "names: {names:?}");
    assert!(names.contains(&"cs101/week1/photo.jpg"), "names: {names:?}");

    // Invalid ZIP bytes return a clean error.
    let err = import_zip_bytes_impl(None, b"not-a-zip-archive".to_vec(), None, &state)
        .await
        .unwrap_err();
    assert!(err.contains("invalid zip archive"), "unexpected err: {err}");
}

#[tokio::test]
async fn import_zip_file_enforces_approval_and_imports_archive_from_disk() {
    let (state, dir) = AppState::new_for_test().await;

    let zip_bytes = make_zip_bytes(&[("slides/lec1.txt", b"lecture 1 notes")]);
    let zip_path = dir.path().join("course_pack.zip");
    std::fs::write(&zip_path, &zip_bytes).expect("write zip");
    let zip_path_str = zip_path.to_string_lossy().to_string();

    // 1. Unapproved path must be rejected.
    let err = import_zip_file_impl(None, zip_path_str.clone(), None, &state)
        .await
        .unwrap_err();
    assert!(err.contains("native file picker"), "unexpected err: {err}");

    // 2. Wrong ApprovalPurpose (ReadUploadFile only) must be rejected.
    state.approve_path_for(crate::ApprovalPurpose::ReadUploadFile, &zip_path_str);
    let err = import_zip_file_impl(None, zip_path_str.clone(), None, &state)
        .await
        .unwrap_err();
    assert!(err.contains("native file picker"), "unexpected err: {err}");

    // 3. Approved with ReadImportZip succeeds, consumes single-use approval,
    //    and revokes paired ReadUploadFile approval.
    state.approve_path_for(crate::ApprovalPurpose::ReadImportZip, &zip_path_str);
    let summary = import_zip_file_impl(
        None,
        zip_path_str.clone(),
        Some("imported".to_string()),
        &state,
    )
    .await
    .expect("approved import_zip_file_impl should succeed");

    assert_eq!(summary.files_imported, 1);
    assert!(summary.errors.is_empty(), "unexpected errors: {:?}", summary.errors);
    assert!(
        !state.consume_approved_path_for(crate::ApprovalPurpose::ReadImportZip, &zip_path_str)
    );
    assert!(
        !state.consume_approved_path_for(crate::ApprovalPurpose::ReadUploadFile, &zip_path_str)
    );

    let files = list_files_impl(&state).await.expect("list_files");
    assert!(files
        .iter()
        .any(|b| b.name.as_deref() == Some("imported/slides/lec1.txt")));
}

#[tokio::test]
async fn import_zip_archive_internal_rejects_zip_slip_and_skips_malformed_images() {
    let (state, _dir) = AppState::new_for_test().await;
    let store = resolve_local_store(&state).await.expect("store");

    let raw_jpeg = make_exif_jpeg();
    let malformed_jpeg = make_malformed_jpeg();

    let zip_bytes = make_zip_bytes(&[
        ("../escape_parent.txt", b"zip slip payload"),
        ("sub/../../escape_nested.txt", b"nested zip slip payload"),
        ("images/corrupt.jpg", &malformed_jpeg),
        ("images/valid.jpg", &raw_jpeg),
        ("docs/clean.txt", b"benign document"),
    ]);

    let archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).expect("open zip");
    let summary = import_zip_archive_internal(archive, "security_test.zip", None, &state, None)
        .await
        .expect("import_zip_archive_internal should complete");

    // Only the benign text file and valid JPEG should be imported.
    assert_eq!(summary.files_imported, 2, "errors: {:?}", summary.errors);
    assert!(
        summary
            .errors
            .iter()
            .filter(|e| e.contains("Zip Slip"))
            .count()
            == 2,
        "expected 2 Zip Slip rejections in errors: {:?}",
        summary.errors
    );
    assert!(
        summary
            .errors
            .iter()
            .any(|e| e.contains("Skipped 'images/corrupt.jpg'")),
        "expected malformed image skip error in errors: {:?}",
        summary.errors
    );

    let files = list_files_impl(&state).await.expect("list_files");
    let names: Vec<&str> = files.iter().filter_map(|b| b.name.as_deref()).collect();
    assert!(names.contains(&"docs/clean.txt"));
    assert!(names.contains(&"images/valid.jpg"));
    assert!(!names.iter().any(|n| n.contains("escape")));
    assert!(!names.contains(&"images/corrupt.jpg"));

    // Valid JPEG imported from ZIP must also have EXIF stripped.
    let valid_jpg = files
        .iter()
        .find(|b| b.name.as_deref() == Some("images/valid.jpg"))
        .expect("valid.jpg record");
    let parsed: iroh_blobs::Hash = valid_jpg.hash.parse().unwrap();
    let stored = store.blobs().get_bytes(parsed).await.unwrap();
    assert!(!stored.windows(4).any(|w| w == b"Exif"));
    assert!(!stored.windows(4).any(|w| w == b"user"));
}

// ---------------------------------------------------------------------------
// Pins, Blocklist, Community Voting, Stars, Quarantine, Rating & Reporting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pin_and_unpin_file_persist_state() {
    let (state, _dir) = AppState::new_for_test().await;
    let (owner_id, _, _) = resolve_identity_context(&state).await.expect("identity");
    let (hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "pin_target.txt",
        b"pin me",
        false,
    )
    .await;

    assert!(!get_blob(&state.db, &hash).unwrap().unwrap().is_pinned);

    pin_file_impl(hash.clone(), &state).await.expect("pin_file_impl");
    assert!(get_blob(&state.db, &hash).unwrap().unwrap().is_pinned);

    unpin_file_impl(hash.clone(), &state).await.expect("unpin_file_impl");
    assert!(!get_blob(&state.db, &hash).unwrap().unwrap().is_pinned);
}

#[tokio::test]
async fn block_unblock_and_list_blocked_files_delete_tag_and_persist_reason() {
    let (state, _dir) = AppState::new_for_test().await;
    let (owner_id, _, _) = resolve_identity_context(&state).await.expect("identity");
    let store = resolve_local_store(&state).await.expect("store");

    let (hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "spam.bin",
        b"unwanted content",
        false,
    )
    .await;
    assert!(store.tags().get(hash.as_bytes()).await.unwrap().is_some());

    block_file_impl(
        hash.to_ascii_uppercase(),
        Some("Spam attachment".to_string()),
        &state,
    )
    .await
    .expect("block_file_impl");

    // Local store tag must be deleted and hash must appear in detailed blocked list.
    assert!(
        store.tags().get(hash.as_bytes()).await.unwrap().is_none(),
        "blocked blob tag must be deleted"
    );
    let blocked = list_blocked_files_detailed_impl(&state)
        .await
        .expect("list_blocked_files_detailed_impl");
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].hash, hash);
    assert_eq!(blocked[0].reason.as_deref(), Some("Spam attachment"));

    // Unblocking removes the entry from the blocklist.
    unblock_file_impl(hash.clone(), &state)
        .await
        .expect("unblock_file_impl");
    let blocked_after = list_blocked_files_detailed_impl(&state)
        .await
        .expect("list_blocked_files_detailed_impl after unblock");
    assert!(blocked_after.is_empty());
}

#[tokio::test]
async fn community_vote_delete_and_keep_cast_and_retract_counts() {
    let (state, _dir) = AppState::new_for_test().await;
    let foreign_owner = iroh::SecretKey::generate().public().to_string();

    // Voting on a non-existent file fails cleanly.
    let missing_hash = iroh_blobs::Hash::new(b"no-such-file").to_hex().to_string();
    assert!(vote_delete_file_impl(missing_hash.clone(), &state).await.is_err());
    assert!(vote_keep_file_impl(missing_hash, &state).await.is_err());

    let (hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&foreign_owner),
        "community/doc.txt",
        b"community shared file",
        false,
    )
    .await;

    // Delete vote cast & retract.
    let del_count = vote_delete_file_impl(hash.clone(), &state)
        .await
        .expect("vote_delete_file_impl");
    assert_eq!(del_count, 1);
    assert_eq!(get_blob(&state.db, &hash).unwrap().unwrap().delete_votes.len(), 1);

    let del_after_retract = unvote_delete_file_impl(hash.clone(), &state)
        .await
        .expect("unvote_delete_file_impl");
    assert_eq!(del_after_retract, 0);
    assert_eq!(get_blob(&state.db, &hash).unwrap().unwrap().delete_votes.len(), 0);

    // Keep vote cast & retract.
    let keep_count = vote_keep_file_impl(hash.clone(), &state)
        .await
        .expect("vote_keep_file_impl");
    assert_eq!(keep_count, 1);
    assert_eq!(get_blob(&state.db, &hash).unwrap().unwrap().keep_votes.len(), 1);

    let keep_after_retract = unvote_keep_file_impl(hash.clone(), &state)
        .await
        .expect("unvote_keep_file_impl");
    assert_eq!(keep_after_retract, 0);
    assert_eq!(get_blob(&state.db, &hash).unwrap().unwrap().keep_votes.len(), 0);
}

#[tokio::test]
async fn toggle_star_and_get_quarantine_info_reflect_persisted_state() {
    let (state, _dir) = AppState::new_for_test().await;
    let (owner_id, _, _) = resolve_identity_context(&state).await.expect("identity");
    let (hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&owner_id),
        "bookmarks/guide.md",
        b"study guide",
        false,
    )
    .await;

    // Star toggle: false -> true -> false.
    assert!(toggle_star_impl(hash.clone(), &state).await.expect("star on"));
    assert!(get_blob(&state.db, &hash).unwrap().unwrap().is_starred);
    assert!(!toggle_star_impl(hash.clone(), &state).await.expect("star off"));
    assert!(!get_blob(&state.db, &hash).unwrap().unwrap().is_starred);

    // Default quarantine info for a clean file.
    let info = get_quarantine_info_impl(hash.clone(), &state)
        .await
        .expect("get_quarantine_info_impl");
    assert!(!info.is_quarantined);
    assert_eq!(info.report_count, 0);
    assert!(info.reasons.is_empty());
}

#[tokio::test]
async fn rate_file_and_report_dangerous_require_engine_and_persist_with_test_engine() {
    let (state, _dir) = AppState::new_for_test().await;
    let store = resolve_local_store(&state).await.expect("store");
    let foreign_owner = iroh::SecretKey::generate().public().to_string();
    let (hash, _) = seed_blob_with_disk_and_tag(
        &state,
        Some(&foreign_owner),
        "shared/worksheet.pdf",
        b"%PDF-1.7 worksheet",
        false,
    )
    .await;

    // Without an active IrohEngine, both commands fail cleanly.
    let rate_err = rate_file_impl(hash.clone(), 1, &state).await.unwrap_err();
    assert!(rate_err.contains("Iroh engine not started"), "got: {rate_err}");
    let report_err = report_dangerous_impl(hash.clone(), Some("malware".to_string()), &state)
        .await
        .unwrap_err();
    assert!(report_err.contains("Iroh engine not started"), "got: {report_err}");

    // Start test engine and attach to AppState.
    let engine = IrohEngine::start_for_test(&state.data_dir, state.db.clone(), store)
        .await
        .expect("start test engine");
    *state.engine.write().await = Some(engine);

    // 1. rate_file_impl persists upvote (+1), downvote (-1), neutral (0) clear, and rejects out-of-range.
    rate_file_impl(hash.clone(), 1, &state)
        .await
        .expect("upvote should succeed");
    let rec = get_blob(&state.db, &hash).unwrap().unwrap();
    assert_eq!(rec.upvotes, 1);
    assert_eq!(rec.downvotes, 0);

    rate_file_impl(hash.clone(), -1, &state)
        .await
        .expect("downvote should replace upvote");
    let rec = get_blob(&state.db, &hash).unwrap().unwrap();
    assert_eq!(rec.upvotes, 0);
    assert_eq!(rec.downvotes, 1);

    rate_file_impl(hash.clone(), 0, &state)
        .await
        .expect("neutral rating should clear vote");
    let rec = get_blob(&state.db, &hash).unwrap().unwrap();
    assert_eq!(rec.upvotes, 0);
    assert_eq!(rec.downvotes, 0);

    assert!(rate_file_impl(hash.clone(), 2, &state).await.is_err());

    // 2. report_dangerous_impl persists report and reason visible via get_quarantine_info_impl.
    let status = report_dangerous_impl(
        hash.clone(),
        Some("Suspicious macro payload".to_string()),
        &state,
    )
    .await
    .expect("report_dangerous_impl should succeed");
    assert!(!status.is_quarantined);
    assert_eq!(status.report_count, 1);

    let info = get_quarantine_info_impl(hash.clone(), &state)
        .await
        .expect("get_quarantine_info_impl after report");
    assert!(!info.is_quarantined);
    assert_eq!(info.report_count, 1);
    assert_eq!(info.reasons, vec!["Suspicious macro payload".to_string()]);
}

#[tokio::test]
async fn raw_binary_upload_file_bytes_matches_blake3_hash_and_validates_headers() {
    let (state, dir) = AppState::new_for_test().await;

    // 1. Valid raw binary request with UTF-8 percent-encoded filename (spaces, slash, Unicode, '+').
    let payload_bytes = b"Study notes for CS101 + Calculus".to_vec();
    let mut headers = tauri::http::HeaderMap::new();
    headers.insert(
        "x-file-name",
        tauri::http::HeaderValue::from_static("CS101%2FR%C3%A9sum%C3%A9%20%2B%20Notes.txt"),
    );
    let body = tauri::ipc::InvokeBody::Raw(payload_bytes.clone());

    let (decoded_name, extracted_bytes) =
        extract_upload_file_bytes_request(&headers, &body).expect("valid raw binary request");
    assert_eq!(decoded_name, "CS101/Résumé + Notes.txt");
    assert_eq!(extracted_bytes, payload_bytes);

    let hash_from_bytes = upload_file_bytes_impl(None, decoded_name.clone(), extracted_bytes, &state)
        .await
        .expect("upload_file_bytes_impl should succeed");

    // Verify BLAKE3 hash matches both direct blake3::hash and disk-streamed upload_file_path_impl.
    let expected_blake3 = blake3::hash(&payload_bytes).to_hex().to_string();
    assert_eq!(hash_from_bytes, expected_blake3);

    let rec = get_blob(&state.db, &hash_from_bytes)
        .unwrap()
        .expect("blob metadata persisted");
    assert_eq!(rec.name.as_deref(), Some("CS101/Résumé + Notes.txt"));
    assert_eq!(rec.size_bytes, payload_bytes.len() as u64);

    // Compare against upload_file_path_impl on identical file bytes via native drop approval.
    let disk_path = dir.path().join("Résumé + Notes.txt");
    std::fs::write(&disk_path, &payload_bytes).expect("write disk file");
    let drop_payload = crate::process_dropped_paths(&state, std::slice::from_ref(&disk_path));
    assert_eq!(drop_payload.files.len(), 1);
    assert!(drop_payload.rejected.is_empty());

    let hash_from_path = upload_file_path_impl(
        None,
        drop_payload.files[0].path.clone(),
        Some(decoded_name),
        &state,
    )
    .await
    .expect("upload_file_path_impl with dropped path should succeed");
    assert_eq!(hash_from_path, hash_from_bytes);

    // Single-use approval must be consumed after upload_file_path_impl.
    let replay_err = upload_file_path_impl(None, drop_payload.files[0].path.clone(), None, &state)
        .await
        .unwrap_err();
    assert!(
        replay_err.contains("Security restriction"),
        "reused dropped path must fail AUDIT-09 check: {replay_err}"
    );

    // 2. Missing x-file-name header is rejected.
    let empty_headers = tauri::http::HeaderMap::new();
    let missing_err = extract_upload_file_bytes_request(&empty_headers, &body).unwrap_err();
    assert!(
        missing_err.contains("x-file-name"),
        "unexpected err: {missing_err}"
    );

    // 3. JSON body (non-raw) is rejected.
    let json_body = tauri::ipc::InvokeBody::Json(serde_json::json!({ "data": [1, 2, 3] }));
    let json_err = extract_upload_file_bytes_request(&headers, &json_body).unwrap_err();
    assert!(
        json_err.contains("raw binary"),
        "unexpected err: {json_err}"
    );
}

#[tokio::test]
async fn raw_binary_import_zip_bytes_and_native_drop_import_zip_file_match_hashes_and_enforce_allowlist() {
    let (state, dir) = AppState::new_for_test().await;

    let note_bytes = b"Lecture 2 quantum notes".to_vec();
    let zip_bytes = make_zip_bytes(&[("week2/notes.txt", &note_bytes)]);
    let expected_hash = blake3::hash(&note_bytes).to_hex().to_string();

    // 1. Raw binary import_zip_bytes with UTF-8 percent-encoded target folder header.
    let mut headers = tauri::http::HeaderMap::new();
    headers.insert(
        "x-target-folder",
        tauri::http::HeaderValue::from_static("Physics%20101%2FModule%20%C3%9C"),
    );
    let body = tauri::ipc::InvokeBody::Raw(zip_bytes.clone());
    let (extracted_bytes, target_folder) =
        extract_import_zip_bytes_request(&headers, &body).expect("valid raw zip request");
    assert_eq!(target_folder.as_deref(), Some("Physics 101/Module Ü"));
    assert_eq!(extracted_bytes, zip_bytes);

    let summary_bytes = import_zip_bytes_impl(None, extracted_bytes, target_folder, &state)
        .await
        .expect("import_zip_bytes_impl should succeed");
    assert_eq!(summary_bytes.files_imported, 1);
    assert!(summary_bytes.errors.is_empty());

    let rec = get_blob(&state.db, &expected_hash)
        .unwrap()
        .expect("imported file persisted with expected BLAKE3 hash");
    assert_eq!(
        rec.name.as_deref(),
        Some("Physics 101/Module Ü/week2/notes.txt")
    );
    assert_eq!(rec.size_bytes, note_bytes.len() as u64);

    // 2. Absent x-target-folder header yields None, and JSON body is rejected.
    let empty_headers = tauri::http::HeaderMap::new();
    let (_, no_folder) =
        extract_import_zip_bytes_request(&empty_headers, &body).expect("optional header");
    assert_eq!(no_folder, None);
    let json_body = tauri::ipc::InvokeBody::Json(serde_json::json!({ "data": [80, 75] }));
    let json_err = extract_import_zip_bytes_request(&empty_headers, &json_body).unwrap_err();
    assert!(json_err.contains("raw binary"), "unexpected err: {json_err}");

    // 3. Native-dropped ZIP path succeeds via import_zip_file_impl and revokes paired ReadUploadFile.
    let zip_path = dir.path().join("physics.zip");
    std::fs::write(&zip_path, &zip_bytes).expect("write zip to disk");
    let drop_payload = crate::process_dropped_paths(&state, std::slice::from_ref(&zip_path));
    assert_eq!(drop_payload.files.len(), 1);
    let dropped_zip_path = drop_payload.files[0].path.clone();

    let summary_disk = import_zip_file_impl(None, dropped_zip_path.clone(), None, &state)
        .await
        .expect("import_zip_file_impl with dropped zip should succeed");
    assert_eq!(summary_disk.files_imported, 1);
    assert!(summary_disk.errors.is_empty());

    // Paired ReadUploadFile approval must be revoked after import_zip_file_impl consumes the path.
    let upload_err = upload_file_path_impl(None, dropped_zip_path, None, &state)
        .await
        .unwrap_err();
    assert!(
        upload_err.contains("Security restriction"),
        "paired approval must be revoked: {upload_err}"
    );
}

#[test]
fn extract_raw_ipc_body_bounded_rejects_oversized_payload_before_cloning() {
    let raw_vec = vec![0xAB; 17];
    let raw_ptr = raw_vec.as_ptr();
    let body = tauri::ipc::InvokeBody::Raw(raw_vec);
    let err = extract_raw_ipc_body_bounded(&body, 16, "upload_file_bytes").unwrap_err();
    assert!(
        err.contains("exceeds") && err.contains("upload_file_bytes"),
        "unexpected error: {err}"
    );

    let ok = extract_raw_ipc_body_bounded(&body, 17, "upload_file_bytes")
        .expect("payload at exact limit should succeed");
    assert_eq!(ok.len(), 17);
    assert_eq!(
        ok.as_ptr(),
        raw_ptr,
        "extract_raw_ipc_body_bounded must return a zero-copy borrow of the raw IPC buffer"
    );
}

#[tokio::test]
async fn stage_raw_upload_slice_spools_non_images_to_tempfile_without_heap_duplication() {
    let payload = vec![0x42u8; 512 * 1024 + 17];
    let staged = stage_raw_upload_slice(&payload)
        .await
        .expect("non-image payload should stage to tempfile");
    match staged {
        StagedRawUpload::TempFile { file, size_bytes } => {
            assert_eq!(size_bytes, payload.len() as u64);
            let on_disk = std::fs::read(file.path()).expect("read staged tempfile");
            assert_eq!(on_disk, payload);
        }
        StagedRawUpload::StrippedImage(_) => {
            panic!("non-image payload must spool to TempFile, not in-memory StrippedImage");
        }
    }
}

