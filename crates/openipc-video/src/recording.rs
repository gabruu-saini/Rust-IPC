use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{NaiveDate, Utc};
use openipc_core::entities::{
    inject_rtsp_credentials, Camera, CameraCredentials, CameraId, RecordingId,
};
use openipc_core::recording::{CalendarActivity, Recording};
use openipc_core::traits::RecordingRepository;
use openipc_core::video::RtspTransport;
use openipc_core::{CoreError, CoreResult};
use tokio::io::AsyncWriteExt;
use tokio::process::Child;
use uuid::Uuid;

use crate::ffmpeg::{resolve_ffmpeg, spawn_mp4_recorder};

struct ActiveRecording {
    recording_id: RecordingId,
    file_path: PathBuf,
    child: Child,
}

/// Manages camera MP4 recordings and queries archive calendar activity.
#[derive(Clone)]
pub struct RecordingManager {
    recordings_dir: PathBuf,
    repo: Arc<dyn RecordingRepository>,
    active: Arc<Mutex<HashMap<CameraId, ActiveRecording>>>,
    ffmpeg_override: Arc<Mutex<Option<String>>>,
}

impl RecordingManager {
    pub fn new(
        recordings_dir: PathBuf,
        repo: Arc<dyn RecordingRepository>,
        ffmpeg_override: Option<String>,
    ) -> Self {
        Self {
            recordings_dir,
            repo,
            active: Arc::new(Mutex::new(HashMap::new())),
            ffmpeg_override: Arc::new(Mutex::new(ffmpeg_override)),
        }
    }

    pub fn is_recording(&self, camera_id: CameraId) -> bool {
        self.active
            .lock()
            .map(|m| m.contains_key(&camera_id))
            .unwrap_or(false)
    }

    pub async fn start_recording(
        &self,
        camera: &Camera,
        credentials: Option<&CameraCredentials>,
        transport: RtspTransport,
    ) -> CoreResult<Recording> {
        if self.is_recording(camera.id) {
            return Err(CoreError::InvalidArgument(
                "camera is already recording".into(),
            ));
        }
        let ov = self.ffmpeg_override.lock().ok().and_then(|g| g.clone());
        let ffmpeg_bin = resolve_ffmpeg(ov.as_deref()).ok_or_else(|| {
            CoreError::Io(
                "ffmpeg executable not found in PATH or settings — required for MP4 recording"
                    .into(),
            )
        })?;

        let now = Utc::now();
        let cam_dir = self.recordings_dir.join(camera.id.to_string());
        std::fs::create_dir_all(&cam_dir)
            .map_err(|e| CoreError::Io(format!("create recordings dir: {e}")))?;

        let filename = format!("{}.mp4", now.format("%Y%m%d_%H%M%S"));
        let file_path = cam_dir.join(filename);
        let rtsp_url = inject_rtsp_credentials(&camera.rtsp_main_uri, credentials);
        let child = spawn_mp4_recorder(&ffmpeg_bin, &rtsp_url, &file_path, transport)?;

        let rec = Recording {
            id: Uuid::new_v4(),
            camera_id: camera.id,
            file_path: file_path.to_string_lossy().to_string(),
            started_at: now,
            ended_at: None,
            size_bytes: 0,
            codec: Some("h264/copy".into()),
            has_motion: false,
        };
        self.repo.insert(&rec).await?;

        if let Ok(mut map) = self.active.lock() {
            map.insert(
                camera.id,
                ActiveRecording {
                    recording_id: rec.id,
                    file_path,
                    child,
                },
            );
        }

        Ok(rec)
    }

    pub async fn stop_recording(&self, camera_id: CameraId) -> CoreResult<Option<RecordingId>> {
        let active = {
            self.active
                .lock()
                .ok()
                .and_then(|mut m| m.remove(&camera_id))
        };
        let Some(mut active) = active else {
            return Ok(None);
        };

        if let Some(mut stdin) = active.child.stdin.take() {
            let _ = stdin.write_all(b"q\n").await;
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), active.child.wait()).await;
        let _ = active.child.kill().await;

        let size_bytes = std::fs::metadata(&active.file_path)
            .map(|m| m.len())
            .unwrap_or(0);
        self.repo
            .finalize(active.recording_id, Utc::now(), size_bytes)
            .await?;
        Ok(Some(active.recording_id))
    }

    pub async fn calendar_activity(
        &self,
        camera_id: Option<CameraId>,
    ) -> CoreResult<Vec<CalendarActivity>> {
        let recs = self.repo.list(camera_id, None, None, false).await?;
        let mut by_day: BTreeMap<NaiveDate, (usize, bool)> = BTreeMap::new();
        for r in recs {
            let date = r.started_at.date_naive();
            let entry = by_day.entry(date).or_insert((0, false));
            entry.0 += 1;
            entry.1 |= r.has_motion;
        }
        Ok(by_day
            .into_iter()
            .map(|(date, (recording_count, has_motion))| CalendarActivity {
                date,
                recording_count,
                has_motion,
            })
            .collect())
    }
}
