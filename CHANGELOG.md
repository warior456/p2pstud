# CHANGELOG.md

> Chronological history of `p2pstud` releases, decisions, and completed milestones.
> - Current live status & next tasks: [AGENT_PLAN.md](./AGENT_PLAN.md)
> - Living product & security specification: [REQUIREMENTS.md](./REQUIREMENTS.md)

---

## Completed Milestones Summary

| Era | Steps | Version(s) | Key Deliverables |
|---|---|---|---|
| **Phase 1: Core MVP** | 1–20 | `v0.1.0`–`v0.1.5` | Tauri v2 + Iroh engine, Ed25519 identity (`0o600`/ACL), SQLite blob tracker & LRU eviction (90%→80%), React 18 file explorer, PDF.js & Markdown viewers, telemetry footer, headless `anchor` daemon + Docker, system tray persistence, GitHub Actions CI (`build.yml`). |
| **Swarm & Collaboration** | 21–32 | `v0.1.6`–`v0.1.10` | Linux/Windows parity, multi-layer discovery, QUIC catalog sync (`/p2pstud/sync/1`), 80% auto-fill hosting, live bandwidth telemetry, hierarchical virtual folders, sole-seed eviction protection, 86% consensus delete/keep voting + 24h grace period, single-instance lock, swarm passphrase ALPN isolation, dev ZIP import. |
| **Phase 2: Campus Hardening & UX** | 33–55 | `v0.1.11`–`v0.1.26` | Eduroam/KU Leuven Campus Stealth Mode (`PortmapperConfig::Disabled`, port 53 diagnostics, TLS 443 relay), Onboarding Wizard & Connection Doctor, scarcity replication & SSD wear defense, strict immutability, emergency quarantine, offline-first preloaded `FsStore`, multi-network DB isolation, HTTPS rendezvous discovery, NSIS in-place auto-updater with GitHub redirect fallback, VULN-01–VULN-14 security audit remediations. |
| **Discovery, Anchor & Reliability** | 56–78 | `v0.1.27`–`v0.1.48` | Zero-domain `--no-relay` anchor defaults, Iroh 1.4 EU relay migration (`euc1-1.relay.n0.iroh.link`), multiplexed `CatalogSyncHandler`, LAN UDP broadcast (suppressed on Campus), physical disk blob sync & orphan pruning, Ed25519-signed deletion tombstones, SQLite WAL truncation, 3-way battery mode (`pause`/`eco`/`normal`), native Downloads/Save As/Open-with-system, chunked `readFileBytes`, Settings restructure. |
| **Public Safety Hardening (Iterations 1–9)** | 79–90 | `v0.1.49`–`v0.1.60` | Least-privilege Tauri capabilities (removed unused `shell`/`fs` plugins, `"main"`-only scope), Windows MotW (`Zone.Identifier`), RTLO/Bidi/trailing-dot path rejection, strict open-file allowlist & positive magic-byte checks, zero-trust `auto_host_public_files` guard, local `blocked_blobs` blocklist + UI, bounded P2P sync rate limiting & concurrency semaphore, fail-closed Campus stealth & Privacy Shield relay mode, Sybil-resistant pinned & canonical vote immunity, `SecurityDetailsModal`, BLAKE3 poison guard, mobile hotspot throttling, magic-byte lossless JPEG/PNG EXIF stripping (multi-scan & post-EOI), actual-byte ZIP bomb guards, strict CSP + `on_navigation` guard + hardened `MarkdownEditor`, repo-pinned updater & dialog-approved IPC path scoping, network-scoped tombstones/receipts/vouchers (`AUDIT-01`–`AUDIT-21`). |
| **Multi-Track Security Audit & Hardening** | 91+ | `v0.1.61`–`v0.1.66` | `GuardedBlobsProtocol` network-switch/auth isolation; Tracks 1–8 audit & remediation: Argon2id private-swarm KDF, `v3` channel-separated length-prefixed signatures (`ALLOW_LEGACY_OPEN_SIGNATURES = false`), eclipse-resistant ntfy tail/reservoir polling, port-443 + `SafeDnsResolver`, dynamic Campus/Trusted UDP rebind, `tempfile`+`persist_noclobber` key writes, `sanitize_ipc_error`, NFC/ADS/DOS/reparse-point & `BoundedRatioReader` ZIP guards, atomic `switch_network`, two-tier `ACTIVE_SWARM_PEERS`, per-sender uncached catalog quota, hardened `anchor.rs` (workspace auth merged with 256-conn cap & non-evicting limiter), Ed25519+SHA-256 updater with static PowerShell env vars, streaming 64 KB backup/restore/exports, `SAFE_RESTORED_SETTINGS` allowlist. |

---

## Detailed Change Log

| Date | Change | Source |
|---|---|---|
| 2026-12-23 | **`v0.2.0` Release Prep & Safe PR Merges (`#117`, `#118`, `#120`, `#125`, `#126`, `#127`, `#134`)**: Merged `PdfViewer` a11y flake fix (`#125`), `backup_cmds` seams & round-trip/security tests (`#126`), local-owner deletion tombstone fix (`#127`), Docker digest pinning + `--locked` CI + PR audit workflow (`#134`), and safe npm bumps (`lucide-react 1.94.0`, `@tauri-apps/cli 2.13.1`, `@testing-library/user-event 14.6.15`); skipped breaking `#119` (`@vitejs/plugin-react` v6) and `#128`; verified 291 Rust + 289 frontend tests and re-tagged `v0.2.0` | Release |
| 2026-12-21 | **`v0.2.0` Lockfile Sync & Extra Merges (`#106`, `#109`, `#110`, `#114`)**: Synced `Cargo.lock` to `p2pstud-tauri v0.2.0`, included canonical lowercase blob hashes, peer relay validation / Campus mode restrictions, canonical `deleted_blobs` + SQL cross-owner tombstone guards, and tiered LRU `AnchorRateLimiter` eviction; moved `v0.2.0` tag to verified `HEAD` | Release |
| 2026-12-21 | **`v0.2.0` Release (Major Breaking Protocol Bump)**: Supersedes unpublished `v0.1.66` tag; includes Tracks 1–8 security hardening (`ALLOW_LEGACY_OPEN_SIGNATURES = false`, Argon2id `v3` private-swarm topics/envelopes, port-443 + `SafeDnsResolver`, hardened `anchor.rs`), merged upstream PRs (`#88`–`#116`: React 19 + Tailwind CSS v4 + Vite 6 + Vitest 4 + Node `>=22`, `tokio 1.54.2`/`anyhow 1.0.105`/`rand 0.10.5`, WebP magic header, tombstone preservation, owner binding & quota headroom, benign reparse-point & image export magic-byte fixes), and unified AGY `.agents/` docs structure | Release |
| 2026-12-21 | **AGY Structure Unification**: Moved rules to `.agents/rules/`, migrated deprecated workflows to `.agents/skills/` (`verify-and-bump`, `scoped-audit`), extracted `CHANGELOG.md` from `REQUIREMENTS.md` and `AGENT_PLAN.md`, and trimmed `AGENT_PLAN.md` to live status + next tasks | Docs & Harness |
| 2026-12-21 | **Tracks 1–8 Hardening (`v0.1.66`) & Doc Sync**: Argon2id private-swarm KDF, `v3` channel-separated signatures (legacy open signatures disabled), eclipse-resistant ntfy polling, `SafeDnsResolver`/port-443 locks, `sanitize_ipc_error`, NFC/ADS/DOS/reparse-point & streaming ZIP guards, two-tier `ACTIVE_SWARM_PEERS`, per-sender catalog quota, hardened `anchor.rs` workspace auth, Ed25519+SHA-256 updater, streaming backups/exports; corrected R2.7/R2.10/R7/R14 drift and added planned roadmap (R2.12–R2.17, R25) | Audit & Docs |
| 2026-11-26 | **Public Safety Iteration 7 (v0.1.58)**: ZIP Bomb & Compression-Ratio Guards, Strict CSP Directives (`object-src`/`form-action`/`frame-ancestors`), Backup Restore Size Bounds & Sync Rate-Limiter Tests | Public Safety |
| 2026-11-25 | **Public Safety Iteration 6 (v0.1.57)**: Lossless JPEG/PNG EXIF & Metadata Stripping, Local Blocklist Management UI & Secret/Username Diagnostic Log Scrubbing | Public Safety |
| 2026-11-13 | **Public Safety Iteration 5 (v0.1.56)**: Threat Details Inspector Modal, BLAKE3 Poison/Corruption Guard & Mobile Hotspot Auto-Throttling | Public Safety |
| 2026-11-13 | **Public Safety Iteration 4 (v0.1.55)**: Community Quarantine Enforcement, Threat Reporting Reasons & Early Warning Badges, Backend Execution Locks, and Anti-Masquerading Binary Magic-Byte Detection | Public Safety |
| 2026-11-13 | **Build Fix for PDF.js Options (v0.1.54)**: Fixed TypeScript compilation failure in `PdfViewer.tsx` where `disableScripting` was not recognized in `DocumentInitParameters`; replaced with `isEvalSupported: false` and `enableXfa: false` | CI / Build Fix |
| 2026-11-13 | **Public Safety Iteration 3 (v0.1.53)**: Public Swarm Privacy Disclosures & Warnings, "Privacy Shield / Stealth Mode" P2P relay encapsulation & IP hiding, Sybil-Resistant Deletion Immunity (protecting pinned files from peer votes), and dual Decimal GB / Binary GiB cache telemetry metrics | Public Safety |
| 2026-11-13 | **Public Safety Iteration 2 (v0.1.52)**: Zero-Trust Auto-Hosting Guard (prevents blind public cache auto-fill/scarcity), Content Blocklist & Instant Quarantine (`blocked_blobs` with physical disk wipe), "Block & Purge Locally" context action, and P2P sync stream rate limiting (40 streams/10s, 500-item batch cap) | Public Safety |
| 2026-11-13 | **Public Safety Iteration 1 (v0.1.51)**: Webview capability minimization (removed raw `shell`/`fs`), Windows Mark-of-the-Web (`Zone.Identifier`), Unicode Bidi/RTLO path sanitization, macro/web extension lockout, and PDF JavaScript quarantine | Public Safety |
| 2026-11-08 | **SQLite WAL Truncation, Hardened Anti-Resurrection Tombstones & Bandwidth Settings (v0.1.43)**: Enforced periodic SQLite WAL checkpointing shrinking 4GB WAL; added dedicated Bandwidth & Battery tab; hardened recursive folder deletion against peer resurrection | Bug fix & UX |
| 2026-11-08 | **Auto-Updater Pipeline Fix & NSIS Prioritization (v0.1.42)**: Cleared persistent update dismissal on launch; prioritized NSIS setup packages; automated background update polling | Bug fix |
| 2026-11-05 | **ZIP Import Warning Modal & Toolbar Duplication Fix**: Added modal warning for unpacking ZIP archives with single-file alternative; removed duplicate empty folder toolbar buttons and fixed Back button shrink | Bug fix & UX |
| 2026-11-05 | **Cross-Platform PC Autostart & Custom Cache Location**: Added `tauri-plugin-autostart` (Windows, Linux, macOS) and configurable blob storage directory | User requirement |
| 2026-11-04 | **Comprehensive Architecture & UX Alignment**: Finalized design specs for anchorless proof-of-storage, scarcity replication, SSD protection, Eduroam stealth mode, strict immutability, connection doctor, and onboarding wizard | Architectural grilling |
| 2026-11-04 | **Dev Mode ZIP Archive Import**: Fast bulk-importing of course packages in dev mode with Zip Slip directory traversal protection | User requirement |
| 2026-11-04 | **P2P Swarm Network Secret**: Workspace passphrase derives dynamic QUIC ALPN to isolate classroom swarms from public discovery | User requirement |
| 2026-11-04 | **Comprehensive Security Audit & Patching**: Path traversal defense, DOMPurify XSS mitigation, QUIC vote spoofing prevention, authorized file moves | Security audit |
| 2026-11-04 | **Multi-Instance Fix & Single Instance Plugin**: Added `tauri-plugin-single-instance` and fixed DB forward-migration bounds check | Bug fix |
| 2026-11-03 | **File Moving & Sole Seed Eviction Protection**: Drag/context file moving; block disk eviction if only seed | User requirement |
| 2026-11-03 | **Hierarchical Folder Support**: Virtual folder tree, directory navigation, "New Folder", folder-aware uploads | User requirement |
| 2026-11-03 | **Smart Least-Seeds Cache**: Auto-fill prioritizes replicating rare/endangered files with lowest seed count | User requirement |
| 2026-11-03 | **Upload Processing Indication**: Added live upload queue drawer & file row progress tracking | User requirement |
| 2026-11-03 | **Community Delete Voting / Consensus Moderation**: Prohibited non-owner deletion; added 3-vote quorum | User requirement |
| 2026-11-03 | **Real-Time Bandwidth Telemetry**: Replaced static mock speeds with dynamic byte-rate meter | User bug report |
| 2026-11-03 | **Target Disk Bloat Elimination**: Stripped dependency debug symbols; added auto-pruning script | User requirement |
| 2026-11-03 | **Active Swarm Hosting Auto-Fill**: Cache actively fills to ~80% to host and seed unpinned course files | User requirement |
| 2026-11-03 | Orphaned file management & force cleanup when owner no longer exists | User requirement |
| 2026-11-03 | Real-time workspace catalog sync over QUIC (`/p2pstud/sync/1`) & on-demand download | User feedback |
| 2026-11-03 | Multi-layer discovery exploration (initial LAN/n0/DHT spec; later replaced by `ntfy` rendezvous + LAN UDP + `bootstrap_peer`) | User feedback |
| 2026-11-03 | Full cross-platform Linux parity (`xdg-open`, `0o600` secret key, `.deb`/`.AppImage` CI) | User prompt |
| 2026-11-03 | Direct in-process blob ingestion avoiding flume RPC stream interruption | User bug report |
| 2026-11-03 | Fixed Windows 10/11 `WebView2Loader.dll` dynamic link dependency packaging | User feedback |
| 2026-11-03 | Added system tray background persistence and close-to-tray window management | User goal |
| 2026-11-02 | Rust backend & anchor binary implemented; `.gitignore` & CI workflows added | Implementation |
| 2026-11-02 | Frontend implementation verified: Vitest (9/9 tests pass), Vite build (100% pass) | Implementation |
| 2026-11-02 | **Clarified**: Docker is optional; anchor binary is primary artifact; single container suffices | User follow-up |
| 2026-11-02 | Added headless Docker node variant (no GUI, P2P only) | User follow-up |
| 2026-11-02 | Added Docker single-node build requirement | User follow-up |
| 2026-11-02 | Initial requirements captured from user specification | User prompt |
