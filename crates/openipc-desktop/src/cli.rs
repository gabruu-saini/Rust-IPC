use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "rust-ipc",
    version,
    about = "Rust-IPC — Rust implementation of OpenIPC Viewer"
)]
pub struct Cli {
    /// Run headless as a self-hosted web console server (no desktop GUI)
    #[arg(long)]
    pub server_only: bool,

    /// Bind web server to 0.0.0.0 (LAN reachable) instead of localhost only
    #[arg(long)]
    pub lan: bool,

    /// Web server HTTP port (default: 8787)
    #[arg(long, default_value_t = 8787)]
    pub port: u16,

    /// Override AppData storage directory
    #[arg(long)]
    pub data_dir: Option<std::path::PathBuf>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Discover OpenIPC, ONVIF, and RTSP cameras on the local network
    Discover {
        /// Enable active TCP + Majestic/ONVIF subnet sweep
        #[arg(long)]
        sweep: bool,
        /// Optional IPv4 range (e.g. 192.168.1.0/24 or 192.168.1.10-100)
        #[arg(long)]
        range: Option<String>,
        /// Scan timeout in seconds
        #[arg(long, default_value_t = 3)]
        timeout: u64,
    },
    /// Probe an IP camera or rtsp:// URL for OpenIPC Majestic, ONVIF, and SDP metadata
    Probe {
        /// Camera IP/hostname or rtsp:// URL
        target: String,
        #[arg(long)]
        http_port: Option<u16>,
        #[arg(long)]
        onvif_port: Option<u16>,
        #[arg(long)]
        username: Option<String>,
        #[arg(long)]
        password: Option<String>,
    },
    /// Inspect or update OpenIPC Majestic configuration over HTTP
    Majestic {
        /// Camera host/IP
        host: String,
        #[arg(long, default_value_t = 80)]
        port: u16,
        #[arg(long)]
        username: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[command(subcommand)]
        action: MajesticAction,
    },
}

#[derive(Subcommand, Debug)]
pub enum MajesticAction {
    /// Print Majestic info.json and config.json
    Get,
    /// Switch night mode (day | night | auto)
    Night { mode: String },
    /// Print Prometheus /metrics samples
    Metrics,
}
