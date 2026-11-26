use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use image::ImageReader;
use openipc_core::entities::{Camera, CameraCredentials};
use openipc_core::majestic::MajesticSnapshotOptions;
use openipc_core::snapshots::{Snapshot, SnapshotKind, SnapshotSource};
use openipc_core::traits::{MajesticClient, SnapshotRepository};
use openipc_core::{CoreError, CoreResult};
use openipc_devices::MajesticHttpClient;
use uuid::Uuid;

use crate::pipeline::LiveSessionManager;

/// Captures JPEG snapshots (from live frames or directly from OpenIPC Majestic `image.jpg`),
/// generates thumbnails, and records metadata in SQLite.
#[derive(Clone)]
pub struct SnapshotManager {
    snapshots_dir: PathBuf,
    repo: Arc<dyn SnapshotRepository>,
    majestic: MajesticHttpClient,
}

impl SnapshotManager {
    pub fn new(snapshots_dir: PathBuf, repo: Arc<dyn SnapshotRepository>) -> Self {
        Self {
            snapshots_dir,
            repo,
            majestic: MajesticHttpClient::new(),
        }
    }

    pub async fn capture(
        &self,
        camera: &Camera,
        credentials: Option<&CameraCredentials>,
        live: Option<&LiveSessionManager>,
        kind: SnapshotKind,
    ) -> CoreResult<Snapshot> {
        let (jpeg_bytes, source) = if let Ok(ep) =
            MajesticHttpClient::build_endpoint(&camera.host, camera.http_port, credentials.cloned())
        {
            match self
                .majestic
                .snapshot_jpeg(&ep, MajesticSnapshotOptions::default())
                .await
            {
                Ok(bytes) => (bytes, SnapshotSource::HttpMajestic),
                Err(err) => {
                    if let Some(cached) = live.and_then(|l| l.latest_jpeg(camera.id)) {
                        (cached.to_vec(), SnapshotSource::LiveFrame)
                    } else {
                        return Err(err);
                    }
                }
            }
        } else if let Some(cached) = live.and_then(|l| l.latest_jpeg(camera.id)) {
            (cached.to_vec(), SnapshotSource::LiveFrame)
        } else {
            return Err(CoreError::Unreachable(
                "no snapshot source available".into(),
            ));
        };

        self.store_jpeg_bytes(camera.id, &jpeg_bytes, source, kind)
            .await
    }

    pub async fn store_jpeg_bytes(
        &self,
        camera_id: openipc_core::entities::CameraId,
        jpeg_bytes: &[u8],
        source: SnapshotSource,
        kind: SnapshotKind,
    ) -> CoreResult<Snapshot> {
        let now = Utc::now();
        let cam_dir = self.snapshots_dir.join(camera_id.to_string());
        std::fs::create_dir_all(&cam_dir)
            .map_err(|e| CoreError::Io(format!("create snapshots dir: {e}")))?;

        let id = Uuid::new_v4();
        let file_name = format!("{}_{}.jpg", now.format("%Y%m%d_%H%M%S"), id.simple());
        let file_path = cam_dir.join(&file_name);
        std::fs::write(&file_path, jpeg_bytes)
            .map_err(|e| CoreError::Io(format!("write snapshot jpeg: {e}")))?;

        let (width, height, thumb_path) = match ImageReader::new(Cursor::new(jpeg_bytes))
            .with_guessed_format()
            .ok()
            .and_then(|r| r.decode().ok())
        {
            Some(img) => {
                let w = img.width();
                let h = img.height();
                let thumb = img.thumbnail(320, 240);
                let thumb_file = cam_dir.join(format!("thumb_{file_name}"));
                let thumb_str = if thumb.save(&thumb_file).is_ok() {
                    Some(thumb_file.to_string_lossy().to_string())
                } else {
                    None
                };
                (w, h, thumb_str)
            }
            None => (0, 0, None),
        };

        let snap = Snapshot {
            id,
            camera_id,
            taken_at: now,
            path: file_path.to_string_lossy().to_string(),
            thumb_path,
            width,
            height,
            source,
            kind,
        };
        self.repo.insert(&snap).await?;
        Ok(snap)
    }
}
