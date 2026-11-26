use std::sync::Arc;

use openipc_core::traits::SecretsStore;
use openipc_core::CoreResult;
use openipc_devices::{
    CameraProbeService, DiscoveryAggregator, MajesticHttpClient, SoapOnvifClient,
};
use openipc_infra::{
    AppPaths, CameraDirectoryService, EncryptedFileSecretsStore, SqliteCameraRepository, SqliteDb,
    SqliteEventRepository, SqliteGroupRepository, SqliteLayoutRepository,
    SqliteRecordingRepository, SqliteSnapshotRepository, TcpReachabilityProbe, UserSettings,
};
use openipc_video::{LiveSessionManager, RecordingManager, SnapshotManager};
use openipc_web::{AppState, LoginRateLimiter, SessionStore, WebUserStore};

pub struct AppRuntimeContext {
    pub paths: AppPaths,
    pub settings: UserSettings,
    pub state: AppState,
    pub generated_admin_password: Option<String>,
}

pub fn build_app_context(
    paths: AppPaths,
    settings: UserSettings,
    admin_password_override: Option<String>,
) -> CoreResult<AppRuntimeContext> {
    let _ = paths.ensure_dirs();
    let db = SqliteDb::open_file(&paths.db_path)?;
    let cameras = Arc::new(SqliteCameraRepository::new(db.clone()));
    let groups = Arc::new(SqliteGroupRepository::new(db.clone()));
    let layouts = Arc::new(SqliteLayoutRepository::new(db.clone()));
    let recordings = Arc::new(SqliteRecordingRepository::new(db.clone()));
    let events = Arc::new(SqliteEventRepository::new(db.clone()));
    let snapshots = Arc::new(SqliteSnapshotRepository::new(db));

    let secrets: Arc<dyn SecretsStore> = Arc::new(EncryptedFileSecretsStore::new(
        paths.secrets_bin_path.clone(),
        paths.secrets_salt_path.clone(),
    ));

    let directory = CameraDirectoryService::new(cameras, groups, layouts, secrets);
    let (users, generated_admin_password) =
        WebUserStore::load_or_init(paths.web_users_path.clone(), admin_password_override);

    let state = AppState {
        directory,
        recordings: recordings.clone(),
        events,
        snapshots: snapshots.clone(),
        live: LiveSessionManager::new(settings.ffmpeg_path.clone()),
        rec_mgr: RecordingManager::new(
            paths.recordings_dir.clone(),
            recordings,
            settings.ffmpeg_path.clone(),
        ),
        snap_mgr: SnapshotManager::new(paths.snapshots_dir.clone(), snapshots),
        majestic: MajesticHttpClient::new(),
        onvif: SoapOnvifClient::new(),
        probe_svc: CameraProbeService::new(),
        discovery: Arc::new(DiscoveryAggregator::new()),
        reachability: TcpReachabilityProbe::default(),
        users,
        sessions: SessionStore::default(),
        rate_limiter: LoginRateLimiter::default(),
    };

    Ok(AppRuntimeContext {
        paths,
        settings,
        state,
        generated_admin_password,
    })
}
