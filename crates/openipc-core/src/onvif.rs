use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::entities::CameraCredentials;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnvifEndpoint {
    pub device_service_uri: Url,
    pub credentials: Option<CameraCredentials>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnvifCapabilities {
    pub media_service_uri: Option<Url>,
    pub ptz_service_uri: Option<Url>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct OnvifDeviceInfo {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub firmware_version: Option<String>,
    pub serial_number: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaProfile {
    pub token: String,
    pub name: String,
    pub ptz_configuration_token: Option<String>,
    pub has_audio_in: bool,
    pub has_audio_out: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct PtzVelocity {
    pub pan_x: f32,
    pub tilt_y: f32,
    pub zoom: f32,
}

impl PtzVelocity {
    pub const ZERO: Self = Self {
        pan_x: 0.0,
        tilt_y: 0.0,
        zoom: 0.0,
    };

    pub fn clamped(self) -> Self {
        Self {
            pan_x: self.pan_x.clamp(-1.0, 1.0),
            tilt_y: self.tilt_y.clamp(-1.0, 1.0),
            zoom: self.zoom.clamp(-1.0, 1.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PtzRange {
    pub min: f32,
    pub max: f32,
}

impl Default for PtzRange {
    fn default() -> Self {
        Self::NORMALIZED
    }
}

impl PtzRange {
    pub const NORMALIZED: Self = Self {
        min: -1.0,
        max: 1.0,
    };

    /// Scales a normalized `[-1, 1]` step into the camera's declared translation space.
    pub fn scale_translation(self, unit_step: f32) -> f32 {
        if unit_step == 0.0 {
            return 0.0;
        }
        let span = (self.max - self.min).abs() / 2.0;
        let scaled = unit_step * span;
        scaled.clamp(self.min, self.max)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PtzCapabilities {
    pub supports_continuous_pan_tilt: bool,
    pub supports_continuous_zoom: bool,
    pub supports_relative_pan_tilt: bool,
    pub supports_relative_zoom: bool,
    pub supports_absolute: bool,
    pub supports_home: bool,
    pub supports_set_home: bool,
    pub supports_move_status: bool,
    pub relative_is_field_of_view: bool,
    pub relative_pan: PtzRange,
    pub relative_tilt: PtzRange,
    pub relative_zoom: PtzRange,
    pub absolute_zoom: PtzRange,
}

impl Default for PtzCapabilities {
    fn default() -> Self {
        Self {
            supports_continuous_pan_tilt: true,
            supports_continuous_zoom: true,
            supports_relative_pan_tilt: false,
            supports_relative_zoom: false,
            supports_absolute: false,
            supports_home: false,
            supports_set_home: false,
            supports_move_status: false,
            relative_is_field_of_view: false,
            relative_pan: PtzRange::NORMALIZED,
            relative_tilt: PtzRange::NORMALIZED,
            relative_zoom: PtzRange::NORMALIZED,
            absolute_zoom: PtzRange::NORMALIZED,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtzPreset {
    pub token: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PtzMoveState {
    Idle,
    Moving,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PtzStatus {
    pub pan: f32,
    pub tilt: f32,
    pub zoom: f32,
    pub pan_tilt_state: PtzMoveState,
    pub zoom_state: PtzMoveState,
    pub utc_time: Option<DateTime<Utc>>,
}

/// Unauthenticated ONVIF device probe signature (`GetSystemDateAndTime`).
pub struct OnvifProbeSignature;

impl OnvifProbeSignature {
    pub const CONTENT_TYPE: &'static str = "application/soap+xml; charset=utf-8";
    pub const DEVICE_SERVICE_PATH: &'static str = "/onvif/device_service";
    pub const REQUEST_ENVELOPE: &'static str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\">\
         <s:Body><GetSystemDateAndTime xmlns=\"http://www.onvif.org/ver10/device/wsdl\"/></s:Body>\
         </s:Envelope>";

    pub fn looks_like_onvif(body: &str) -> bool {
        body.to_ascii_lowercase().contains("onvif.org")
    }
}

/// Repairs UTF-8 strings that were mis-decoded as Latin-1 by older camera firmwares.
pub fn repair_mojibake(input: &str) -> String {
    if input.is_ascii() {
        return input.to_string();
    }
    let bytes: Option<Vec<u8>> = input.chars().map(|c| u8::try_from(c as u32).ok()).collect();
    if let Some(raw) = bytes {
        if let Ok(utf8) = String::from_utf8(raw) {
            return utf8;
        }
    }
    input.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_onvif_namespace_even_on_faults() {
        assert!(OnvifProbeSignature::looks_like_onvif(
            "<s:Fault xmlns:ter=\"http://www.onvif.org/ver10/error\"/>"
        ));
        assert!(!OnvifProbeSignature::looks_like_onvif(
            "<html><body>Router</body></html>"
        ));
    }

    #[test]
    fn repairs_latin1_utf8_mojibake() {
        let broken: String = "Ð\u{9f}Ñ\u{80}Ð¸Ð²ÐµÑ\u{82}".into();
        assert_eq!(repair_mojibake(&broken), "Привет");
    }
}
