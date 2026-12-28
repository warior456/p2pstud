---
trigger: always_on
---

# Core Project Invariants (`p2pstud`)

## 1. Context Exclusions
- **NEVER** read `Cargo.lock`, `package-lock.json`, `target/`, `node_modules/`, or `docs/archive/` unless explicitly requested by the user.

## 2. Versioning
- Every change that fixes a bug, regression, defect, or broken functionality **must** increment the patch version (`x.x.Z`) in lockstep across:
  - `package.json`
  - `src-tauri/Cargo.toml`
  - `src-tauri/tauri.conf.json`
  - `Cargo.lock` (refresh via `cargo update --workspace --offline`)
  - `package-lock.json` (refresh via `npm install --package-lock-only`)
- Docs-only or agent-config-only changes do **not** bump the version.

## 3. Campus Stealth & Anti-IDS Invariants
- Keep `PortmapperConfig::Disabled` on all Iroh endpoint builders (no UPnP SSDP `239.255.255.250:1900` or NAT-PMP `224.0.0.1:5351`).
- Never send UDP/TCP diagnostic probes to suspicious or non-standard ports (v0.1.21 port `12345` NetBus IDS incident — use standard DNS `1.1.1.1:53` or HTTPS `443`).
- Suppress subnet UDP broadcasts (`255.255.255.255:27888`) on Campus SSIDs (`eduroam`, `kuleuven`, `campus`, `kotnet`, `student`, `associatie`); force `AddrFilter::relay_only()` and TLS 443 relay fallback (`https://euc1-1.relay.n0.iroh.link/`).

## 4. Public Safety Invariants (`v0.1.51`–`v0.1.66`)
- **Least-privilege Tauri capabilities:** Never re-add raw `shell:default` or `fs:default` to `src-tauri/capabilities/default.json`.
- **Materialized file safety:** Attach Windows Mark-of-the-Web (`Zone.Identifier` ZoneId=3) on export/download/open; reject RTLO/Bidi characters (`U+202A`–`U+202E`, `U+2066`–`U+2069`); block direct execution of executables, macros, web code, and magic-byte masqueraded binaries (`MZ`, ELF, Mach-O).
- **Zero-trust & content defense:** Preserve `auto_host_public_files` guard (no blind public auto-fill), local `blocked_blobs` blocklist + physical disk wipe, lossless JPEG/PNG EXIF stripping (`metadata_stripper.rs`), ZIP bomb guards (10k entries, >100:1 ratio, `.take()` bounds), and strict CSP in `tauri.conf.json`.

## 5. Deferred & Staged Architecture
- `docs/KULEUVEN_AUTH_SPEC.md` is **Phase 3 Deferred** — do not implement (constrained by zero-domain / light-VPS design).
- VPS blob egress caps are enforced at the OS level via Linux `tc` / `wondershaper` (dead `SessionLimiter` removed from `src-tauri/src/bin/anchor.rs`).
- `--no-relay` is the default zero-domain anchor mode (uses public EU relay fallback).
