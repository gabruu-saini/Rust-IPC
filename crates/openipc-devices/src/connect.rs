use openipc_core::entities::{
    parse_rtsp_link, AnalyticsSettings, CameraCredentials, NewCameraRequest, StreamQualityOverride,
};
use openipc_core::onvif::OnvifEndpoint;
use openipc_core::traits::{MajesticClient, OnvifClient};
use openipc_core::CoreResult;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::majestic::MajesticHttpClient;
use crate::onvif::{OnvifHttpFingerprint, SoapOnvifClient};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoConnectResult {
    pub suggested_name: String,
    pub host: String,
    pub http_port: u16,
    pub onvif_port: Option<u16>,
    pub rtsp_main_uri: Url,
    pub rtsp_sub_uri: Option<Url>,
    pub is_majestic: bool,
    pub onvif_enabled: bool,
    pub onvif_profile_token: Option<String>,
    pub has_ptz: bool,
    pub has_audio_in: bool,
    pub has_audio_out: bool,
    pub chip_model: Option<String>,
    pub firmware_version: Option<String>,
    pub notes: Vec<String>,
}

/// Auto-probes a camera address (IP/host or pasted `rtsp://` link) for OpenIPC Majestic + ONVIF.
#[derive(Clone)]
pub struct CameraProbeService {
    majestic: MajesticHttpClient,
    onvif: SoapOnvifClient,
    onvif_fp: OnvifHttpFingerprint,
}

impl Default for CameraProbeService {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraProbeService {
    pub fn new() -> Self {
        Self {
            majestic: MajesticHttpClient::new(),
            onvif: SoapOnvifClient::new(),
            onvif_fp: OnvifHttpFingerprint::new(),
        }
    }

    pub async fn probe(
        &self,
        host_or_rtsp: &str,
        http_port: Option<u16>,
        onvif_port: Option<u16>,
        credentials: Option<CameraCredentials>,
    ) -> CoreResult<AutoConnectResult> {
        let mut notes = Vec::new();
        let (host, parsed_rtsp, parsed_creds) = if host_or_rtsp.trim().starts_with("rtsp://") {
            let parsed = parse_rtsp_link(host_or_rtsp).map_err(|e| {
                openipc_core::CoreError::InvalidArgument(format!("invalid RTSP URI: {e}"))
            })?;
            (
                parsed.host,
                Some(parsed.clean_uri),
                credentials.or(parsed.credentials),
            )
        } else {
            let host = host_or_rtsp
                .trim()
                .trim_start_matches("http://")
                .trim_start_matches("https://")
                .split('/')
                .next()
                .unwrap_or("")
                .to_string();
            (host, None, credentials)
        };

        let hp = http_port.unwrap_or(80);
        let mut is_majestic = false;
        let mut chip_model = None;
        let mut firmware_version = None;
        let mut suggested_name = format!("Camera ({host})");

        if let Ok(ep) = MajesticHttpClient::build_endpoint(&host, hp, parsed_creds.clone()) {
            if self.majestic.ping(&ep).await {
                is_majestic = true;
                notes.push("OpenIPC Majestic HTTP API detected".into());
                if let Ok(info) = self.majestic.get_info(&ep).await {
                    chip_model = info.chip_model.clone();
                    firmware_version = info.firmware_version.clone();
                    if let Some(m) = info.model.or(info.chip_model) {
                        suggested_name = format!("OpenIPC {m} ({host})");
                    } else {
                        suggested_name = format!("OpenIPC ({host})");
                    }
                }
            }
        }

        let candidate_onvif_port = onvif_port.unwrap_or(hp);
        let mut onvif_uri = self.onvif_fp.probe(&host, candidate_onvif_port).await;
        if onvif_uri.is_none() && onvif_port.is_none() && candidate_onvif_port != 8899 {
            onvif_uri = self.onvif_fp.probe(&host, 8899).await;
        }

        let mut onvif_enabled = false;
        let mut detected_onvif_port = onvif_port;
        let mut onvif_profile_token = None;
        let mut has_ptz = false;
        let mut has_audio_in = false;
        let mut has_audio_out = false;
        let mut rtsp_main_uri = parsed_rtsp.clone();
        let mut rtsp_sub_uri = None;

        if let Some(uri) = onvif_uri {
            onvif_enabled = true;
            detected_onvif_port = uri.port_or_known_default();
            notes.push(format!("ONVIF device service responded at {uri}"));

            let ep = OnvifEndpoint {
                device_service_uri: uri,
                credentials: parsed_creds,
            };
            if let Ok(info) = self.onvif.get_device_information(&ep).await {
                if chip_model.is_none() {
                    chip_model = info.model;
                }
                if firmware_version.is_none() {
                    firmware_version = info.firmware_version;
                }
            }
            if let Ok(profiles) = self.onvif.get_profiles(&ep).await {
                if let Some(first) = profiles.first() {
                    onvif_profile_token = Some(first.token.clone());
                    has_ptz = first.ptz_configuration_token.is_some();
                    has_audio_in = first.has_audio_in;
                    has_audio_out = first.has_audio_out;
                    if rtsp_main_uri.is_none() {
                        if let Ok(stream) = self.onvif.get_stream_uri(&ep, &first.token).await {
                            rtsp_main_uri = Some(stream);
                        }
                    }
                }
                if let Some(second) = profiles.get(1) {
                    if let Ok(sub) = self.onvif.get_stream_uri(&ep, &second.token).await {
                        rtsp_sub_uri = Some(sub);
                    }
                }
            }
        }

        let rtsp_main_uri = rtsp_main_uri.unwrap_or_else(|| {
            Url::parse(&format!("rtsp://{host}:554/stream=0")).expect("fallback rtsp uri")
        });
        if rtsp_sub_uri.is_none() && is_majestic {
            rtsp_sub_uri = Url::parse(&format!("rtsp://{host}:554/stream=1")).ok();
        }

        Ok(AutoConnectResult {
            suggested_name,
            host,
            http_port: hp,
            onvif_port: detected_onvif_port,
            rtsp_main_uri,
            rtsp_sub_uri,
            is_majestic,
            onvif_enabled,
            onvif_profile_token,
            has_ptz,
            has_audio_in,
            has_audio_out,
            chip_model,
            firmware_version,
            notes,
        })
    }

    pub fn to_new_camera_request(
        probe: AutoConnectResult,
        name_override: Option<String>,
        credentials: Option<CameraCredentials>,
    ) -> NewCameraRequest {
        NewCameraRequest {
            group_id: None,
            name: name_override
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(probe.suggested_name),
            host: probe.host,
            onvif_port: probe.onvif_port,
            http_port: probe.http_port,
            rtsp_main_uri: probe.rtsp_main_uri,
            rtsp_sub_uri: probe.rtsp_sub_uri,
            credentials,
            onvif_enabled: probe.onvif_enabled,
            onvif_profile_token: probe.onvif_profile_token,
            chip_model: probe.chip_model,
            firmware_version: probe.firmware_version,
            included_in_grid: true,
            has_ptz: probe.has_ptz,
            is_majestic: probe.is_majestic,
            ssh_port: Some(22),
            stream_quality_override: StreamQualityOverride::Auto,
            analytics: AnalyticsSettings::default(),
            has_audio_in: probe.has_audio_in,
            has_audio_out: probe.has_audio_out,
        }
    }
}
