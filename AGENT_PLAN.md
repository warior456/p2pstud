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

- **Current Version:** `v0.3.3`
- **Last Completed Milestone:** `v0.3.3` — Audited all 19 open PRs, rejected 6 unsafe/stale/invariant-breaking PRs (`#119`, `#128`, `#141`, `#167`, `#171`, `#176`), and squash-merged + hardened 13 PRs (`#168`, `#169`, `#170`, `#172`, `#173`, `#174`, `#175`, `#177`, `#178`, `#179`, `#180`, `#181`, `#182`): gated native OS drag-and-drop (`set_native_drop_enabled` + 256-item batch cap + modal/view gating) with bounded 512 MB raw binary IPC fallback (`#182`), shared `PassphraseInput` / live export validation / legacy catalog-only restore / `RestartRequiredBanner` & unified `restart_app` with `IrohEngine` + `FsStore` shutdown before WAL checkpoint + F-10 TTL-preserving export re-approval (`#181`), dead P2P export cleanup + `is_discovery_allowed` stub removal resolving `R2.16` (`#180`), `peer_cmds`/`engine`/`sync`/`blob_tracker`/`backup_cmds`/`lib` refactors & offline security tests (`#172`, `#173`, `#174`, `#175`, `#177`, `#178`, `#179`), frontend workflow consolidation (`#169`), async race-guard Vitest regressions (`#170`), canonical `lucide-react` icon names (`#168`), `FIVE_YEARS_SECS` wiring in `scarcity.rs`, and CI/concurrency test flake fixes; see [CHANGELOG.md](./CHANGELOG.md).
- **Build & Test Baseline:** Verified locally (`cargo check --locked --workspace`, `cargo clippy --locked --workspace --all-targets --features integration -- -D warnings` with 0 warnings, `cargo test --locked --workspace --features integration` — 414 passed / 0 failed, `npm run test -- --run` — 51 files / 409 passed / 0 failed, and `npm run build`).
- **Next Action:** Prioritize Signed Peer Exchange (`R2.12`) and Anchor-based rendezvous (`R2.13`) to reduce reliance on public `ntfy` servers.

---

## Active / Next Tasks

| Priority | Req ID | Task | Status | Notes |
|---|---|---|---|---|
| **High** | R25.1 | Resolve GitHub Dependabot alert `#20` & `T7-04` supply-chain upgrades | ✅ Done | Completed via `#133` (`rusqlite` `0.41.1`, Rust MSRV `1.89`) and `#134` (`docker/Dockerfile` digest pinning, `--locked` CI builds, `.github/workflows/audit.yml` for `npm audit` + `cargo audit`). |
| **High** | R2.12 | Signed Peer Exchange (PEX) in `SyncMessage` (`sync.rs`) | 📋 Planned | Exchange bounded, signed active-peer tickets during QUIC catalog sync so discovering any single peer reveals the rest of the swarm without relying on `ntfy`. |
| **High** | R2.13 | Anchor-based rendezvous over QUIC/443 or HTTPS (`anchor.rs`) | 📋 Planned | Add an authenticated peer-introducer endpoint to the anchor daemon to drop public `ntfy` dependency, 4096-byte payload limits, and public spam/flooding. |
| **Medium** | R2.14 | Invite links / QR codes for private study groups | 📋 Planned | Bundle passphrase + 1–2 online peer/anchor tickets for zero-config onboarding (paired with PEX). |
| **Medium** | R2.16 | Wire or remove dead `is_discovery_allowed` stub (`network_profile.rs`) | ✅ Done | Removed dead DHT/mDNS stub in `v0.3.3` (`#180`) and replaced unit tests with actual `resolve_network_profile` + `is_campus_stealth_active()` assertions. |
| **Medium** | R2.17 | Migrate `derive_sync_alpn` (`sync.rs`) to Argon2id master key | 📋 Planned | Currently uses single-round BLAKE3 (`p2pstud-net-secret:{trimmed}`); reuse cached Argon2id master key from `rendezvous.rs` in the next planned protocol bump. |
| **Medium** | R25.2 | Default-off / experimental warning for open-swarm mode | 📋 Planned | Steer users toward invite-only private swarms until Phase 3 institutional identity exists to resist open-swarm Sybil/abuse risks. |
| **Medium** | R25.3 | Real-world soak testing, RAM check & parser fuzzing | 📋 Planned | Test on real `eduroam`/campus Wi-Fi, verify end-to-end Windows/Linux auto-update, measure ≤ 120 MB idle RAM under load, and add `cargo-fuzz` targets (sync, ZIP, EXIF, announcement). |
| **Low** | R2.15 | Optional Mainline DHT (BEP 44 / `pkarr`) discovery | 📋 Planned | **Trusted networks only** (strictly disabled on Campus stealth) for zero-server fallback when `ntfy` and anchors are unavailable. |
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
