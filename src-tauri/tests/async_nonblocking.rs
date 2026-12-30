use std::io::Write;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use p2pstud_lib::commands::file_cmds::import_zip_archive_internal;
use p2pstud_lib::commands::storage_cmds::{get_storage_stats_inner, optimize_database_inner};
use p2pstud_lib::p2p::bandwidth::BandwidthTracker;
use p2pstud_lib::p2p::engine::IrohEngine;
use p2pstud_lib::storage::blob_tracker::{record_peer_seed, upsert_blob};
use p2pstud_lib::storage::db::Database;
use p2pstud_lib::storage::eviction::run_eviction_pass_with_cache;
use p2pstud_lib::storage::path_utils::{calculate_dir_size, DiskSizeCache};
use p2pstud_lib::AppState;
use tempfile::TempDir;
use tokio::sync::RwLock;

/// Runs `work` concurrently with a 1 ms Tokio timer ping task on a single-threaded
/// runtime and returns `(work_elapsed, ping_p95_stall, ping_max_stall, ping_samples)`.
///
/// Any synchronous blocking I/O or heavy CPU work executed directly on the Tokio
/// worker thread will starve the timer task and show up immediately as a large stall.
async fn measure_ping_stalls<F, Fut>(work: F) -> (Duration, Duration, Duration, usize)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let done = Arc::new(AtomicBool::new(false));
    let done_ping = done.clone();
    let ping_handle = tokio::spawn(async move {
        let mut stalls = Vec::new();
        while !done_ping.load(Ordering::Relaxed) {
            let expected = Duration::from_millis(1);
            let start = Instant::now();
            tokio::time::sleep(expected).await;
            let elapsed = start.elapsed();
            stalls.push(elapsed.saturating_sub(expected));
        }
        stalls
    });

    // Yield so the ping task registers its first timer before work starts.
    tokio::task::yield_now().await;
    let work_start = Instant::now();
    work().await;
    let work_elapsed = work_start.elapsed();
    done.store(true, Ordering::Relaxed);

    let mut stalls = ping_handle.await.unwrap();
    stalls.sort();
    let count = stalls.len();
    let p95 = if stalls.is_empty() {
        Duration::ZERO
    } else {
        stalls[((stalls.len() as f64 * 0.95) as usize).min(stalls.len() - 1)]
    };
    let max = stalls.last().copied().unwrap_or(Duration::ZERO);
    (work_elapsed, p95, max, count)
}

fn make_test_state(
    data_dir: &std::path::Path,
    db: Arc<Database>,
    store: Option<iroh_blobs::store::fs::FsStore>,
    disk_size_cache: Arc<DiskSizeCache>,
) -> AppState {
    AppState::new(
        Arc::new(RwLock::new(None)),
        Arc::new(RwLock::new(store)),
        db,
        Arc::new(BandwidthTracker::new()),
        data_dir.to_path_buf(),
        disk_size_cache,
    )
}

#[tokio::test(flavor = "current_thread")]
async fn disk_size_cache_serves_o1_and_refreshes_on_dirty_or_window() {
    let dir = TempDir::new().unwrap();
    let blob_dir = dir.path().join("blobs");
    std::fs::create_dir_all(&blob_dir).unwrap();
    std::fs::write(blob_dir.join("a.data"), vec![0u8; 4096]).unwrap();

    let cache = Arc::new(DiskSizeCache::with_refresh_window(Duration::from_millis(80)));
    assert!(cache.is_dirty());

    // Initial explicit refresh (startup path)
    let initial = cache.refresh_now(blob_dir.clone()).await;
    assert_eq!(initial, 4096);
    assert!(!cache.is_dirty());
    assert_eq!(cache.get_cached(), 4096);

    // Mutate file on disk without marking dirty — O(1) cached read returns old value within window
    std::fs::write(blob_dir.join("b.data"), vec![0u8; 2048]).unwrap();
    assert_eq!(cache.get_or_trigger_refresh(blob_dir.clone()), 4096);

    // Mark dirty -> get_or_trigger_refresh returns immediately and refreshes asynchronously
    cache.mark_dirty();
    assert!(cache.is_dirty());
    let _ = cache.get_or_trigger_refresh(blob_dir.clone());
    let deadline = Instant::now() + Duration::from_secs(2);
    while (cache.get_cached() != 6144 || cache.is_dirty()) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(cache.get_cached(), 6144);
    assert!(!cache.is_dirty());

    // Mutate again and wait for refresh window to expire
    std::fs::write(blob_dir.join("c.data"), vec![0u8; 1024]).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = cache.get_or_trigger_refresh(blob_dir.clone());
    let deadline = Instant::now() + Duration::from_secs(2);
    while cache.get_cached() != 7168 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(cache.get_cached(), 7168);
}

#[tokio::test(flavor = "current_thread")]
async fn get_storage_stats_is_nonblocking_with_5000_files_and_preserves_db_max() {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
    let blob_dir = db.resolve_blob_dir();
    let data_dir = blob_dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    for i in 0..5000 {
        let p = data_dir.join(format!("{:064x}.data", i));
        std::fs::write(&p, b"0123456789abcdef").unwrap();
    }
    let expected_disk_bytes = calculate_dir_size(&blob_dir);
    assert_eq!(expected_disk_bytes, 5000 * 16);

    let cache = Arc::new(DiskSizeCache::new());
    let state = make_test_state(dir.path(), db.clone(), None, cache.clone());

    // Warm cache on startup
    cache.refresh_now(blob_dir.clone()).await;

    // Poll get_storage_stats_inner 50 times alongside a 1 ms ping task on a single-threaded runtime
    let mut op_latencies = Vec::new();
    let (_, ping_p95, ping_max, _) = measure_ping_stalls(|| async {
        for _ in 0..50 {
            let t0 = Instant::now();
            let stats = get_storage_stats_inner(&state).await.unwrap();
            op_latencies.push(t0.elapsed());
            assert_eq!(stats.used_bytes, expected_disk_bytes);
            tokio::task::yield_now().await;
        }
    })
    .await;

    op_latencies.sort();
    let op_p95 = op_latencies[((op_latencies.len() as f64 * 0.95) as usize).min(op_latencies.len() - 1)];
    println!(
        "POST-FIX [5000-file get_storage_stats_inner]: op_p95={:.3}ms, ping_p95={:.3}ms, ping_max={:.3}ms",
        op_p95.as_secs_f64() * 1000.0,
        ping_p95.as_secs_f64() * 1000.0,
        ping_max.as_secs_f64() * 1000.0
    );
    assert!(
        op_p95 < Duration::from_millis(15),
        "get_storage_stats_inner should be O(1) (<15ms), got {:?}",
        op_p95
    );
    assert!(
        ping_p95 < Duration::from_millis(25),
        "concurrent async ping stalled during get_storage_stats_inner: p95={:?}",
        ping_p95
    );

    // Verify dirty cache still returns immediately without blocking the async worker
    cache.mark_dirty();
    let (dirty_call_elapsed, dirty_ping_p95, _, _) = measure_ping_stalls(|| async {
        let stats = get_storage_stats_inner(&state).await.unwrap();
        assert_eq!(stats.used_bytes, expected_disk_bytes);
        // Let background spawn_blocking refresh complete while ping keeps ticking
        tokio::time::sleep(Duration::from_millis(40)).await;
    })
    .await;
    assert!(
        dirty_ping_p95 < Duration::from_millis(25),
        "background refresh from dirty get_storage_stats_inner blocked async worker: p95={:?} (elapsed={:?})",
        dirty_ping_p95,
        dirty_call_elapsed
    );

    // Verify `used_bytes = disk_bytes.max(db_bytes)` guardrail when db_bytes > disk_bytes
    upsert_blob(
        &db,
        &format!("{:064x}", 99999),
        Some("large_db_entry.bin"),
        expected_disk_bytes + 50_000,
        false,
        None,
    )
    .unwrap();
    let stats_after = get_storage_stats_inner(&state).await.unwrap();
    assert_eq!(stats_after.used_bytes, expected_disk_bytes + 50_000);
}

#[tokio::test(flavor = "current_thread")]
async fn optimize_database_is_nonblocking_on_single_thread_runtime() {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
    for i in 0..1000 {
        let h = format!("{:064x}", i);
        upsert_blob(&db, &h, Some(&format!("file_{i}.txt")), 1024, false, None).unwrap();
    }

    let db_clone = db.clone();
    let mut final_size = 0u64;
    let (elapsed, ping_p95, ping_max, _) = measure_ping_stalls(|| async {
        final_size = optimize_database_inner(db_clone).await.unwrap();
    })
    .await;

    println!(
        "POST-FIX [optimize_database_inner]: elapsed={:.3}ms, ping_p95={:.3}ms, ping_max={:.3}ms, db_size={}",
        elapsed.as_secs_f64() * 1000.0,
        ping_p95.as_secs_f64() * 1000.0,
        ping_max.as_secs_f64() * 1000.0,
        final_size
    );
    assert!(final_size > 0);
    assert!(
        ping_p95 < Duration::from_millis(25),
        "optimize_database_inner blocked single-threaded Tokio runtime: p95={:?}",
        ping_p95
    );
}

#[tokio::test(flavor = "current_thread")]
async fn run_eviction_pass_is_nonblocking_and_updates_disk_cache() {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
    let blob_dir = db.resolve_blob_dir();
    let data_dir = blob_dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    // Create 5,000 orphan-like / disk files plus one tracked blob so cleanup_orphaned_disk_blobs runs
    let tracked_hash = format!("{:064x}", 1);
    upsert_blob(&db, &tracked_hash, Some("tracked.bin"), 16, true, None).unwrap();
    record_peer_seed(&db, &tracked_hash, "remote_peer_1").unwrap();
    std::fs::write(data_dir.join(format!("{tracked_hash}.data")), b"0123456789abcdef").unwrap();

    for i in 2..5002 {
        let p = data_dir.join(format!("{:064x}.data", i));
        std::fs::write(&p, b"0123456789abcdef").unwrap();
    }

    // Set a low quota so disk_bytes > high_mark triggers orphan cleanup inside run_eviction_pass_with_cache
    db.set_setting("cache_limit_bytes", "1000").unwrap();
    db.set_setting("full_mirror", "false").unwrap();

    let store = IrohEngine::load_store(&blob_dir).await.unwrap();
    let engine = IrohEngine::start(dir.path(), db.clone(), store).await.unwrap();
    let cache = Arc::new(DiskSizeCache::new());

    let (elapsed, ping_p95, ping_max, _) = measure_ping_stalls(|| async {
        let _ = run_eviction_pass_with_cache(&db, &engine, Some(&cache))
            .await
            .unwrap();
    })
    .await;

    println!(
        "POST-FIX [5000-file run_eviction_pass_with_cache]: elapsed={:.3}ms, ping_p95={:.3}ms, ping_max={:.3}ms, cached_bytes={}",
        elapsed.as_secs_f64() * 1000.0,
        ping_p95.as_secs_f64() * 1000.0,
        ping_max.as_secs_f64() * 1000.0,
        cache.get_cached()
    );
    assert!(
        ping_p95 < Duration::from_millis(25),
        "run_eviction_pass_with_cache blocked single-threaded Tokio runtime: p95={:?}",
        ping_p95
    );
    // After eviction + orphan cleanup, cache must be freshly updated and clean
    assert!(!cache.is_dirty());
    // Tracked blob must still exist on disk
    assert!(data_dir.join(format!("{tracked_hash}.data")).exists());
}

#[tokio::test(flavor = "current_thread")]
async fn import_zip_archive_internal_is_nonblocking_with_50mb_zip_and_strips_metadata() {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("p2pstud.db")).unwrap());
    let blob_dir = db.resolve_blob_dir();
    let store = IrohEngine::load_store(&blob_dir).await.unwrap();
    let cache = Arc::new(DiskSizeCache::new());
    cache.refresh_now(blob_dir.clone()).await;
    assert!(!cache.is_dirty());

    let state = make_test_state(dir.path(), db.clone(), Some(store.clone()), cache.clone());

    // Build a 50 MB uncompressed ZIP (50 x 1 MB entries + 1 JPEG with EXIF APP1 segment)
    let mut zip_buf = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut state_rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let payload: Vec<u8> = (0..1_048_576)
            .map(|_| {
                state_rng ^= state_rng << 13;
                state_rng ^= state_rng >> 7;
                state_rng ^= state_rng << 17;
                (state_rng & 0xff) as u8
            })
            .collect();
        for i in 0..50 {
            zw.start_file(format!("batch/file_{i:02}.bin"), opts)
                .unwrap();
            zw.write_all(&payload).unwrap();
        }
        // Minimal valid JPEG with EXIF APP1 segment (should be stripped by AUDIT-17)
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]); // SOI
        jpeg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x0C]); // APP1 len=12
        jpeg.extend_from_slice(b"Exif\0\0GPS!"); // 10 bytes payload
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x00, 0x00]); // SOS
        jpeg.extend_from_slice(&[0x11, 0x22, 0x33]); // scan data
        jpeg.extend_from_slice(&[0xFF, 0xD9]); // EOI
        zw.start_file("batch/photo.jpg", opts).unwrap();
        zw.write_all(&jpeg).unwrap();
        zw.finish().unwrap();
    }

    let archive = zip::ZipArchive::new(std::io::Cursor::new(zip_buf)).unwrap();
    let mut summary_out = None;
    let (elapsed, ping_p95, ping_max, _) = measure_ping_stalls(|| async {
        let summary = import_zip_archive_internal(archive, "big.zip", None, &state, None)
            .await
            .unwrap();
        summary_out = Some(summary);
    })
    .await;

    let summary = summary_out.unwrap();
    println!(
        "POST-FIX [50MB import_zip_archive_internal]: elapsed={:.3}ms, ping_p95={:.3}ms, ping_max={:.3}ms, files={}",
        elapsed.as_secs_f64() * 1000.0,
        ping_p95.as_secs_f64() * 1000.0,
        ping_max.as_secs_f64() * 1000.0,
        summary.files_imported
    );
    assert_eq!(summary.files_imported, 51, "errors: {:?}", summary.errors);
    assert!(summary.errors.is_empty(), "unexpected errors: {:?}", summary.errors);
    assert!(
        cache.is_dirty(),
        "disk_size_cache must be marked dirty after ZIP import"
    );
    assert!(
        ping_p95 < Duration::from_millis(25),
        "import_zip_archive_internal blocked single-threaded Tokio runtime: p95={:?}",
        ping_p95
    );

    // Verify AUDIT-17: EXIF metadata was stripped from batch/photo.jpg before storing
    let blobs = p2pstud_lib::storage::blob_tracker::list_all_blobs(&db).unwrap();
    let photo = blobs
        .iter()
        .find(|b| b.name.as_deref() == Some("batch/photo.jpg"))
        .expect("photo.jpg must be in DB");
    let hash: iroh_blobs::Hash = photo.hash.parse().unwrap();
    let stored_bytes = store.blobs().get_bytes(hash).await.unwrap();
    assert!(
        !stored_bytes.windows(4).any(|w| w == b"Exif"),
        "EXIF metadata must be stripped from imported JPEG"
    );
}
