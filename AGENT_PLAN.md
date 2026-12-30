# P2P Campus Workspace — Agent Build Plan

> **For the executing agent:** Read this file at session start to orient on current state and active tasks. Update the `## Live Status` header and `## Active / Next Tasks` after completing work.
>
> **Companion files:**
> - `AGENTS.md` — Orchestrator checklist, subagent file ownership, handoff format
> - `.agents/rules/` — Always-on invariants and scoped Rust/Frontend rules
> - `.agents/skills/` — On-demand skills (`/verify-and-bump`, `/scoped-audit`)
> - `REQUIREMENTS.md` — Living requirements specification (`R1–R25`)
> - `CHANGELOG.md` — Chronological history & completed milestones

---

## Live Status

- **Current Version:** `v0.3.2` *(unreleased `v0.4.0` prep in progress — Waves 1–3 committed)*
- **Last Completed Milestone:** `v0.4.0` Wave 3 (Frontend Primitives, Performance & Functional Product Excellence, 12 items): adopted `sonner`, `@radix-ui/react-dialog`, `@radix-ui/react-dropdown-menu`, and `@tanstack/react-virtual`; replaced all 51 blocking native `alert`/`confirm`/`prompt` dialogs via unified `DialogProvider` (`useDialog`/`useConfirmDialog`/`usePromptDialog`) and WCAG-compliant Sonner toasts (`src/utils/notify.ts`); migrated `ModalDialog` and mobile `#workspace-navigation-drawer` to Radix Dialog (`aria-modal="true"`, focus trap, `inert`/background hiding, Escape/focus restoration); migrated `ActionMenu` to Radix DropdownMenu (`Portal` collision positioning, typeahead, `keepOpen`); virtualized `FileTree` rows with `@tanstack/react-virtual` and lazy-constructed `FileRow` action menus (`getItems`); deduplicated IPC polling via `useSharedWorkspaceState.ts` (`useSharedNetworkProfile`/`useSharedWorkspaces`) and added monotonic request-ID staleness guards across polling hooks (no TanStack Query); preserved sole-seed warnings and surfaced errors across `handleUpdateAndRestartNow`, `showQuitModal`, and `SoftwareUpdatesCard`; added lazy inline `ImageViewer` and `CodePreviewViewer` (CSV table/JSON) plus MotW-safe one-click `OfficeDocumentPreview`; scoped Explorer batch actions strictly to visible filtered rows and offset `OverlayStack` above the docked batch bar; unified workspace join/rename/switch/guard logic (`workspaceController.ts`) and shared `PublicSwarmSafetyNotice`; preserved `targetFolderPrefix` across upload retries, cleaned up `<input type="file">` cancel state, and added Radix confirmation before dismissing active uploads; added `MarkdownEditor` load/save retry error banners and strict `https://`-only `open_external_url` Rust command (`file_cmds.rs`, `lib.rs`); fixed `SoleSeedBanner`, `OfflineBanner` (`#swarm-relay`), and subfolder-aware Pending Community Deletion **Review Files** alert shortcuts; see [CHANGELOG.md](./CHANGELOG.md).
- **Build & Test Baseline:** Local `npm run test -- --run` (52 files / 426 passed, +8 Wave 3 tests), `npm run build` (`tsc && vite build`), `npm audit --package-lock-only --audit-level=moderate` (0 vulnerabilities), `cargo check --locked --workspace`, `cargo clippy --locked --workspace --all-targets --features integration -- -D warnings` (0 warnings), and `validate_external_https_url` Rust unit test verified; full multi-platform CI monitored on GitHub Actions.
- **Next Action:** Execute Wave 4 (`v0.4.0` Clean Protocol Cutover + `tauri-plugin-updater` + jump straight to `v0.4.0`).

---

## Active / Next Tasks

| Priority | Req ID | Task | Status | Notes |
|---|---|---|---|---|
| **Critical** | Wave 1 | Regressions & Application Security Hardening (9 items, non-breaking) | ✅ Done | Completed toward `v0.4.0`: eliminated raw IPC upload double-buffering (`file_cmds.rs`); grouped/pinned Vite & `@vitejs/plugin-react` in `.github/dependabot.yml`; added per-peer cap + 60s idle timeout to desktop `GuardedBlobsProtocol`; added fair-share empty remote folder Sybil eviction + pruning; downgraded open-swarm remote delete/quarantine votes to warning badges only; capped & pruned `seeding_receipts`, `peer_versions`, `file_delete_votes`, `file_keep_votes`, `file_seeds`, and orphaned sync metadata; added oldest-under-quota eviction fallback to `sender_uncached_quota_map`. |
| **High** | Wave 2 | Rust Performance & Vetted-Crate Hygiene (15 items, non-breaking) | ✅ Done | Completed toward `v0.4.0`: offloaded `list_files_impl`, `get_storage_stats_inner`, export/MotW/EXIF, and hot P2P OS I/O off Tokio; added Migration 0028 partial expression index + `UncachedCapCache`, batched hosting/scarcity `file_seeds` scans, shared `SyncCatalogSnapshot` per sync round, bounded QUIC broadcast semaphore (16), cached private-swarm auth + 3-peer batched download racing, and concurrent frontend batch downloads (3). Adopted `zeroize`, `sha2`, `windows-sys`/`libc`, per-step transactional SQLite migrations, shared `p2p::rate_limit` (`PeerRateLimiter` + `BoundedTtlMap`), `clap` `env`, and `rand::rng()` nonces. |
| **High** | Wave 3 | Frontend Primitives, Perf & Functional UX (12 items, non-breaking) | ✅ Done | Completed toward `v0.4.0`: adopted `@radix-ui/react-dialog`, `@radix-ui/react-dropdown-menu`, `sonner`, and `@tanstack/react-virtual`; eliminated all 51 native `alert`/`confirm`/`prompt` calls; deduplicated IPC polling with monotonic staleness guards (`useSharedWorkspaceState.ts`); fixed sole-seed update warnings/swallowed errors, lazy inline `ImageViewer`/`CodePreviewViewer` + MotW-safe `OfficeDocumentPreview`, visible-only Explorer batch actions + `OverlayStack` offset, unified workspace join/rename/switch/safety flows (`workspaceController.ts` + `PublicSwarmSafetyNotice`), upload retry folder preservation & active-dismissal confirmation, `MarkdownEditor` load/save error banners + safe `https://`-only `open_external_url`, and alert banner shortcuts. |
| **High** | Wave 4 / R2.17 | `v0.4.0` Clean Protocol & Native Updater Cutover (3 items, breaking) | 📋 Planned | Cleanly cut over `rendezvous.rs` ticket AEAD to `XChaCha20Poly1305` (`v3:` only, drop `v2:`) + migrate `derive_sync_alpn` (`R2.17`) to Argon2id master key (Desktop + Anchor lockstep); adopt `tauri-plugin-updater` (`v2`) + CI `TAURI_SIGNING_PRIVATE_KEY`/`latest.json` while keeping `prepare_app_restart_impl` before install. |
| **High** | R25.1 | Resolve GitHub Dependabot alert `#20` & `T7-04` supply-chain upgrades | ✅ Done | Completed via `#133` (`rusqlite` `0.41.1`, Rust MSRV `1.89`) and `#134` (`docker/Dockerfile` digest pinning, `--locked` CI builds, `.github/workflows/audit.yml` for `npm audit` + `cargo audit`). |
| **High** | R2.12 | Signed Peer Exchange (PEX) in `SyncMessage` (`sync.rs`) | 📋 Planned | Exchange bounded, signed active-peer tickets during QUIC catalog sync so discovering any single peer reveals the rest of the swarm without relying on `ntfy`. |
| **High** | R2.13 | Anchor-based rendezvous over QUIC/443 or HTTPS (`anchor.rs`) | 📋 Planned | Add an authenticated peer-introducer endpoint to the anchor daemon to drop public `ntfy` dependency, 4096-byte payload limits, and public spam/flooding. |
| **Medium** | R2.14 | Invite links / QR codes for private study groups | 📋 Planned | Bundle passphrase + 1–2 online peer/anchor tickets for zero-config onboarding (paired with PEX). |
| **Medium** | R2.16 | Wire or remove dead `is_discovery_allowed` stub (`network_profile.rs`) | ✅ Done | Removed dead DHT/mDNS stub in `v0.3.2` (`#180`) and replaced unit tests with actual `resolve_network_profile` + `is_campus_stealth_active()` assertions. |
| **Medium** | R25.2 | Default-off / experimental warning for open-swarm mode | 📋 Planned | Steer users toward invite-only private swarms until Phase 3 institutional identity exists to resist open-swarm Sybil/abuse risks. |
| **Medium** | R25.3 | Real-world soak testing, RAM check & parser fuzzing | 📋 Planned | Test on real `eduroam`/campus Wi-Fi, verify end-to-end Windows/Linux auto-update, measure ≤ 120 MB idle RAM under load, and add `cargo-fuzz` targets (sync, ZIP, EXIF, announcement). |
| **Low** | R2.15 | Optional Mainline DHT (BEP 44 / `pkarr`) discovery | 📋 Planned | **Trusted networks only** (strictly disabled on Campus stealth) for zero-server fallback when `ntfy` and anchors are unavailable. |
| **Low** | UX Polish | Visual/copy redesigns (Onboarding dark-mode clash, FileRow density, student jargon cleanup) | ⏳ Deferred | Skipped for now; preview with low-token-cost ASCII wireframes & terminology glossary before editing React code. |
| — | R14.4 | Phase 3 Institutional Auth (`docs/KULEUVEN_AUTH_SPEC.md`) | ⏳ Deferred | Do not implement until zero-domain / light-VPS constraints are lifted. |
| — | R5.5–R5.7 | Anchor userspace rate limiter activation (`SessionLimiter`) | ⏳ Staged | Use Linux `tc` / `wondershaper` on VPS until `iroh-blobs` exposes per-stream hooks. |

---

## Repo Layout (High-Level)

| Path | Purpose |
|---|---|
| `.agents/rules/` | Always-on invariants & glob-scoped Rust/Frontend rules |
| `.agents/skills/` | On-demand runbooks & slash commands (`/verify-and-bump`, `/scoped-audit`) |
| `src-tauri/src/p2p/` | Iroh engine, identity, relay, rendezvous, LAN discovery, network profile, sync, bandwidth |
| `src-tauri/src/storage/` | SQLite DB, blob tracker, eviction, scarcity, hosting worker, metadata stripper, path utils, pruning |
| `src-tauri/src/commands/` | Tauri IPC commands (files, peers, storage, backups/updater, diagnostics) |
| `src-tauri/src/bin/anchor.rs` | Headless anchor daemon (+ `docker/` deployment configs) |
| `src/` | React 19 + TypeScript + Vite 6 + Tailwind v4 UI (`Explorer/`, `Viewers/`, `Modals/`, `Onboarding/`, `Settings/`, `Footer/`, `ui/`) |
| `docs/` | Deferred Phase 3 spec & dated security audit reports (`docs/archive/` excluded from default context) |
| `.github/workflows/build.yml` | SHA-pinned multi-platform CI & release workflow |
