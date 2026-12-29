// src-tauri/tests/integration.rs
// End-to-end offline loopback P2P integration tests transferring blobs, syncing catalogs,
// and verifying GuardedBlobsProtocol guards between two local Iroh nodes (RelayMode::Disabled).

#[cfg(feature = "integration")]
mod integration {
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    use bytes::Bytes;
    use iroh::address_lookup::MemoryLookup;
    use iroh::endpoint::{presets, ConnectionError, PortmapperConfig};
    use iroh::protocol::Router;
    use iroh::{Endpoint, SecretKey};
    use iroh_blobs::store::fs::FsStore as BlobStore;
    use iroh_blobs::BlobsProtocol;
    use p2pstud_lib::p2p::engine::{
        prewarm_enabled_workspace_keys, GuardedBlobsProtocol, IrohEngine,
    };
    use p2pstud_lib::p2p::sync::{
        check_peer_blob_rate_limit, clear_active_peers, ensure_private_swarm_auth,
        get_active_peer_ids, get_sync_alpn, is_authenticated_swarm_peer_for_swarm,
        record_authenticated_swarm_peer_for_gen, register_active_peer_for_gen,
        sync_catalog_with_peer, CatalogSyncHandler,
    };
    use p2pstud_lib::storage::db::Database;
    use tempfile::TempDir;
    use tokio::sync::Mutex;
    use tokio::time::timeout;

    const IO_TIMEOUT: Duration = Duration::from_secs(10);

    /// Serialize tests that touch process-wide P2P statics (`ACTIVE_SWARM_PEERS`,
    /// `authenticated_swarm_peers`, `peer_sync_rate_limiter`) to prevent parallel flakiness.
    fn serial_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    async fn bind_loopback_endpoint(
        secret: SecretKey,
        memory_lookup: Option<MemoryLookup>,
    ) -> anyhow::Result<Endpoint> {
        let mut builder = Endpoint::builder(presets::N0)
            .secret_key(secret)
            .relay_mode(iroh::RelayMode::Disabled)
            .portmapper_config(PortmapperConfig::Disabled);
        if let Some(lookup) = memory_lookup {
            builder = builder.address_lookup(lookup);
        }
        Ok(builder.bind().await?)
    }

    fn open_trusted_db(dir: &TempDir, filename: &str) -> anyhow::Result<Arc<Database>> {
        let db = Arc::new(Database::open(&dir.path().join(filename))?);
        // Ensure sanitize_endpoint_addr preserves local loopback addresses on headless CI runners.
        db.set_setting("network_profile_override", "trusted")?;
        Ok(db)
    }

    async fn assert_application_close_code(
        conn: iroh::endpoint::Connection,
        expected_code: u64,
        expected_reason: &[u8],
    ) {
        let err = timeout(IO_TIMEOUT, conn.closed())
            .await
            .expect("timed out waiting for server to close rejected connection");
        match err {
            ConnectionError::ApplicationClosed(close) => {
                assert_eq!(
                    close.error_code.into_inner(),
                    expected_code,
                    "unexpected QUIC application close code (reason: {:?})",
                    String::from_utf8_lossy(&close.reason)
                );
                assert_eq!(
                    close.reason.as_ref(),
                    expected_reason,
                    "unexpected QUIC application close reason"
                );
            }
            other => panic!(
                "expected ConnectionError::ApplicationClosed({expected_code}), got {other:?}"
            ),
        }
    }

    #[tokio::test]
    async fn two_nodes_transfer_blob() -> anyhow::Result<()> {
        let _guard = serial_lock().lock().await;
        clear_active_peers();

        // Setup Provider (Node A)
        let dir_a = TempDir::new()?;
        let store_a_dir = dir_a.path().join("blobs");
        std::fs::create_dir_all(&store_a_dir)?;
        let store_a = BlobStore::load(&store_a_dir).await?;

        let endpoint_a = bind_loopback_endpoint(SecretKey::generate(), None).await?;
        let blobs_a = Arc::new(BlobsProtocol::new(&store_a, None));
        let router_a = Router::builder(endpoint_a.clone())
            .accept(iroh_blobs::ALPN, (*blobs_a).clone());
        let _node_a = router_a.spawn();

        // Add a test blob to Node A
        let test_payload =
            b"Campus Workspace P2P Blob Exchange Integrity Verification Test Payload 2026";
        let outcome = store_a
            .blobs()
            .add_bytes(Bytes::from_static(test_payload))
            .await?;
        let hash = outcome.hash;

        let node_a_addr = endpoint_a.addr();

        // Setup Consumer (Node B)
        let dir_b = TempDir::new()?;
        let store_b_dir = dir_b.path().join("blobs");
        std::fs::create_dir_all(&store_b_dir)?;
        let store_b = BlobStore::load(&store_b_dir).await?;

        let endpoint_b = bind_loopback_endpoint(SecretKey::generate(), None).await?;
        let blobs_b = Arc::new(BlobsProtocol::new(&store_b, None));
        let router_b = Router::builder(endpoint_b.clone())
            .accept(iroh_blobs::ALPN, (*blobs_b).clone());
        let _node_b = router_b.spawn();

        // Verify Node B does not have the blob initially
        let initial_status = store_b.blobs().status(hash).await?;
        assert!(
            !matches!(
                initial_status,
                iroh_blobs::api::blobs::BlobStatus::Complete { .. }
            ),
            "Node B should not have blob before transfer"
        );

        // Connect Node B to Node A
        let _conn = timeout(IO_TIMEOUT, endpoint_b.connect(node_a_addr, iroh_blobs::ALPN)).await??;

        // Request download from Node A to Node B
        let downloader = store_b.downloader(&endpoint_b);
        timeout(IO_TIMEOUT, downloader.download(hash, vec![endpoint_a.id()])).await??;

        // Verify Node B now has the complete blob
        let final_status = store_b.blobs().status(hash).await?;
        assert!(
            matches!(
                final_status,
                iroh_blobs::api::blobs::BlobStatus::Complete { .. }
            ),
            "Node B must have blob after transfer"
        );

        let read_bytes = store_b.blobs().get_bytes(hash).await?;
        assert_eq!(&read_bytes[..], test_payload);

        clear_active_peers();
        Ok(())
    }

    #[tokio::test]
    async fn two_nodes_catalog_sync_and_version_exchange() -> anyhow::Result<()> {
        let _guard = serial_lock().lock().await;
        clear_active_peers();

        let dir_a = TempDir::new()?;
        let db_a = open_trusted_db(&dir_a, "db_a.db")?;
        let store_a = BlobStore::load(&dir_a.path().join("blobs")).await?;
        let endpoint_a = bind_loopback_endpoint(SecretKey::generate(), None).await?;

        let dir_b = TempDir::new()?;
        let db_b = open_trusted_db(&dir_b, "db_b.db")?;
        let store_b = BlobStore::load(&dir_b.path().join("blobs")).await?;
        let endpoint_b = bind_loopback_endpoint(SecretKey::generate(), None).await?;

        let sync_alpn = get_sync_alpn(&db_a);

        // Setup sync handler on Node A
        let handler_a = Arc::new(CatalogSyncHandler::new(
            db_a.clone(),
            Some(store_a.clone()),
            endpoint_a.id().to_string(),
        ));
        let blobs_a = Arc::new(BlobsProtocol::new(&store_a, None));
        let router_a = Router::builder(endpoint_a.clone())
            .accept(iroh_blobs::ALPN, (*blobs_a).clone())
            .accept(sync_alpn.clone(), handler_a);
        let _router_a_guard = router_a.spawn();

        // Setup sync handler on Node B
        let handler_b = Arc::new(CatalogSyncHandler::new(
            db_b.clone(),
            Some(store_b.clone()),
            endpoint_b.id().to_string(),
        ));
        let blobs_b = Arc::new(BlobsProtocol::new(&store_b, None));
        let router_b = Router::builder(endpoint_b.clone())
            .accept(iroh_blobs::ALPN, (*blobs_b).clone())
            .accept(sync_alpn.clone(), handler_b);
        let _router_b_guard = router_b.spawn();

        // Node B initiates sync with Node A
        timeout(
            IO_TIMEOUT,
            sync_catalog_with_peer(&endpoint_b, &db_b, Some(&store_b), endpoint_a.addr()),
        )
        .await??;

        // Both nodes must have registered each other in active peers
        let peers = get_active_peer_ids();
        assert!(peers.contains(&endpoint_a.id()));

        // Both nodes must have recorded each other in peer_versions table
        let conn_b = db_b.lock();
        let count_b: i64 = conn_b.query_row(
            "SELECT COUNT(*) FROM peer_versions WHERE node_id = ?1",
            rusqlite::params![endpoint_a.id().to_string()],
            |r| r.get(0),
        )?;
        assert_eq!(count_b, 1, "Node B must record Node A in peer_versions");
        drop(conn_b);

        let conn_a = db_a.lock();
        let count_a: i64 = conn_a.query_row(
            "SELECT COUNT(*) FROM peer_versions WHERE node_id = ?1",
            rusqlite::params![endpoint_b.id().to_string()],
            |r| r.get(0),
        )?;
        assert_eq!(
            count_a, 1,
            "Node A must record Node B in peer_versions via NodeAnnounce"
        );
        drop(conn_a);

        clear_active_peers();
        Ok(())
    }

    #[tokio::test]
    async fn private_swarm_unauthenticated_rejected_and_auth_allows_download() -> anyhow::Result<()> {
        let _guard = serial_lock().lock().await;
        clear_active_peers();

        let dir_a = TempDir::new()?;
        let db_a = open_trusted_db(&dir_a, "db_a.db")?;
        db_a.set_setting("network_secret", "private-swarm-integration-secret")?;
        let store_a = BlobStore::load(&dir_a.path().join("blobs")).await?;
        let endpoint_a = bind_loopback_endpoint(SecretKey::generate(), None).await?;

        let sync_alpn = get_sync_alpn(&db_a);
        let blobs_a = BlobsProtocol::new(&store_a, None);
        let guarded_blobs_a =
            GuardedBlobsProtocol::new(blobs_a, db_a.clone(), sync_alpn.clone())
                .with_battery_pause_override(false);
        let handler_a = Arc::new(CatalogSyncHandler::new(
            db_a.clone(),
            Some(store_a.clone()),
            endpoint_a.id().to_string(),
        ));
        let _router_a = Router::builder(endpoint_a.clone())
            .accept(iroh_blobs::ALPN, guarded_blobs_a)
            .accept(sync_alpn.clone(), handler_a)
            .spawn();

        let test_payload = b"Private Swarm Authenticated Blob Transfer Payload 2026";
        let outcome = store_a
            .blobs()
            .add_bytes(Bytes::from_static(test_payload))
            .await?;
        let hash = outcome.hash;

        // Node B shares the private swarm secret and knows Node A's loopback address via MemoryLookup
        let dir_b = TempDir::new()?;
        let db_b = open_trusted_db(&dir_b, "db_b.db")?;
        db_b.set_setting("network_secret", "private-swarm-integration-secret")?;
        let store_b = BlobStore::load(&dir_b.path().join("blobs")).await?;
        let lookup_b = MemoryLookup::new();
        lookup_b.add_endpoint_info(endpoint_a.addr());
        let endpoint_b = bind_loopback_endpoint(SecretKey::generate(), Some(lookup_b)).await?;

        // 1. Before authenticating over the private sync_alpn, GuardedBlobsProtocol must reject with code 2
        assert!(!is_authenticated_swarm_peer_for_swarm(
            endpoint_b.id(),
            db_a.swarm_id(),
            db_a.network_generation(),
        ));
        let unauth_conn =
            timeout(IO_TIMEOUT, endpoint_b.connect(endpoint_a.addr(), iroh_blobs::ALPN)).await??;
        assert_application_close_code(unauth_conn, 2, b"unauthorized_swarm_peer").await;

        // 2. Run ensure_private_swarm_auth handshake over private sync_alpn
        timeout(
            IO_TIMEOUT,
            ensure_private_swarm_auth(&endpoint_b, &db_b, endpoint_a.id()),
        )
        .await?;
        assert!(
            is_authenticated_swarm_peer_for_swarm(
                endpoint_b.id(),
                db_a.swarm_id(),
                db_a.network_generation(),
            ),
            "Node A's CatalogSyncHandler must authenticate Node B during ensure_private_swarm_auth"
        );

        // 3. Now blob download through GuardedBlobsProtocol must succeed
        let downloader = store_b.downloader(&endpoint_b);
        timeout(IO_TIMEOUT, downloader.download(hash, vec![endpoint_a.id()])).await??;

        let read_bytes = store_b.blobs().get_bytes(hash).await?;
        assert_eq!(&read_bytes[..], test_payload);

        clear_active_peers();
        Ok(())
    }

    #[tokio::test]
    async fn network_switch_clears_peers_and_stale_router_rejects() -> anyhow::Result<()> {
        let _guard = serial_lock().lock().await;
        clear_active_peers();

        // Setup Node A with a stale GuardedBlobsProtocol bound to swarm-v1
        let dir_stale = TempDir::new()?;
        let db_a = open_trusted_db(&dir_stale, "db_a.db")?;
        db_a.set_setting("network_secret", "swarm-v1")?;
        let store_stale = BlobStore::load(&dir_stale.path().join("blobs")).await?;
        let endpoint_stale = bind_loopback_endpoint(SecretKey::generate(), None).await?;
        let alpn_v1 = get_sync_alpn(&db_a);
        let stale_guarded = GuardedBlobsProtocol::new(
            BlobsProtocol::new(&store_stale, None),
            db_a.clone(),
            alpn_v1.clone(),
        )
        .with_battery_pause_override(false);
        let _stale_router = Router::builder(endpoint_stale.clone())
            .accept(iroh_blobs::ALPN, stale_guarded)
            .spawn();

        // Setup IrohEngine on Node A using the same DB to verify update_network_alpn peer clearing
        let dir_eng = TempDir::new()?;
        let store_eng = BlobStore::load(&dir_eng.path().join("blobs")).await?;
        let secret_eng = SecretKey::generate();
        let endpoint_eng = bind_loopback_endpoint(secret_eng.clone(), None).await?;
        let mut engine = IrohEngine::new_for_loopback_test(
            endpoint_eng,
            secret_eng,
            db_a.clone(),
            store_eng,
        );
        assert_eq!(engine.sync_alpn, alpn_v1);

        // Setup Node B and mark it authenticated on swarm-v1
        let endpoint_b = bind_loopback_endpoint(SecretKey::generate(), None).await?;
        let gen_v1 = db_a.network_generation();
        let swarm_v1 = db_a.swarm_id();
        register_active_peer_for_gen(endpoint_b.id(), gen_v1, &db_a);
        record_authenticated_swarm_peer_for_gen(endpoint_b.id(), gen_v1, &db_a);
        assert!(is_authenticated_swarm_peer_for_swarm(
            endpoint_b.id(),
            swarm_v1,
            gen_v1,
        ));
        assert!(get_active_peer_ids().contains(&endpoint_b.id()));

        // Switch swarm secret in DB to swarm-v2
        let domain_v1 = p2pstud_lib::p2p::sync::get_network_domain(&db_a);
        db_a.set_setting("network_secret", "swarm-v2")?;
        let alpn_v2 = get_sync_alpn(&db_a);
        let domain_v2 = p2pstud_lib::p2p::sync::get_network_domain(&db_a);
        assert_eq!(alpn_v1, p2pstud_lib::p2p::sync::PRIVATE_SYNC_ALPN);
        assert_eq!(alpn_v2, p2pstud_lib::p2p::sync::PRIVATE_SYNC_ALPN);
        assert_ne!(domain_v1, domain_v2);

        // 1. Stale GuardedBlobsProtocol router (expected_alpn == alpn_v1 != active alpn_v2) rejects with code 4
        let conn = timeout(
            IO_TIMEOUT,
            endpoint_b.connect(endpoint_stale.addr(), iroh_blobs::ALPN),
        )
        .await??;
        assert_application_close_code(conn, 4, b"network_switched").await;

        // 2. IrohEngine::update_network_alpn_with_keys clears active + authenticated peers and updates sync_alpn
        let keys = prewarm_enabled_workspace_keys(&db_a).await;
        engine.update_network_alpn_with_keys(db_a.clone(), &keys).await;
        assert_eq!(engine.sync_alpn, alpn_v2);
        assert!(
            !is_authenticated_swarm_peer_for_swarm(endpoint_b.id(), swarm_v1, gen_v1),
            "update_network_alpn_with_keys must clear prior authenticated peers"
        );
        assert!(
            get_active_peer_ids().is_empty(),
            "update_network_alpn must clear ACTIVE_SWARM_PEERS"
        );

        clear_active_peers();
        Ok(())
    }

    #[tokio::test]
    async fn battery_pause_rejects_blob_connection() -> anyhow::Result<()> {
        let _guard = serial_lock().lock().await;
        clear_active_peers();

        let dir_a = TempDir::new()?;
        let db_a = open_trusted_db(&dir_a, "db_a.db")?;
        let store_a = BlobStore::load(&dir_a.path().join("blobs")).await?;
        let endpoint_a = bind_loopback_endpoint(SecretKey::generate(), None).await?;

        let sync_alpn = get_sync_alpn(&db_a);
        let guarded_blobs_a = GuardedBlobsProtocol::new(
            BlobsProtocol::new(&store_a, None),
            db_a.clone(),
            sync_alpn,
        )
        .with_battery_pause_override(true);
        let _router_a = Router::builder(endpoint_a.clone())
            .accept(iroh_blobs::ALPN, guarded_blobs_a)
            .spawn();

        let endpoint_b = bind_loopback_endpoint(SecretKey::generate(), None).await?;
        let conn =
            timeout(IO_TIMEOUT, endpoint_b.connect(endpoint_a.addr(), iroh_blobs::ALPN)).await??;
        assert_application_close_code(conn, 1, b"paused_on_battery").await;

        clear_active_peers();
        Ok(())
    }

    #[tokio::test]
    async fn blob_rate_limit_rejects_excess_connections() -> anyhow::Result<()> {
        let _guard = serial_lock().lock().await;
        clear_active_peers();

        let dir_a = TempDir::new()?;
        let db_a = open_trusted_db(&dir_a, "db_a.db")?;
        let store_a = BlobStore::load(&dir_a.path().join("blobs")).await?;
        let endpoint_a = bind_loopback_endpoint(SecretKey::generate(), None).await?;

        let sync_alpn = get_sync_alpn(&db_a);
        let guarded_blobs_a = GuardedBlobsProtocol::new(
            BlobsProtocol::new(&store_a, None),
            db_a.clone(),
            sync_alpn,
        )
        .with_battery_pause_override(false);
        let _router_a = Router::builder(endpoint_a.clone())
            .accept(iroh_blobs::ALPN, guarded_blobs_a)
            .spawn();

        let endpoint_b = bind_loopback_endpoint(SecretKey::generate(), None).await?;

        // Exhaust the 40-stream burst window for endpoint_b so the next GuardedBlobsProtocol accept trips code 3
        for i in 0..40 {
            assert!(
                check_peer_blob_rate_limit(endpoint_b.id()),
                "slot {i} within burst window should be allowed"
            );
        }

        let conn =
            timeout(IO_TIMEOUT, endpoint_b.connect(endpoint_a.addr(), iroh_blobs::ALPN)).await??;
        assert_application_close_code(conn, 3, b"rate_limited").await;

        clear_active_peers();
        Ok(())
    }

    #[tokio::test]
    async fn two_nodes_private_swarm_mutual_auth_and_rejects_unauthenticated_peer() -> anyhow::Result<()> {
        let _guard = serial_lock().lock().await;
        clear_active_peers();

        let secret = "private-swarm-integration-2026";

        // Setup Node A (private swarm, Trusted profile so RelayMode::Disabled loopback IPs are retained)
        let dir_a = TempDir::new()?;
        let db_a = Arc::new(Database::open(&dir_a.path().join("db_a.db"))?);
        db_a.set_setting("network_profile_override", "trusted")?;
        db_a.set_setting("network_secret", secret)?;
        let store_a = BlobStore::load(&dir_a.path().join("blobs")).await?;
        let endpoint_a = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await?;

        // Setup Node B (private swarm with matching secret)
        let dir_b = TempDir::new()?;
        let db_b = Arc::new(Database::open(&dir_b.path().join("db_b.db"))?);
        db_b.set_setting("network_profile_override", "trusted")?;
        db_b.set_setting("network_secret", secret)?;
        let store_b = BlobStore::load(&dir_b.path().join("blobs")).await?;
        let endpoint_b = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await?;

        let private_alpn = p2pstud_lib::p2p::sync::get_sync_alpn(&db_a);
        assert_ne!(private_alpn, p2pstud_lib::p2p::sync::DEFAULT_SYNC_ALPN);

        // Seed a private file on Node B so we can verify it is synced to A and NOT leaked to Attacker
        let private_hash = "1111111111111111111111111111111111111111111111111111111111111111";
        p2pstud_lib::storage::blob_tracker::upsert_blob(
            &db_b,
            private_hash,
            Some("exam_solutions.pdf"),
            4096,
            false,
            Some(&endpoint_b.id().to_string()),
        )?;

        let handler_a = Arc::new(p2pstud_lib::p2p::sync::CatalogSyncHandler::new(
            db_a.clone(),
            Some(store_a.clone()),
            endpoint_a.id().to_string(),
        ));
        let _router_a = Router::builder(endpoint_a.clone())
            .accept(private_alpn.clone(), handler_a)
            .spawn();

        // 1. Authorized private-swarm sync between Node B and Node A succeeds
        p2pstud_lib::p2p::sync::sync_catalog_with_peer(
            &endpoint_b,
            &db_b,
            Some(&store_b),
            endpoint_a.addr(),
        )
        .await?;
        assert!(p2pstud_lib::p2p::sync::is_authenticated_swarm_peer_for_swarm(
            endpoint_a.id(),
            db_b.swarm_id(),
            db_b.network_generation(),
        ));
        assert!(
            p2pstud_lib::storage::blob_tracker::get_blob(&db_a, private_hash)?.is_some(),
            "Authorized private-swarm peer must receive synced catalog entry"
        );

        // 2. Setup Attacker Node E without the secret, accepting the same private_alpn
        //    (simulates a rogue server echoing the client's offered ALPN)
        let dir_e = TempDir::new()?;
        let db_e = Arc::new(Database::open(&dir_e.path().join("db_e.db"))?);
        db_e.set_setting("network_secret", "wrong-secret")?;
        let endpoint_e = Endpoint::builder(presets::N0)
            .secret_key(SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await?;
        let handler_e = Arc::new(p2pstud_lib::p2p::sync::CatalogSyncHandler::new(
            db_e.clone(),
            None,
            endpoint_e.id().to_string(),
        ));
        let _router_e = Router::builder(endpoint_e.clone())
            .accept(private_alpn.clone(), handler_e)
            .spawn();

        // Node B dials Attacker E; mutual auth MUST fail, E must NOT be marked authenticated,
        // and Node B must NOT leak its catalog to E.
        let res = p2pstud_lib::p2p::sync::sync_catalog_with_peer(
            &endpoint_b,
            &db_b,
            Some(&store_b),
            endpoint_e.addr(),
        )
        .await;
        assert!(res.is_err(), "Sync with unauthenticated peer must fail");
        assert!(
            !p2pstud_lib::p2p::sync::is_authenticated_swarm_peer_for_swarm(
                endpoint_e.id(),
                db_b.swarm_id(),
                db_b.network_generation(),
            ),
            "Unauthenticated peer must NOT be marked authenticated"
        );
        assert!(
            p2pstud_lib::storage::blob_tracker::get_blob(&db_e, private_hash)?.is_none(),
            "Private catalog must NOT be transmitted to unauthenticated peer"
        );

        clear_active_peers();
        Ok(())
    }
}
