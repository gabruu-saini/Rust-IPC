# Rust-IPC

A pure-Rust rewrite of [OpenIPC/viewer](https://github.com/OpenIPC/viewer) — cross-platform desktop IP camera viewer, OpenIPC Majestic & ONVIF controller, RTSP pipeline, and self-hosted Axum web console.

## Workspace Architecture

```
crates/
  openipc-core/      Domain entities, ONVIF/Majestic models, digital zoom math, status policy, traits
  openipc-infra/     SQLite migrations & repositories, AES-256-GCM secrets store, TCP probe, user settings
  openipc-devices/   OpenIPC Majestic HTTP client, SOAP 1.2/1.1 ONVIF + PTZ, WS-Discovery, mDNS, subnet sweep, SSH
  openipc-video/     Pure-Rust RTSP/SDP prober, FFmpeg MJPEG/MP4 pipeline, live session & snapshot managers
  openipc-web/       Axum REST + WebSocket API, RBAC/session auth, embedded self-hosted Web Console SPA
  openipc-desktop/   Native egui (eframe) Desktop GUI, --server-only web host, and CLI subcommands (`rust-ipc`)
```

## Features

- **Live Multi-Camera Grid (Desktop & Web):** 1×1 through 5×5 tabbed grid layouts, Auto SD/HD policy, Live RTSP (via FFmpeg) or low-overhead HTTP Stills mode (`image.jpg`), and exponential reconnect backoff.
- **Single Camera View & Digital Zoom:** 1×–8× cursor-anchored zoom, click-drag pan, and minimap viewport overlay.
- **ONVIF Discovery & PTZ Control:** SOAP 1.2 with automatic SOAP 1.1 fallback, WS-UsernameToken PasswordDigest with camera clock-offset caching, HTTP Basic/Digest auth, directional step pad, home position, and PTZ presets.
- **OpenIPC Majestic Integration:** Fingerprint ping, `info.json` / `config.json` read-modify-write schema editor with restart warnings, raw JSON editor, Day/Night/Auto IR-cut toggle, and Prometheus `/metrics` parser.
- **Network Camera Discovery:** Concurrent ONVIF WS-Discovery (`239.255.255.250:3702`), mDNS (`224.0.0.251:5353`), and opt-in TCP + OpenIPC/ONVIF subnet sweep with CIDR/range parsing (`IpRange`).
- **Persistence & Security:** SQLite schema compatible with OpenIPC Viewer (Groups, Cameras, Layouts, LayoutTiles, Recordings, Events, Snapshots) + AES-256-GCM encrypted camera credentials (`secrets.bin`).
- **Self-Hosted Web Console (`--server-only`):** Headless Axum HTTP + WebSocket server with PBKDF2-salted accounts, per-user permissions & camera subsets, Origin CSRF protection, login rate limiting, and an embedded responsive browser UI.

## Quick Start

### Build & Run Desktop GUI

```bash
cargo run --bin rust-ipc
```

> **Runtime notes:**
> - **Stills / HTTP mode** (`image.jpg` polling), **ONVIF**, **Majestic**, **Discovery**, and the **Web Console** work out of the box with zero external runtime dependencies.
> - **Live RTSP video decoding and MP4 recording** (`-c:v copy`) automatically use `ffmpeg` when `ffmpeg` is available on `PATH` or configured in *Settings*.

### Run Headless Self-Hosted Web Console (`--server-only`)

```bash
# Optional: specify initial admin password (otherwise a random one is generated on first launch)
export OPENIPC_WEB_ADMIN_PASSWORD="choose-a-strong-password"

cargo run --bin rust-ipc -- --server-only --lan --port 8787
# Open http://localhost:8787 (or http://<lan-ip>:8787)
```

### CLI Subcommands

```bash
# Discover OpenIPC / ONVIF / RTSP cameras on your LAN
cargo run --bin rust-ipc -- discover --sweep --range 192.168.1.0/24

# Auto-probe a camera or pasted rtsp:// URI
cargo run --bin rust-ipc -- probe 192.168.1.10 --username root --password 12345

# Inspect or switch Majestic night mode
cargo run --bin rust-ipc -- majestic 192.168.1.10 get
cargo run --bin rust-ipc -- majestic 192.168.1.10 night auto
cargo run --bin rust-ipc -- majestic 192.168.1.10 metrics
```

## Testing & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

MIT
