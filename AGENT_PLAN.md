# P2P Campus Workspace — Agent Build Plan

> **For the executing agent:** Read this file at session start to orient on current state and active tasks. Update the `## Live Status` header and `## Active / Next Tasks` after completing work.
>
> **Companion files:**
> - `AGENTS.md` — Orchestrator checklist, subagent file ownership, handoff format
> - `.agent/rules/` — Always-on invariants and scoped Rust/Frontend rules
> - `.agent/workflows/` — `/verify-and-bump` and `/scoped-audit` workflows
> - `REQUIREMENTS.md` — Living requirements specification (R1–R24) and changelog

---

## Live Status

- **Current Version:** `v0.1.65`
- **Last Completed Milestone:** Step 92 — Public Safety Hardening Iteration 10 (`AUDIT-22`–`AUDIT-62` security audit remediation: fail-closed Ed25519 release signature verification + env-var-only PowerShell updater with SHA-256 TOCTOU guard & macOS tar-slip checks; fixed `delete_virtual_folder_recursive` mutex deadlock & `ESCAPE '\\'`; `GuardedBlobsProtocol` private-swarm & battery/rate-limit enforcement; tombstone & first-insert flooding defenses; Campus Stealth `is_campus_stealth_active()` fix; pre-dedup signature check & authenticated BLAKE3-XOF+MAC `v2:` rendezvous tickets; connect/stream/download timeouts; `safe_join_new` ADS/trailing-dot/symlink guard & fail-closed MotW; native folder-picker approval & UNC/system-dir block on `set_cache_directory`; BLAKE3 disk-fallback verification; fail-closed `strip_metadata_strict` + WebP EXIF/XMP stripping; Anchor fail-closed HTTP relay guard + `ClientRateLimit` + `SessionLimiter` fixes; `engine_lock` clone-and-drop + oversized-blob SSD wear defense; `export_app_backup` / `restore_app_backup` / `clear_active_database` fixes; OOXML/ODF macro scan; least-privilege Tauri capabilities & release navigation guard; `MarkdownEditor` auxclick/contextmenu/250KB cap & `PdfViewer` canvas OOM clamp; batch download quarantine/extension warnings; non-root hardened Docker/systemd; SHA-pinned GitHub Actions with tests, `SHA256SUMS.txt`, and SLSA provenance).
- **Build & Test Baseline:** `npm run test -- --run` (53 passed), `npm run build` (clean production build), and `rustfmt --edition 2021` AST parse verification across all 21 modified Rust files passing. Note: local Windows host lacks `gcc.exe`/`link.exe` for `ring` C build script; full `cargo clippy` & `cargo test --workspace` verified via GitHub Actions CI.
- **Next Action:** Commit `v0.1.62` and verify GitHub Actions multi-platform CI (`cargo test --workspace` + `tauri build`).

---

## Active / Next Tasks

| Priority | Task | Status | Notes |
|---|---|---|---|
| — | Phase 3 Institutional Auth (`docs/KULEUVEN_AUTH_SPEC.md`) | ⏳ Deferred | Do not implement until zero-domain / light-VPS constraints are lifted. |
| — | Anchor userspace rate limiter activation (`SessionLimiter`) | ⏳ Staged | Use Linux `tc` / `wondershaper` on VPS until `iroh-blobs` exposes per-stream hooks. |

---

## Completed Milestones Summary (Steps 1–90, up to v0.1.60)

| Era | Steps | Version(s) | Key Deliverables |
|---|---|---|---|
| **Phase 1: Core MVP** | 1–20 | `v0.1.0`–`v0.1.5` | Tauri v2 + Iroh engine, Ed25519 identity (`0o600`/ACL), SQLite blob tracker & LRU eviction (90%→80%), React 18 file explorer, PDF.js & Markdown viewers, telemetry footer, headless `anchor` daemon + Docker, system tray persistence, GitHub Actions CI (`build.yml`). |
| **Swarm & Collaboration** | 21–32 | `v0.1.6`–`v0.1.10` | Linux/Windows parity, multi-layer discovery, QUIC catalog sync (`/p2pstud/sync/1`), 80% auto-fill hosting, live bandwidth telemetry, hierarchical virtual folders, sole-seed eviction protection, 86% consensus delete/keep voting + 24h grace period, single-instance lock, swarm passphrase ALPN isolation, dev ZIP import. |
| **Phase 2: Campus Hardening & UX** | 33–55 | `v0.1.11`–`v0.1.26` | Eduroam/KU Leuven Campus Stealth Mode (`PortmapperConfig::Disabled`, port 53 diagnostics, TLS 443 relay), Onboarding Wizard & Connection Doctor, scarcity replication & SSD wear defense, strict immutability, emergency quarantine, offline-first preloaded `FsStore`, multi-network DB isolation, HTTPS rendezvous discovery, NSIS in-place auto-updater with GitHub redirect fallback, VULN-01–VULN-14 security audit remediations. |
| **Discovery, Anchor & Reliability** | 56–78 | `v0.1.27`–`v0.1.48` | Zero-domain `--no-relay` anchor defaults, Iroh 1.4 EU relay migration (`euc1-1.relay.n0.iroh.link`), multiplexed `CatalogSyncHandler`, LAN UDP broadcast (suppressed on Campus), physical disk blob sync & orphan pruning, Ed25519-signed deletion tombstones, SQLite WAL truncation, 3-way battery mode (`pause`/`eco`/`normal`), native Downloads/Save As/Open-with-system, chunked `readFileBytes`, Settings restructure. |
| **Public Safety Hardening (Iterations 1–9)** | 79–90 | `v0.1.49`–`v0.1.60` | Least-privilege Tauri capabilities (removed unused `shell`/`fs` plugins, `"main"`-only scope), Windows MotW (`Zone.Identifier`), RTLO/Bidi/trailing-dot path rejection, strict open-file allowlist & positive magic-byte checks, zero-trust `auto_host_public_files` guard, local `blocked_blobs` blocklist + UI, bounded P2P sync rate limiting & concurrency semaphore, fail-closed Campus stealth & Privacy Shield relay mode, Sybil-resistant pinned & canonical vote immunity, `SecurityDetailsModal`, BLAKE3 poison guard, mobile hotspot throttling, magic-byte lossless JPEG/PNG EXIF stripping (multi-scan & post-EOI), actual-byte ZIP bomb guards, strict CSP + `on_navigation` guard + hardened `MarkdownEditor`, repo-pinned updater & dialog-approved IPC path scoping, network-scoped tombstones/receipts/vouchers (`AUDIT-01`–`AUDIT-21`). |

---

## Architecture & Constraints

| Layer | Choice | Constraint |
|---|---|---|
| App shell | Tauri v2 (Rust + WebView) | Idle RAM ≤ 120 MB; least-privilege capabilities |
| P2P transport & storage | `iroh` 1.4, `iroh-blobs` 0.104, `iroh-relay` 1.4, `iroh-tickets` 1.0 | QUIC; TLS 443 relay fallback (`euc1-1.relay.n0.iroh.link`); `PortmapperConfig::Disabled` |
| Local state | `rusqlite` 0.31 (bundled SQLite, WAL mode) | Per-network DB isolation + periodic WAL truncation |
| Frontend | React 18 + TypeScript + Vite + Tailwind CSS | Strict DOMPurify; PDF.js (`isEvalSupported: false`, `enableXfa: false`) |
| Anchor daemon | `src-tauri/src/bin/anchor.rs` + Docker | Full mirror; `--no-relay` default for zero-domain VPS |

---

## Project File Map

```text
p2pstud/
├── .agent/
│   ├── rules/
│   │   ├── 00-core-invariants.md   → Always-on exclusions, versioning, Campus Stealth & Public Safety
│   │   ├── rust-backend.md         → Scoped Rust async/security/gate rules
│   │   └── frontend-react.md       → Scoped React/IPC/viewer/gate rules
│   └── workflows/
│       ├── verify-and-bump.md      → Build/test gates + 3-manifest version bump
│       └── scoped-audit.md         → 3-thread audit workflow
├── .github/
│   ├── dependabot.yml
│   └── workflows/
│       └── build.yml               → Multi-platform build, test & release matrix
├── docs/
│   ├── KULEUVEN_AUTH_SPEC.md       → Phase 3 deferred institutional auth spec
│   ├── SECURITY_AUDIT_REPORT_v0.1.58.md → Full v0.1.58 security audit findings (AUDIT-01–AUDIT-21)
│   └── archive/                    → Resolved historical reports (excluded from default context)
├── docker/
│   ├── Dockerfile
│   ├── docker-compose.yml
│   ├── p2pstud-anchor.service
│   └── .env.example
├── src-tauri/
│   ├── Cargo.toml
│   ├── tauri.conf.json
│   ├── capabilities/
│   │   └── default.json            → Least-privilege Tauri v2 capabilities
│   ├── src/
│   │   ├── main.rs                 → Binary entrypoint
│   │   ├── lib.rs                  → Tauri builder, tray, IPC handler registration
│   │   ├── bin/
│   │   │   └── anchor.rs           → Headless anchor daemon binary
│   │   ├── p2p/
│   │   │   ├── mod.rs
│   │   │   ├── anchor_voucher.rs   → Bilateral seeding receipts & anchor vouchers
│   │   │   ├── bandwidth.rs        → Live upload/download rate tracking
│   │   │   ├── engine.rs           → Iroh node lifecycle & relay/stealth config
│   │   │   ├── identity.rs         → Ed25519 SecretKey persistence (0o600 / ACL)
│   │   │   ├── lan_discovery.rs    → Local LAN/loopback UDP discovery (suppressed on Campus)
│   │   │   ├── network_profile.rs  → Eduroam/campus/hotspot detection & battery mode
│   │   │   ├── relay.rs            → EU relay (`euc1-1.relay.n0.iroh.link`) helpers
│   │   │   ├── rendezvous.rs       → HTTPS port 443 zero-config peer discovery
│   │   │   └── sync.rs             → Multiplexed QUIC catalog sync, tombstones & rate limiter
│   │   ├── storage/
│   │   │   ├── mod.rs
│   │   │   ├── blob_tracker.rs     → Catalog CRUD, voting, quarantine, blocklist
│   │   │   ├── db.rs               → SQLite pool, migrations, WAL truncation, multi-network DBs
│   │   │   ├── eviction.rs         → Abundance-first LRU eviction worker (90%→80%)
│   │   │   ├── hosting_worker.rs   → Zero-trust guarded swarm auto-fill worker
│   │   │   ├── metadata_stripper.rs→ Lossless JPEG/PNG EXIF & metadata stripper
│   │   │   ├── path_utils.rs       → `safe_join`, RTLO/Bidi rejection, path redaction
│   │   │   ├── pruning.rs          → 5-year decay & 2-year dead-file purge
│   │   │   └── scarcity.rs         → Scarcity replication, eco battery mode & SSD budget
│   │   └── commands/
│   │       ├── mod.rs
│   │       ├── backup_cmds.rs      → Backup/restore & GitHub Releases updater
│   │       ├── diagnostic_cmds.rs  → Connection Doctor diagnostics
│   │       ├── file_cmds.rs        → Upload, chunked read, ZIP import, MotW export, blocklist
│   │       ├── peer_cmds.rs        → Node ID/ticket, peer dial, rendezvous, refresh
│   │       └── storage_cmds.rs     → Storage stats, quota, settings, DB management
│   └── tests/                      → Rust integration tests
└── src/                            → Frontend (React 18 + TypeScript + Tailwind)
    ├── main.tsx
    ├── App.tsx
    ├── types.ts
    ├── components/
    │   ├── ImportingBanner.tsx
    │   ├── OfflineBanner.tsx
    │   ├── SoleSeedBanner.tsx
    │   ├── Explorer/
    │   │   ├── Breadcrumbs.tsx
    │   │   ├── FileRow.tsx
    │   │   ├── FileTree.tsx
    │   │   ├── UploadQueueDrawer.tsx
    │   │   └── ZipImportModal.tsx
    │   ├── Footer/
    │   │   └── TelemetryBar.tsx
    │   ├── Modals/
    │   │   └── SecurityDetailsModal.tsx
    │   ├── Onboarding/
    │   │   ├── ConnectionDoctor.tsx
    │   │   ├── CredentialsStep.tsx
    │   │   ├── OnboardingAdvanced.tsx
    │   │   ├── OnboardingSimple.tsx
    │   │   └── OnboardingWizard.tsx
    │   ├── Settings/
    │   │   ├── BackupSettings.tsx
    │   │   ├── BandwidthSettings.tsx
    │   │   ├── CacheSlider.tsx
    │   │   └── NetworkSettings.tsx
    │   └── Viewers/
    │       ├── MarkdownEditor.tsx
    │       └── PdfViewer.tsx
    ├── hooks/
    │   ├── useConnectionStatus.ts
    │   ├── useInterval.ts
    │   ├── usePeerStatus.ts
    │   └── useStorageStats.ts
    ├── utils/
    │   ├── nodeId.ts
    │   └── readFileBytes.ts
    └── __tests__/                  → Vitest component & utility tests
```
