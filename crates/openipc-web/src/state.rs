use std::sync::Arc;

use openipc_core::traits::{EventRepository, RecordingRepository, SnapshotRepository};
use openipc_devices::{
    CameraProbeService, DiscoveryAggregator, MajesticHttpClient, SoapOnvifClient,
};
use openipc_infra::{CameraDirectoryService, TcpReachabilityProbe};
use openipc_video::{LiveSessionManager, RecordingManager, SnapshotManager};

use crate::auth::{LoginRateLimiter, SessionStore, WebUserStore};

#[derive(Clone)]
pub struct AppState {
    pub directory: CameraDirectoryService,
    pub recordings: Arc<dyn RecordingRepository>,
    pub events: Arc<dyn EventRepository>,
    pub snapshots: Arc<dyn SnapshotRepository>,
    pub live: LiveSessionManager,
    pub rec_mgr: RecordingManager,
    pub snap_mgr: SnapshotManager,
    pub majestic: MajesticHttpClient,
    pub onvif: SoapOnvifClient,
    pub probe_svc: CameraProbeService,
    pub discovery: Arc<DiscoveryAggregator>,
    pub reachability: TcpReachabilityProbe,
    pub users: WebUserStore,
    pub sessions: SessionStore,
    pub rate_limiter: LoginRateLimiter,
}
