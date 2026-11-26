use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

pub type CameraId = Uuid;
pub type GroupId = i64;
pub type LayoutId = i64;
pub type RecordingId = Uuid;
pub type EventId = Uuid;
pub type SnapshotId = Uuid;

/// Credentials associated with a camera (stored in the secrets store, never persisted in plaintext SQL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraCredentials {
    pub username: String,
    pub password: String,
}

impl CameraCredentials {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }
}

/// Per-camera stream quality override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StreamQualityOverride {
    #[default]
    Auto = 0,
    AlwaysHd = 1,
    AlwaysSd = 2,
}

impl StreamQualityOverride {
    pub fn from_i32(val: i32) -> Self {
        match val {
            1 => Self::AlwaysHd,
            2 => Self::AlwaysSd,
            _ => Self::Auto,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Per-camera local AI object detection settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsSettings {
    pub enabled: bool,
    /// Optional list of COCO class IDs to keep. Empty = all classes.
    pub classes: Vec<u16>,
    pub threshold: f32,
    pub fps: u32,
    pub auto_record: bool,
    pub post_event_seconds: u32,
}

impl Default for AnalyticsSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            classes: Vec::new(),
            threshold: 0.5,
            fps: 3,
            auto_record: false,
            post_event_seconds: 15,
        }
    }
}

impl AnalyticsSettings {
    pub fn classes_csv(&self) -> Option<String> {
        if self.classes.is_empty() {
            None
        } else {
            Some(
                self.classes
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            )
        }
    }

    pub fn parse_classes_csv(csv: Option<&str>) -> Vec<u16> {
        csv.unwrap_or_default()
            .split(',')
            .filter_map(|part| part.trim().parse::<u16>().ok())
            .collect()
    }
}

/// Persisted IP camera entity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Camera {
    pub id: CameraId,
    pub group_id: Option<GroupId>,
    pub name: String,
    pub host: String,
    pub onvif_port: Option<u16>,
    pub http_port: u16,
    pub rtsp_main_uri: Url,
    pub rtsp_sub_uri: Option<Url>,
    pub username_ref: Option<String>,
    pub password_ref: Option<String>,
    pub onvif_enabled: bool,
    pub onvif_profile_token: Option<String>,
    pub chip_model: Option<String>,
    pub firmware_version: Option<String>,
    pub included_in_grid: bool,
    pub has_ptz: bool,
    pub is_majestic: bool,
    pub sort_order: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub stream_quality_override: StreamQualityOverride,
    pub ssh_port: Option<u16>,
    pub analytics: AnalyticsSettings,
    pub has_audio_in: bool,
    pub has_audio_out: bool,
}

impl Camera {
    pub fn ssh_port_or_default(&self) -> u16 {
        self.ssh_port.unwrap_or(22)
    }

    pub fn web_interface_url(&self) -> String {
        if self.http_port == 80 {
            format!("http://{}", self.host)
        } else {
            format!("http://{}:{}", self.host, self.http_port)
        }
    }

    pub fn majestic_base_url(&self) -> Result<Url, url::ParseError> {
        Url::parse(&self.web_interface_url())
    }

    pub fn onvif_device_url(&self) -> Option<Url> {
        if !self.onvif_enabled {
            return None;
        }
        let port = self.onvif_port.unwrap_or(self.http_port);
        Url::parse(&format!(
            "http://{}:{}/onvif/device_service",
            self.host, port
        ))
        .ok()
    }
}

/// Request to add a new camera.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewCameraRequest {
    pub group_id: Option<GroupId>,
    pub name: String,
    pub host: String,
    pub onvif_port: Option<u16>,
    pub http_port: u16,
    pub rtsp_main_uri: Url,
    pub rtsp_sub_uri: Option<Url>,
    pub credentials: Option<CameraCredentials>,
    pub onvif_enabled: bool,
    pub onvif_profile_token: Option<String>,
    pub chip_model: Option<String>,
    pub firmware_version: Option<String>,
    pub included_in_grid: bool,
    pub has_ptz: bool,
    pub is_majestic: bool,
    pub ssh_port: Option<u16>,
    pub stream_quality_override: StreamQualityOverride,
    pub analytics: AnalyticsSettings,
    pub has_audio_in: bool,
    pub has_audio_out: bool,
}

/// Request to update an existing camera.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCameraRequest {
    pub group_id: Option<GroupId>,
    pub name: String,
    pub host: String,
    pub onvif_port: Option<u16>,
    pub http_port: u16,
    pub rtsp_main_uri: Url,
    pub rtsp_sub_uri: Option<Url>,
    pub credentials: Option<CameraCredentials>,
    pub clear_credentials: bool,
    pub onvif_enabled: bool,
    pub onvif_profile_token: Option<String>,
    pub chip_model: Option<String>,
    pub firmware_version: Option<String>,
    pub included_in_grid: bool,
    pub has_ptz: bool,
    pub is_majestic: bool,
    pub sort_order: i32,
    pub ssh_port: Option<u16>,
    pub stream_quality_override: StreamQualityOverride,
    pub analytics: AnalyticsSettings,
    pub has_audio_in: bool,
    pub has_audio_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraGroup {
    pub id: GroupId,
    pub name: String,
    pub sort_order: i32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridLayout {
    pub id: LayoutId,
    pub name: String,
    pub grid_size: i32,
    pub sort_order: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutTile {
    pub layout_id: LayoutId,
    pub camera_id: CameraId,
    pub position: i32,
}

/// Result of splitting a pasted `rtsp://user:pass@host:554/stream=0` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRtspUri {
    pub clean_uri: Url,
    pub host: String,
    pub port: u16,
    pub credentials: Option<CameraCredentials>,
}

/// Splits embedded userinfo out of an RTSP URL so secrets can be stored safely.
pub fn parse_rtsp_link(input: &str) -> Result<ParsedRtspUri, url::ParseError> {
    let mut uri = Url::parse(input.trim())?;
    let host = uri.host_str().unwrap_or_default().to_string();
    let port = uri.port().unwrap_or(554);
    let username = uri.username().to_string();
    let password = uri.password().unwrap_or_default().to_string();
    let credentials = if username.is_empty() {
        None
    } else {
        Some(CameraCredentials::new(username, password))
    };
    let _ = uri.set_username("");
    let _ = uri.set_password(None);
    Ok(ParsedRtspUri {
        clean_uri: uri,
        host,
        port,
        credentials,
    })
}

/// Builds an RTSP URL with credentials embedded for media players / ffmpeg.
pub fn inject_rtsp_credentials(uri: &Url, creds: Option<&CameraCredentials>) -> Url {
    let mut out = uri.clone();
    if let Some(c) = creds {
        if !c.username.is_empty() && out.username().is_empty() {
            let _ = out.set_username(&c.username);
            if !c.password.is_empty() {
                let _ = out.set_password(Some(&c.password));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_rtsp_credentials_cleanly() {
        let parsed = parse_rtsp_link("rtsp://root:12345@192.168.1.10:554/stream=0").unwrap();
        assert_eq!(parsed.host, "192.168.1.10");
        assert_eq!(parsed.port, 554);
        assert_eq!(
            parsed.clean_uri.as_str(),
            "rtsp://192.168.1.10:554/stream=0"
        );
        assert_eq!(
            parsed.credentials,
            Some(CameraCredentials::new("root", "12345"))
        );
    }

    #[test]
    fn injects_rtsp_credentials_without_overwriting_existing() {
        let base = Url::parse("rtsp://192.168.1.10/stream=0").unwrap();
        let creds = CameraCredentials::new("admin", "secret");
        assert_eq!(
            inject_rtsp_credentials(&base, Some(&creds)).as_str(),
            "rtsp://admin:secret@192.168.1.10/stream=0"
        );
    }
}
