use std::path::Path;

use openipc_core::video::RtspTransport;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StartPage {
    #[default]
    LiveGrid,
    Library,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSettings {
    pub theme: ThemeMode,
    pub start_page: StartPage,
    pub auto_sd_hd: bool,
    pub stills_mode: bool,
    pub rtsp_transport: RtspTransport,
    pub preferred_network_interface: Option<String>,
    pub ffmpeg_path: Option<String>,
    pub web_server_port: u16,
    pub web_server_lan: bool,
    pub stills_poll_interval_ms: u64,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            start_page: StartPage::LiveGrid,
            auto_sd_hd: true,
            stills_mode: false,
            rtsp_transport: RtspTransport::Tcp,
            preferred_network_interface: None,
            ffmpeg_path: None,
            web_server_port: 8787,
            web_server_lan: false,
            stills_poll_interval_ms: 1500,
        }
    }
}

impl UserSettings {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, raw)
    }
}
