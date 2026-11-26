use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use image::ImageReader;
use openipc_core::entities::{inject_rtsp_credentials, Camera, CameraCredentials, CameraId};
use openipc_core::majestic::MajesticSnapshotOptions;
use openipc_core::status::SessionState;
use openipc_core::traits::MajesticClient;
use openipc_core::video::{
    ReconnectBackoff, RtspTransport, SessionTelemetry, StreamQuality, VideoFrame,
};
use openipc_devices::MajesticHttpClient;
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::ffmpeg::{resolve_ffmpeg, spawn_mjpeg_pipe};
use crate::rtsp::RtspClient;

struct CameraSessionHandle {
    cancel: CancellationToken,
    latest_frame: Arc<Mutex<Option<Arc<VideoFrame>>>>,
    latest_jpeg: Arc<Mutex<Option<Bytes>>>,
    telemetry: Arc<Mutex<SessionTelemetry>>,
    jpeg_tx: broadcast::Sender<Bytes>,
}

/// Coordinates live camera video/stills sessions, JPEG decoding, telemetry, and reconnect backoff.
#[derive(Clone)]
pub struct LiveSessionManager {
    sessions: Arc<Mutex<HashMap<CameraId, CameraSessionHandle>>>,
    majestic: MajesticHttpClient,
    ffmpeg_override: Arc<Mutex<Option<String>>>,
}

impl Default for LiveSessionManager {
    fn default() -> Self {
        Self::new(None)
    }
}

impl LiveSessionManager {
    pub fn new(ffmpeg_override: Option<String>) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            majestic: MajesticHttpClient::new(),
            ffmpeg_override: Arc::new(Mutex::new(ffmpeg_override)),
        }
    }

    pub fn set_ffmpeg_override(&self, path: Option<String>) {
        if let Ok(mut g) = self.ffmpeg_override.lock() {
            *g = path;
        }
    }

    pub fn ffmpeg_available(&self) -> Option<PathBuf> {
        let ov = self.ffmpeg_override.lock().ok().and_then(|g| g.clone());
        resolve_ffmpeg(ov.as_deref())
    }

    pub fn start_session(
        &self,
        camera: Camera,
        credentials: Option<CameraCredentials>,
        quality: StreamQuality,
        stills_mode: bool,
        transport: RtspTransport,
        stills_interval: Duration,
    ) {
        self.stop_session(camera.id);

        let cancel = CancellationToken::new();
        let latest_frame = Arc::new(Mutex::new(None));
        let latest_jpeg = Arc::new(Mutex::new(None));
        let telemetry = Arc::new(Mutex::new(SessionTelemetry {
            state: SessionState::Connecting,
            ..Default::default()
        }));
        let (jpeg_tx, _) = broadcast::channel(16);

        let handle = CameraSessionHandle {
            cancel: cancel.clone(),
            latest_frame: latest_frame.clone(),
            latest_jpeg: latest_jpeg.clone(),
            telemetry: telemetry.clone(),
            jpeg_tx: jpeg_tx.clone(),
        };

        if let Ok(mut map) = self.sessions.lock() {
            map.insert(camera.id, handle);
        }

        let ffmpeg_bin = self.ffmpeg_available();
        let majestic = self.majestic.clone();

        tokio::spawn(async move {
            run_camera_loop(
                camera,
                credentials,
                quality,
                stills_mode,
                transport,
                stills_interval,
                ffmpeg_bin,
                majestic,
                cancel,
                latest_frame,
                latest_jpeg,
                telemetry,
                jpeg_tx,
            )
            .await;
        });
    }

    pub fn stop_session(&self, camera_id: CameraId) {
        if let Ok(mut map) = self.sessions.lock() {
            if let Some(handle) = map.remove(&camera_id) {
                handle.cancel.cancel();
            }
        }
    }

    pub fn stop_all(&self) {
        if let Ok(mut map) = self.sessions.lock() {
            for (_, handle) in map.drain() {
                handle.cancel.cancel();
            }
        }
    }

    pub fn is_running(&self, camera_id: CameraId) -> bool {
        self.sessions
            .lock()
            .map(|m| m.contains_key(&camera_id))
            .unwrap_or(false)
    }

    pub fn telemetry(&self, camera_id: CameraId) -> SessionTelemetry {
        self.sessions
            .lock()
            .ok()
            .and_then(|m| {
                m.get(&camera_id)
                    .and_then(|h| h.telemetry.lock().ok().map(|t| t.clone()))
            })
            .unwrap_or_default()
    }

    pub fn latest_frame(&self, camera_id: CameraId) -> Option<Arc<VideoFrame>> {
        self.sessions.lock().ok().and_then(|m| {
            m.get(&camera_id)
                .and_then(|h| h.latest_frame.lock().ok().and_then(|f| f.clone()))
        })
    }

    pub fn latest_jpeg(&self, camera_id: CameraId) -> Option<Bytes> {
        self.sessions.lock().ok().and_then(|m| {
            m.get(&camera_id)
                .and_then(|h| h.latest_jpeg.lock().ok().and_then(|j| j.clone()))
        })
    }

    pub fn subscribe_jpeg(&self, camera_id: CameraId) -> Option<broadcast::Receiver<Bytes>> {
        self.sessions
            .lock()
            .ok()
            .and_then(|m| m.get(&camera_id).map(|h| h.jpeg_tx.subscribe()))
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_camera_loop(
    camera: Camera,
    credentials: Option<CameraCredentials>,
    quality: StreamQuality,
    stills_mode: bool,
    transport: RtspTransport,
    stills_interval: Duration,
    ffmpeg_bin: Option<PathBuf>,
    majestic: MajesticHttpClient,
    cancel: CancellationToken,
    latest_frame: Arc<Mutex<Option<Arc<VideoFrame>>>>,
    latest_jpeg: Arc<Mutex<Option<Bytes>>>,
    telemetry: Arc<Mutex<SessionTelemetry>>,
    jpeg_tx: broadcast::Sender<Bytes>,
) {
    let base_rtsp = match quality {
        StreamQuality::Main => &camera.rtsp_main_uri,
        StreamQuality::Sub => camera
            .rtsp_sub_uri
            .as_ref()
            .unwrap_or(&camera.rtsp_main_uri),
    };
    let rtsp_url = inject_rtsp_credentials(base_rtsp, credentials.as_ref());
    let mut attempt: u32 = 0;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        attempt += 1;

        if attempt > 1 {
            set_state(&telemetry, SessionState::Reconnecting, None);
        }

        // First probe RTSP metadata (pure-Rust) to confirm stream codec & reachability.
        if let Ok(probe) =
            RtspClient::probe(&rtsp_url, credentials.as_ref(), Duration::from_secs(3)).await
        {
            if let Ok(mut t) = telemetry.lock() {
                if let Some(c) = probe.video_codec {
                    t.codec = Some(c);
                }
                if let Some((w, h)) = probe.resolution {
                    t.width = w;
                    t.height = h;
                }
            }
        }

        // Choose live FFmpeg MJPEG pipe if available and not in Stills mode;
        // otherwise use OpenIPC Majestic HTTP `image.jpg` polling!
        if !stills_mode {
            if let Some(ref ff) = ffmpeg_bin {
                match stream_via_ffmpeg(
                    ff,
                    &rtsp_url,
                    transport,
                    &cancel,
                    &latest_frame,
                    &latest_jpeg,
                    &telemetry,
                    &jpeg_tx,
                )
                .await
                {
                    Ok(()) => break,
                    Err(err) => {
                        set_state(&telemetry, SessionState::Failed, Some(err));
                    }
                }
            }
        }

        // HTTP Majestic JPEG polling (also works when FFmpeg is absent or Stills mode is on)
        if camera.is_majestic || stills_mode || ffmpeg_bin.is_none() {
            match poll_http_snapshots(
                &camera,
                credentials.as_ref(),
                &majestic,
                stills_interval,
                &cancel,
                &latest_frame,
                &latest_jpeg,
                &telemetry,
                &jpeg_tx,
            )
            .await
            {
                Ok(()) => break,
                Err(err) => {
                    set_state(&telemetry, SessionState::Failed, Some(err));
                }
            }
        }

        let delay = ReconnectBackoff::delay(attempt);
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_via_ffmpeg(
    ffmpeg_bin: &Path,
    rtsp_url: &url::Url,
    transport: RtspTransport,
    cancel: &CancellationToken,
    latest_frame: &Arc<Mutex<Option<Arc<VideoFrame>>>>,
    latest_jpeg: &Arc<Mutex<Option<Bytes>>>,
    telemetry: &Arc<Mutex<SessionTelemetry>>,
    jpeg_tx: &broadcast::Sender<Bytes>,
) -> Result<(), String> {
    let mut child = spawn_mjpeg_pipe(ffmpeg_bin, rtsp_url, transport).map_err(|e| e.to_string())?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg stdout unavailable".to_string())?;

    let mut buf = Vec::with_capacity(256 * 1024);
    let mut chunk = [0u8; 32 * 1024];
    let mut frame_count = 0u64;
    let mut fps_window_start = Instant::now();
    let mut fps_frames = 0u64;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                return Ok(());
            }
            read_res = stdout.read(&mut chunk) => {
                let n = read_res.map_err(|e| format!("ffmpeg read: {e}"))?;
                if n == 0 {
                    return Err("RTSP stream ended".into());
                }
                buf.extend_from_slice(&chunk[..n]);

                while let Some(jpeg) = extract_next_jpeg(&mut buf) {
                    frame_count += 1;
                    fps_frames += 1;
                    let elapsed = fps_window_start.elapsed().as_secs_f32();
                    let measured_fps = if elapsed >= 1.0 {
                        let fps = fps_frames as f32 / elapsed;
                        fps_frames = 0;
                        fps_window_start = Instant::now();
                        Some(fps)
                    } else {
                        None
                    };
                    publish_jpeg_frame(
                        jpeg,
                        frame_count,
                        measured_fps,
                        latest_frame,
                        latest_jpeg,
                        telemetry,
                        jpeg_tx,
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn poll_http_snapshots(
    camera: &Camera,
    credentials: Option<&CameraCredentials>,
    majestic: &MajesticHttpClient,
    interval: Duration,
    cancel: &CancellationToken,
    latest_frame: &Arc<Mutex<Option<Arc<VideoFrame>>>>,
    latest_jpeg: &Arc<Mutex<Option<Bytes>>>,
    telemetry: &Arc<Mutex<SessionTelemetry>>,
    jpeg_tx: &broadcast::Sender<Bytes>,
) -> Result<(), String> {
    let ep =
        MajesticHttpClient::build_endpoint(&camera.host, camera.http_port, credentials.cloned())
            .map_err(|e| e.to_string())?;

    let mut frame_count = 0u64;
    let mut consecutive_failures = 0u32;

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }

        match majestic
            .snapshot_jpeg(&ep, MajesticSnapshotOptions::default())
            .await
        {
            Ok(bytes) => {
                consecutive_failures = 0;
                frame_count += 1;
                publish_jpeg_frame(
                    bytes,
                    frame_count,
                    Some(1000.0 / interval.as_millis().max(100) as f32),
                    latest_frame,
                    latest_jpeg,
                    telemetry,
                    jpeg_tx,
                );
            }
            Err(err) => {
                consecutive_failures += 1;
                if consecutive_failures >= 3 {
                    return Err(err.to_string());
                }
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

fn publish_jpeg_frame(
    jpeg_bytes: Vec<u8>,
    frames_decoded: u64,
    fps: Option<f32>,
    latest_frame: &Arc<Mutex<Option<Arc<VideoFrame>>>>,
    latest_jpeg: &Arc<Mutex<Option<Bytes>>>,
    telemetry: &Arc<Mutex<SessionTelemetry>>,
    jpeg_tx: &broadcast::Sender<Bytes>,
) {
    let raw = Bytes::from(jpeg_bytes);
    if let Ok(mut guard) = latest_jpeg.lock() {
        *guard = Some(raw.clone());
    }
    let _ = jpeg_tx.send(raw.clone());

    if let Ok(reader) = ImageReader::new(std::io::Cursor::new(&raw)).with_guessed_format() {
        if let Ok(img) = reader.decode() {
            let rgba_img = img.to_rgba8();
            let (w, h) = rgba_img.dimensions();
            let frame = Arc::new(VideoFrame {
                width: w,
                height: h,
                rgba: rgba_img.into_raw(),
            });
            if let Ok(mut guard) = latest_frame.lock() {
                *guard = Some(frame);
            }
            if let Ok(mut t) = telemetry.lock() {
                t.state = SessionState::Playing;
                t.width = w;
                t.height = h;
                t.frames_decoded = frames_decoded;
                t.last_error = None;
                if let Some(f) = fps {
                    t.fps = f;
                }
            }
        }
    }
}

fn set_state(telemetry: &Arc<Mutex<SessionTelemetry>>, state: SessionState, err: Option<String>) {
    if let Ok(mut t) = telemetry.lock() {
        t.state = state;
        t.last_error = err;
    }
}

/// Scans an MJPEG byte buffer for `FFD8 .. FFD9` JPEG frame boundaries.
pub fn extract_next_jpeg(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let start = buf.windows(2).position(|w| w == [0xFF, 0xD8])?;
    if start > 0 {
        buf.drain(..start);
    }
    let end = buf[2..].windows(2).position(|w| w == [0xFF, 0xD9])?;
    let frame_len = end + 4;
    let frame = buf.drain(..frame_len).collect();
    Some(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_jpeg_frames_from_mjpeg_stream() {
        let mut buf = vec![
            0x00, 0x01, 0xFF, 0xD8, 0x11, 0x22, 0xFF, 0xD9, 0xFF, 0xD8, 0x33,
        ];
        let first = extract_next_jpeg(&mut buf).unwrap();
        assert_eq!(first, vec![0xFF, 0xD8, 0x11, 0x22, 0xFF, 0xD9]);
        assert!(extract_next_jpeg(&mut buf).is_none());
        assert_eq!(buf, vec![0xFF, 0xD8, 0x33]);
    }
}
