use async_trait::async_trait;
use chrono::{DateTime, Utc};
use url::Url;

use crate::discovery::{DiscoveredDevice, DiscoveryOptions};
use crate::entities::{
    Camera, CameraCredentials, CameraGroup, CameraId, EventId, GridLayout, GroupId, LayoutId,
    LayoutTile, NewCameraRequest, RecordingId, SnapshotId, UpdateCameraRequest,
};
use crate::error::CoreResult;
use crate::events::{CameraEvent, EventKind};
use crate::majestic::{
    MajesticConfig, MajesticConfigPatch, MajesticEndpoint, MajesticInfo, MajesticSnapshotOptions,
    NightMode,
};
use crate::onvif::{
    MediaProfile, OnvifCapabilities, OnvifDeviceInfo, OnvifEndpoint, PtzCapabilities, PtzPreset,
    PtzStatus, PtzVelocity,
};
use crate::recording::Recording;
use crate::snapshots::Snapshot;
use crate::ssh::{CommandResult, SshEndpoint};

#[async_trait]
pub trait CameraRepository: Send + Sync {
    async fn get_all(&self) -> CoreResult<Vec<Camera>>;
    async fn get(&self, id: CameraId) -> CoreResult<Option<Camera>>;
    async fn insert(&self, req: &NewCameraRequest, id: CameraId) -> CoreResult<Camera>;
    async fn update(&self, id: CameraId, req: &UpdateCameraRequest) -> CoreResult<Camera>;
    async fn delete(&self, id: CameraId) -> CoreResult<()>;
}

#[async_trait]
pub trait GroupRepository: Send + Sync {
    async fn get_all(&self) -> CoreResult<Vec<CameraGroup>>;
    async fn create(&self, name: &str) -> CoreResult<CameraGroup>;
    async fn rename(&self, id: GroupId, name: &str) -> CoreResult<()>;
    async fn delete(&self, id: GroupId) -> CoreResult<()>;
}

#[async_trait]
pub trait LayoutRepository: Send + Sync {
    async fn get_all(&self) -> CoreResult<Vec<GridLayout>>;
    async fn get_tiles(&self, layout_id: LayoutId) -> CoreResult<Vec<LayoutTile>>;
    async fn create(&self, name: &str, grid_size: i32) -> CoreResult<GridLayout>;
    async fn update(&self, id: LayoutId, name: &str, grid_size: i32) -> CoreResult<()>;
    async fn delete(&self, id: LayoutId) -> CoreResult<()>;
    async fn set_tiles(&self, layout_id: LayoutId, camera_ids: &[CameraId]) -> CoreResult<()>;
}

#[async_trait]
pub trait RecordingRepository: Send + Sync {
    async fn list(
        &self,
        camera_id: Option<CameraId>,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        motion_only: bool,
    ) -> CoreResult<Vec<Recording>>;
    async fn get(&self, id: RecordingId) -> CoreResult<Option<Recording>>;
    async fn insert(&self, rec: &Recording) -> CoreResult<()>;
    async fn finalize(
        &self,
        id: RecordingId,
        ended_at: DateTime<Utc>,
        size_bytes: u64,
    ) -> CoreResult<()>;
    async fn delete(&self, id: RecordingId) -> CoreResult<()>;
}

#[async_trait]
pub trait EventRepository: Send + Sync {
    async fn list(
        &self,
        camera_id: Option<CameraId>,
        kind: Option<EventKind>,
        limit: usize,
    ) -> CoreResult<Vec<CameraEvent>>;
    async fn insert(&self, event: &CameraEvent) -> CoreResult<()>;
    async fn delete(&self, id: EventId) -> CoreResult<()>;
}

#[async_trait]
pub trait SnapshotRepository: Send + Sync {
    async fn list(&self, camera_id: Option<CameraId>, limit: usize) -> CoreResult<Vec<Snapshot>>;
    async fn get(&self, id: SnapshotId) -> CoreResult<Option<Snapshot>>;
    async fn insert(&self, snap: &Snapshot) -> CoreResult<()>;
    async fn delete(&self, id: SnapshotId) -> CoreResult<()>;
}

#[async_trait]
pub trait SecretsStore: Send + Sync {
    async fn set(&self, key: &str, value: &str) -> CoreResult<()>;
    async fn get(&self, key: &str) -> CoreResult<Option<String>>;
    async fn delete(&self, key: &str) -> CoreResult<()>;

    async fn set_camera_credentials(
        &self,
        camera_id: CameraId,
        creds: &CameraCredentials,
    ) -> CoreResult<()> {
        self.set(&format!("cam:{camera_id}:username"), &creds.username)
            .await?;
        self.set(&format!("cam:{camera_id}:password"), &creds.password)
            .await
    }

    async fn get_camera_credentials(
        &self,
        camera_id: CameraId,
    ) -> CoreResult<Option<CameraCredentials>> {
        let user = self.get(&format!("cam:{camera_id}:username")).await?;
        let pass = self.get(&format!("cam:{camera_id}:password")).await?;
        match (user, pass) {
            (Some(username), Some(password)) => Ok(Some(CameraCredentials { username, password })),
            (Some(username), None) => Ok(Some(CameraCredentials {
                username,
                password: String::new(),
            })),
            _ => Ok(None),
        }
    }

    async fn delete_camera_credentials(&self, camera_id: CameraId) -> CoreResult<()> {
        self.delete(&format!("cam:{camera_id}:username")).await?;
        self.delete(&format!("cam:{camera_id}:password")).await
    }
}

#[async_trait]
pub trait MajesticClient: Send + Sync {
    async fn ping(&self, endpoint: &MajesticEndpoint) -> bool;
    async fn get_config(&self, endpoint: &MajesticEndpoint) -> CoreResult<MajesticConfig>;
    async fn get_info(&self, endpoint: &MajesticEndpoint) -> CoreResult<MajesticInfo>;
    async fn update_config(
        &self,
        endpoint: &MajesticEndpoint,
        patch: &MajesticConfigPatch,
    ) -> CoreResult<()>;
    async fn update_raw_config(
        &self,
        endpoint: &MajesticEndpoint,
        raw_json: &str,
    ) -> CoreResult<()>;
    async fn set_night_mode(&self, endpoint: &MajesticEndpoint, mode: NightMode) -> CoreResult<()>;
    async fn get_metrics(&self, endpoint: &MajesticEndpoint) -> CoreResult<String>;
    async fn snapshot_jpeg(
        &self,
        endpoint: &MajesticEndpoint,
        options: MajesticSnapshotOptions,
    ) -> CoreResult<Vec<u8>>;
}

#[async_trait]
pub trait OnvifClient: Send + Sync {
    async fn get_capabilities(&self, endpoint: &OnvifEndpoint) -> CoreResult<OnvifCapabilities>;
    async fn get_device_information(&self, endpoint: &OnvifEndpoint)
        -> CoreResult<OnvifDeviceInfo>;
    async fn get_profiles(&self, endpoint: &OnvifEndpoint) -> CoreResult<Vec<MediaProfile>>;
    async fn get_stream_uri(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
    ) -> CoreResult<Url>;
    async fn get_ptz_capabilities(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
    ) -> CoreResult<PtzCapabilities>;
    async fn continuous_move(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        velocity: PtzVelocity,
        timeout_ms: Option<u64>,
    ) -> CoreResult<()>;
    async fn relative_move(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        step: PtzVelocity,
        speed: f32,
    ) -> CoreResult<()>;
    async fn stop_ptz(&self, endpoint: &OnvifEndpoint, profile_token: &str) -> CoreResult<()>;
    async fn get_presets(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
    ) -> CoreResult<Vec<PtzPreset>>;
    async fn goto_preset(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        preset_token: &str,
    ) -> CoreResult<()>;
    async fn set_preset(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        name: &str,
    ) -> CoreResult<String>;
    async fn remove_preset(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        preset_token: &str,
    ) -> CoreResult<()>;
    async fn get_ptz_status(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
    ) -> CoreResult<PtzStatus>;
    async fn goto_home(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        speed: f32,
    ) -> CoreResult<()>;
    async fn set_home(&self, endpoint: &OnvifEndpoint, profile_token: &str) -> CoreResult<()>;
}

#[async_trait]
pub trait DiscoverySource: Send + Sync {
    fn name(&self) -> &'static str;
    async fn scan(&self, options: &DiscoveryOptions) -> CoreResult<Vec<DiscoveredDevice>>;
}

#[async_trait]
pub trait ReachabilityProbe: Send + Sync {
    async fn is_reachable(&self, host: &str, port: u16) -> bool;
}

#[async_trait]
pub trait SshClient: Send + Sync {
    async fn execute(&self, endpoint: &SshEndpoint, command: &str) -> CoreResult<CommandResult>;
}
