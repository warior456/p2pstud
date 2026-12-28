# P2P Campus Workspace (`p2pstud`)

A free, lightweight desktop app for sharing lecture slides, notes, and study materials directly with classmates—built to work smoothly even on strict university Wi-Fi like **Eduroam**.

Available for **Windows** (10 & 11), **macOS**, and **Linux** (Ubuntu, Debian, Fedora, Arch, and more).

---

## 💡 How It Works (In Simple Terms)

1. **Shared directly between students:** Instead of relying on a single slow cloud drive or paid subscription, everyone using the app shares a small, configurable slice of disk space (default: **5 GB**) to help pass course files to classmates at fast speeds.
2. **Works on campus Wi-Fi:** University networks often block normal file-sharing apps. `p2pstud` automatically routes around campus firewalls and Eduroam restrictions so downloads just work.
3. **Read and edit inside the app:** View PDF slide decks and read or edit Markdown study notes right inside the app—no extra software required.
4. **Smart storage & offline pinning:** When your storage limit fills up, older files you haven't opened recently are automatically cleared to make room. Right-click any important file and **Pin** it to keep it offline permanently.
5. **Always-on backup (optional):** Classes can also run a cheap background server ("Anchor Node") so files stay available even when everyone's laptop is closed.

---

## 📥 How to Download & Install

You do **not** need a GitHub account or any coding knowledge to install `p2pstud`.

1. Open the **[Latest Release page](https://github.com/warior456/p2pstud/releases/latest)**.
2. Scroll down to the **Assets** section at the bottom of the page (click **Assets** if it is collapsed).
3. Download and run the installer for your computer:

### Windows (10 & 11)
- Download the file ending in **`-setup.exe`** (for example, `p2pstud_0.2.0_x64-setup.exe`).
- Double-click the downloaded file to install.
- **If Windows shows a blue "Windows protected your PC" popup:** This happens because `p2pstud` is a free, open-source project without a paid Microsoft signing certificate. Click **More info**, then click **Run anyway**.

### macOS
- Download the file ending in **`.dmg`**.
- Open the `.dmg` file and drag **p2pstud** into your **Applications** folder.
- **If macOS says the app cannot be opened (unidentified developer):** Open **Applications**, right-click **p2pstud**, choose **Open**, and click **Open** in the confirmation dialog.

### Linux
- **Ubuntu / Debian / Mint:** Download the **`.deb`** file and double-click it to install, or run:
  ```bash
  sudo apt install ./p2pstud_*.deb
  ```
- **Fedora / Arch / Other Distros:** Download the **`.AppImage`** file, make it executable (`chmod +x p2pstud_*.AppImage` or right-click → *Properties* → *Allow executing file as program*), and double-click to run.

Once installed, open **p2pstud**—it minimizes to your system tray when closed so you can keep helping classmates download files in the background (you can quit completely anytime from the tray icon).

---

## 🚀 Key Features

- **Host-to-Play Cooperative Storage**: Dedicate a configurable quota (default 5 GB, up to Full Mirror) to seed course files to classmates at LAN speeds.
- **Campus NAT / Firewall Traversal**: Uses embedded **Iroh** with QUIC hole punching and automatic TLS port 443 relay fallback for restrictive Wi-Fi networks.
- **Verified File Integrity**: Every file and chunk is automatically verified with BLAKE3 hashes via `iroh-blobs`.
- **Smart LRU Cache Eviction**: Automatically clears oldest unpinned files when usage exceeds 90% until it drops below 80%.
- **Pin for Offline**: Keep essential slide decks and assignments offline and exempt from automatic cleanup.
- **Built-in Slide & Note Viewers**: Embedded PDF reader and Markdown editor with live preview.
- **System Tray Persistence**: Runs quietly in the background tray after closing the window.

---

## 🔒 Security & Privacy

- **Least-Privilege App Sandbox**: Built with Tauri v2 using minimal permissions (no unrestricted shell/filesystem access from the UI) and a strict Content Security Policy (CSP).
- **Safe File Handling**: Blocks path traversal and Unicode filename spoofing (RTLO/Bidi), guards against ZIP bombs, locks out executable/macro masquerading, strips JPEG/PNG EXIF metadata losslessly, and applies Windows Mark-of-the-Web (`Zone.Identifier`) to downloaded files.
- **Campus-Friendly Networking**: Disables UPnP/NAT-PMP (`PortmapperConfig::Disabled`), uses TLS 443 relay camouflage on campus SSIDs, and requires opt-in before auto-hosting files on public swarms.
- **Local Blocklist & Cryptographic Identity**: Supports local content blocking with physical disk wipe; Ed25519 keys are stored with owner-only file permissions; private swarms use Argon2id-derived keys and `v3` channel-separated signatures.
- **Discovery & Transport Note**: Best suited for **private invite/passphrase study groups**. Automated internet discovery currently uses three public HTTPS `ntfy` rendezvous servers (`ntfy.tedomum.fr`, `ntfy.adminforge.de`, `ntfy.sh`) or a custom `rendezvous_url` (plus LAN UDP broadcast on Trusted networks and optional `bootstrap_peer`/anchor). Iroh's relay (`euc1-1.relay.n0.iroh.link`) forwards encrypted QUIC traffic when direct UDP is unavailable or suppressed on campus Wi-Fi. No BitTorrent DHT is used on Campus networks. Open-swarm mode should be treated as experimental until institutional identity is implemented.

---

## 🛠️ For Developers & Self-Hosters

### Tech Stack
- **Desktop Shell**: Tauri v2 (Rust backend, React 19 + Vite + TypeScript frontend)
- **P2P Layer**: Embedded `iroh` 1.4, `iroh-blobs`, `iroh-relay`, `iroh-tickets`, `argon2` (EU relay default: `euc1-1.relay.n0.iroh.link`)
- **Local DB**: Embedded SQLite (`rusqlite` with bundled SQLite)
- **Frontend**: React 19, TailwindCSS v4, Lucide Icons, PDF.js, Marked, DOMPurify
- **Anchor Daemon**: Standalone Rust binary with optional Docker Compose setup

### Prerequisites
- [Node.js](https://nodejs.org/) (v22+)
- [Rust](https://rustup.rs/) (v1.77+)
- **Windows:** Visual Studio C++ Build Tools
- **Linux:** WebKitGTK and AppIndicator system libraries:
  - **Ubuntu / Debian / Mint:**
    ```bash
    sudo apt-get update
    sudo apt-get install -y libwebkit2gtk-4.1-dev build-essential curl wget file \
        libssl-dev libayatana-appindicator3-dev librsvg2-dev
    ```
  - **Fedora / RHEL:**
    ```bash
    sudo dnf install -y webkit2gtk4.1-devel openssl-devel libappindicator-gtk3-devel \
        librsvg2-devel @development-tools
    ```
  - **Arch Linux / Manjaro:**
    ```bash
    sudo pacman -S --needed webkit2gtk-4.1 base-devel openssl libayatana-appindicator librsvg
    ```

### Local Development & Testing
```bash
# Install frontend dependencies
npm install

# Run in development mode (Vite + Tauri)
npm run tauri dev

# Run Rust tests
cargo test --workspace

# Run frontend tests (Vitest + Testing Library)
npm run test

# Build native installers (output in target/release/bundle/)
npm run tauri build
```

---

## ⚓ Headless Anchor Node Deployment (Linux VPS)

An anchor node persists 100% of workspace files with zero LRU eviction and keeps files available 24/7.

### Zero-Domain / Lightweight Mode (Recommended for $3–5/mo VPS)
No domain name, DNS records, or TLS certificates are required. The anchor connects via the public Iroh Western Europe relay cluster.

#### Option A: Native Binary (`systemd`)
```bash
# 1. Build and install the anchor binary
cargo build --release --bin anchor
sudo cp target/release/anchor /usr/local/bin/

# 2. Install and start the systemd service
sudo useradd -r -s /bin/false p2pstud || true
sudo mkdir -p /var/lib/p2pstud && sudo chown p2pstud:p2pstud /var/lib/p2pstud
sudo cp docker/p2pstud-anchor.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now p2pstud-anchor

# 3. View your anchor's public Node ID
journalctl -u p2pstud-anchor | grep "Node identity loaded"
```

#### Option B: Docker Compose
```bash
cd docker
docker compose up -d

# View your anchor's public Node ID
docker compose logs | grep "Node identity loaded"
```

### Bandwidth Throttling on Light VPS Instances
VPS operators needing hard kernel-level egress limits can use `wondershaper` / `tc`:
```bash
# Cap outbound bandwidth to 2 MB/s (16 Mbit/s) on eth0
sudo wondershaper eth0 102400 16384
# Clear limits: sudo wondershaper clear eth0
```

### Private Relay Behind a TLS Reverse Proxy (Optional — requires domain)
Terminate TLS in a reverse proxy (Caddy/nginx) on port 443 and forward to the embedded HTTP relay on localhost:
```bash
anchor --data-dir /var/lib/p2pstud --relay-port 8443 --relay-bind-addr 127.0.0.1 --allow-insecure-http-relay
```
