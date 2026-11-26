use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::entities::StreamQualityOverride;
use crate::status::SessionState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamQuality {
    Main,
    Sub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RtspTransport {
    #[default]
    Tcp,
    Udp,
}

/// Auto SD/HD policy: multi-camera grids prefer substream; 1x1 fills use mainstream.
pub struct StreamQualityPolicy;

impl StreamQualityPolicy {
    pub fn for_grid(auto_sd_hd: bool, layout_size: i32) -> StreamQuality {
        if auto_sd_hd && layout_size == 1 {
            StreamQuality::Main
        } else {
            StreamQuality::Sub
        }
    }

    pub fn resolve(
        override_mode: StreamQualityOverride,
        auto_sd_hd: bool,
        layout_size: i32,
    ) -> StreamQuality {
        match override_mode {
            StreamQualityOverride::AlwaysHd => StreamQuality::Main,
            StreamQualityOverride::AlwaysSd => StreamQuality::Sub,
            StreamQualityOverride::Auto => Self::for_grid(auto_sd_hd, layout_size),
        }
    }
}

/// Exponential reconnect backoff capped at 30 seconds:
/// 1->1s, 2->2s, 3->4s, 4->8s, 5->16s, 6+->30s.
pub struct ReconnectBackoff;

impl ReconnectBackoff {
    pub const MAX_SECONDS: u64 = 30;

    pub fn delay(attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(5);
        let secs = (1u64 << shift).min(Self::MAX_SECONDS);
        Duration::from_secs(secs)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SessionTelemetry {
    pub state: SessionState,
    pub codec: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub bitrate_kbps: f32,
    pub frames_decoded: u64,
    pub last_error: Option<String>,
}

/// Decoded RGBA frame ready for UI texture upload.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Digital zoom + pan state (1x..8x) over a Uniform-fitted video surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DigitalZoomViewport {
    pub view_width: f64,
    pub view_height: f64,
    pub content_aspect: f64,
    pub zoom: f64,
    pub max_zoom: f64,
    pub offset_x: f64,
    pub offset_y: f64,
}

impl Default for DigitalZoomViewport {
    fn default() -> Self {
        Self {
            view_width: 0.0,
            view_height: 0.0,
            content_aspect: 0.0,
            zoom: 1.0,
            max_zoom: 8.0,
            offset_x: 0.0,
            offset_y: 0.0,
        }
    }
}

impl DigitalZoomViewport {
    pub const MIN_ZOOM: f64 = 1.0;

    pub fn is_zoomed(&self) -> bool {
        self.zoom > Self::MIN_ZOOM + 1e-6
    }

    pub fn set_view_size(&mut self, width: f64, height: f64) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        if self.view_width > 0.0 && self.view_height > 0.0 {
            self.offset_x *= width / self.view_width;
            self.offset_y *= height / self.view_height;
        }
        self.view_width = width;
        self.view_height = height;
        self.clamp();
    }

    pub fn set_content_aspect(&mut self, aspect: f64) {
        self.content_aspect = if aspect > 0.0 && aspect.is_finite() {
            aspect
        } else {
            0.0
        };
        self.clamp();
    }

    pub fn content_rect(&self) -> (f64, f64, f64, f64) {
        let w = self.view_width;
        let h = self.view_height;
        if self.content_aspect <= 0.0 || w <= 0.0 || h <= 0.0 {
            return (0.0, 0.0, w, h);
        }
        if w / h > self.content_aspect {
            let cw = h * self.content_aspect;
            ((w - cw) / 2.0, 0.0, cw, h)
        } else {
            let ch = w / self.content_aspect;
            (0.0, (h - ch) / 2.0, w, ch)
        }
    }

    /// Normalized `[0..1]` visible sub-rectangle inside the content frame (for minimap display).
    pub fn visible_content(&self) -> (f64, f64, f64, f64) {
        let (cx, cy, cw, ch) = self.content_rect();
        if cw <= 0.0 || ch <= 0.0 {
            return (0.0, 0.0, 1.0, 1.0);
        }
        let x0 = ((self.offset_x - cx) / cw).clamp(0.0, 1.0);
        let y0 = ((self.offset_y - cy) / ch).clamp(0.0, 1.0);
        let x1 = ((self.offset_x + self.view_width / self.zoom - cx) / cw).clamp(0.0, 1.0);
        let y1 = ((self.offset_y + self.view_height / self.zoom - cy) / ch).clamp(0.0, 1.0);
        (x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    }

    pub fn zoom_at(&mut self, anchor_x: f64, anchor_y: f64, factor: f64) {
        if factor <= 0.0 || !factor.is_finite() {
            return;
        }
        self.set_zoom_at(anchor_x, anchor_y, self.zoom * factor);
    }

    pub fn set_zoom_at(&mut self, anchor_x: f64, anchor_y: f64, target_zoom: f64) {
        let new_zoom = target_zoom.clamp(Self::MIN_ZOOM, self.max_zoom.max(Self::MIN_ZOOM));
        let view_x = self.offset_x + anchor_x / self.zoom;
        let view_y = self.offset_y + anchor_y / self.zoom;
        self.zoom = new_zoom;
        self.offset_x = view_x - anchor_x / self.zoom;
        self.offset_y = view_y - anchor_y / self.zoom;
        self.clamp();
    }

    pub fn pan_by_screen(&mut self, dx: f64, dy: f64) {
        self.offset_x -= dx / self.zoom;
        self.offset_y -= dy / self.zoom;
        self.clamp();
    }

    pub fn reset(&mut self) {
        self.zoom = Self::MIN_ZOOM;
        self.offset_x = 0.0;
        self.offset_y = 0.0;
        self.clamp();
    }

    pub fn clamp(&mut self) {
        if self.view_width <= 0.0 || self.view_height <= 0.0 {
            return;
        }
        let (cx, cy, cw, ch) = self.content_rect();
        let win_w = self.view_width / self.zoom;
        let win_h = self.view_height / self.zoom;

        if cw <= win_w {
            self.offset_x = cx - (win_w - cw) / 2.0;
        } else {
            self.offset_x = self.offset_x.clamp(cx, cx + cw - win_w);
        }

        if ch <= win_h {
            self.offset_y = cy - (win_h - ch) / 2.0;
        } else {
            self.offset_y = self.offset_y.clamp(cy, cy + ch - win_h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_sequence_caps_at_30s() {
        assert_eq!(ReconnectBackoff::delay(1), Duration::from_secs(1));
        assert_eq!(ReconnectBackoff::delay(2), Duration::from_secs(2));
        assert_eq!(ReconnectBackoff::delay(5), Duration::from_secs(16));
        assert_eq!(ReconnectBackoff::delay(6), Duration::from_secs(30));
        assert_eq!(ReconnectBackoff::delay(12), Duration::from_secs(30));
    }

    #[test]
    fn digital_zoom_preserves_bounds_and_resets() {
        let mut vp = DigitalZoomViewport::default();
        vp.set_view_size(800.0, 450.0);
        vp.set_content_aspect(16.0 / 9.0);
        vp.zoom_at(400.0, 225.0, 4.0);
        assert!((vp.zoom - 4.0).abs() < 1e-6);
        let (_, _, vw, vh) = vp.visible_content();
        assert!((vw - 0.25).abs() < 1e-6);
        assert!((vh - 0.25).abs() < 1e-6);
        vp.reset();
        assert!(!vp.is_zoomed());
    }
}
