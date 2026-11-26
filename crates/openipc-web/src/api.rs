use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use openipc_core::discovery::DiscoveryOptions;
use openipc_core::entities::{
    AnalyticsSettings, Camera, CameraCredentials, CameraId, NewCameraRequest,
    StreamQualityOverride, UpdateCameraRequest,
};
use openipc_core::events::{CameraEvent, EventKind, EventSeverity};
use openipc_core::majestic::{
    MajesticConfigFieldEdit, MajesticConfigSchema, MajesticEndpoint, MajesticSnapshotOptions,
    NightMode, PrometheusTextParser,
};
use openipc_core::onvif::{OnvifEndpoint, PtzVelocity};
use openipc_core::snapshots::SnapshotKind;
use openipc_core::status::{CameraStatusInputs, CameraStatusPolicy, HealthRollup};
use openipc_core::traits::{MajesticClient, OnvifClient, ReachabilityProbe};
use openipc_core::video::{RtspTransport, StreamQuality};
use openipc_core::CoreError;
use openipc_devices::MajesticHttpClient;
use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

use crate::auth::{
    extract_token, json_error, origin_allowed, WebIdentity, WebPermission, WebUserStore,
};
use crate::state::AppState;

const CONSOLE_HTML: &str = include_str!("console.html");

pub fn build_router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/api/v1/ping", get(ping))
        .route("/api/v1/auth/me", get(auth_me))
        .route("/api/v1/cameras", get(list_cameras).post(create_camera))
        .route(
            "/api/v1/cameras/{id}",
            put(update_camera).delete(delete_camera),
        )
        .route("/api/v1/cameras/probe", post(probe_camera))
        .route("/api/v1/cameras/{id}/live", get(live_ws))
        .route("/api/v1/cameras/{id}/majestic", get(majestic_get))
        .route(
            "/api/v1/cameras/{id}/majestic/config",
            post(majestic_apply_edits),
        )
        .route(
            "/api/v1/cameras/{id}/majestic/raw",
            post(majestic_apply_raw),
        )
        .route("/api/v1/cameras/{id}/majestic/night", post(majestic_night))
        .route(
            "/api/v1/cameras/{id}/majestic/metrics",
            get(majestic_metrics),
        )
        .route(
            "/api/v1/cameras/{id}/ptz/capabilities",
            get(ptz_capabilities),
        )
        .route("/api/v1/cameras/{id}/ptz/move", post(ptz_move))
        .route("/api/v1/cameras/{id}/ptz/step", post(ptz_step))
        .route("/api/v1/cameras/{id}/ptz/stop", post(ptz_stop))
        .route("/api/v1/cameras/{id}/ptz/home", post(ptz_home))
        .route(
            "/api/v1/cameras/{id}/ptz/presets",
            get(ptz_presets).post(ptz_set_preset),
        )
        .route(
            "/api/v1/cameras/{id}/ptz/presets/{token}/goto",
            post(ptz_goto_preset),
        )
        .route("/api/v1/cameras/{id}/snapshot.jpg", get(live_snapshot_jpg))
        .route("/api/v1/cameras/{id}/snapshots", post(capture_snapshot))
        .route("/api/v1/snapshots", get(list_snapshots))
        .route("/api/v1/snapshots/{id}/file", get(serve_snapshot_file))
        .route("/api/v1/recordings", get(list_recordings))
        .route("/api/v1/recordings/calendar", get(recordings_calendar))
        .route(
            "/api/v1/cameras/{id}/recordings/start",
            post(start_recording),
        )
        .route("/api/v1/cameras/{id}/recordings/stop", post(stop_recording))
        .route("/api/v1/recordings/{id}/file", get(serve_recording_file))
        .route("/api/v1/events", get(list_events).post(create_event))
        .route("/api/v1/groups", get(list_groups).post(create_group))
        .route("/api/v1/groups/{id}", delete(delete_group))
        .route("/api/v1/layouts", get(list_layouts).post(create_layout))
        .route(
            "/api/v1/layouts/{id}",
            put(update_layout).delete(delete_layout),
        )
        .route("/api/v1/layouts/{id}/tiles", put(set_layout_tiles))
        .route("/api/v1/discovery/scan", post(discovery_scan))
        .route("/api/v1/system/health", get(system_health))
        .route("/api/v1/users", get(list_users).post(upsert_user))
        .route("/api/v1/users/{name}", delete(delete_user))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    Router::new()
        .route("/", get(serve_console))
        .route("/healthz", get(healthz))
        .route("/api/v1/version", get(version))
        .route("/api/v1/auth/login", post(auth_login))
        .route("/api/v1/auth/logout", post(auth_logout))
        .merge(protected)
        .layer(middleware::from_fn(security_headers_and_origin))
        .with_state(state)
}

async fn security_headers_and_origin(req: Request, next: Next) -> Response {
    if !origin_allowed(req.method(), req.headers()) {
        return json_error(StatusCode::FORBIDDEN, "bad_origin");
    }
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    headers.insert(header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
    headers.insert(
        header::REFERRER_POLICY,
        "strict-origin-when-cross-origin".parse().unwrap(),
    );
    resp
}

async fn auth_middleware(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(token) = extract_token(req.headers()) else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let Some(identity) = state.sessions.validate(&token) else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    req.extensions_mut().insert(identity);
    next.run(req).await
}

struct ApiErr(StatusCode, String);

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        json_error(self.0, &self.1)
    }
}

impl From<CoreError> for ApiErr {
    fn from(err: CoreError) -> Self {
        let status = match &err {
            CoreError::NotFound(_) => StatusCode::NOT_FOUND,
            CoreError::InvalidArgument(_) => StatusCode::BAD_REQUEST,
            CoreError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            CoreError::Unreachable(_) | CoreError::Protocol(_) => StatusCode::BAD_GATEWAY,
            CoreError::Storage(_) | CoreError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, err.to_string())
    }
}

fn identity_of(req_ext: &axum::http::Extensions) -> Result<&WebIdentity, ApiErr> {
    req_ext
        .get::<WebIdentity>()
        .ok_or_else(|| ApiErr(StatusCode::UNAUTHORIZED, "unauthorized".into()))
}

async fn serve_console() -> Html<&'static str> {
    Html(CONSOLE_HTML)
}

async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn version() -> impl IntoResponse {
    Json(serde_json::json!({
        "product": "Rust-IPC (OpenIPC Viewer)",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn ping(req: Request) -> Response {
    match identity_of(req.extensions()) {
        Ok(id) => Json(serde_json::json!({ "pong": true, "user": id.name })).into_response(),
        Err(resp) => resp.into_response(),
    }
}

#[derive(Deserialize)]
struct LoginRequest {
    user: String,
    #[serde(default)]
    password: String,
}

async fn auth_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(body): Json<LoginRequest>,
) -> Response {
    let ip = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
        .or_else(|| {
            headers
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(',').next())
                .and_then(|s| s.trim().parse().ok())
        })
        .unwrap_or_else(|| "127.0.0.1".parse().unwrap());
    if !state.rate_limiter.check_and_record(ip) {
        return json_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    }
    if body.user.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "missing_credentials");
    }
    let Some(identity) = state.users.validate_credentials(&body.user, &body.password) else {
        return json_error(StatusCode::UNAUTHORIZED, "invalid_credentials");
    };
    let (token, expires_at) = state.sessions.create(identity.clone());
    let mut headers = HeaderMap::new();
    let cookie = format!(
        "{}={}; Path=/; HttpOnly; SameSite=Strict; Max-Age=86400",
        WebUserStore::SESSION_COOKIE_NAME,
        token
    );
    if let Ok(val) = cookie.parse() {
        headers.insert(header::SET_COOKIE, val);
    }
    (
        StatusCode::OK,
        headers,
        Json(serde_json::json!({
            "token": token,
            "user": identity.name,
            "roles": identity.roles,
            "permissions": identity.permissions.names(),
            "cameras": identity.cameras,
            "expiresAt": expires_at,
        })),
    )
        .into_response()
}

async fn auth_logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = extract_token(&headers) {
        state.sessions.revoke(&token);
    }
    let mut out_headers = HeaderMap::new();
    let clear = format!(
        "{}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0",
        WebUserStore::SESSION_COOKIE_NAME
    );
    if let Ok(val) = clear.parse() {
        out_headers.insert(header::SET_COOKIE, val);
    }
    (StatusCode::NO_CONTENT, out_headers).into_response()
}

async fn auth_me(axum::Extension(identity): axum::Extension<WebIdentity>) -> impl IntoResponse {
    Json(serde_json::json!({
        "user": identity.name,
        "roles": identity.roles,
        "permissions": identity.permissions.names(),
        "cameras": identity.cameras,
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CameraDto {
    id: CameraId,
    group_id: Option<i64>,
    group_name: Option<String>,
    name: String,
    host: String,
    http_port: u16,
    onvif_port: Option<u16>,
    rtsp_main_uri: String,
    rtsp_sub_uri: Option<String>,
    onvif_enabled: bool,
    onvif_profile_token: Option<String>,
    chip_model: Option<String>,
    firmware_version: Option<String>,
    included_in_grid: bool,
    has_ptz: bool,
    is_majestic: bool,
    has_audio_in: bool,
    has_audio_out: bool,
    ssh_port: Option<u16>,
}

impl CameraDto {
    fn from_camera(c: &Camera, group_names: &HashMap<i64, String>) -> Self {
        Self {
            id: c.id,
            group_id: c.group_id,
            group_name: c.group_id.and_then(|gid| group_names.get(&gid).cloned()),
            name: c.name.clone(),
            host: c.host.clone(),
            http_port: c.http_port,
            onvif_port: c.onvif_port,
            rtsp_main_uri: c.rtsp_main_uri.to_string(),
            rtsp_sub_uri: c.rtsp_sub_uri.as_ref().map(|u| u.to_string()),
            onvif_enabled: c.onvif_enabled,
            onvif_profile_token: c.onvif_profile_token.clone(),
            chip_model: c.chip_model.clone(),
            firmware_version: c.firmware_version.clone(),
            included_in_grid: c.included_in_grid,
            has_ptz: c.has_ptz,
            is_majestic: c.is_majestic,
            has_audio_in: c.has_audio_in,
            has_audio_out: c.has_audio_out,
            ssh_port: c.ssh_port,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CameraWriteBody {
    name: String,
    host: String,
    group_id: Option<i64>,
    http_port: Option<u16>,
    onvif_port: Option<u16>,
    rtsp_main_uri: String,
    rtsp_sub_uri: Option<String>,
    username: Option<String>,
    password: Option<String>,
    #[serde(default)]
    clear_credentials: bool,
    #[serde(default)]
    onvif_enabled: bool,
    onvif_profile_token: Option<String>,
    chip_model: Option<String>,
    firmware_version: Option<String>,
    #[serde(default = "default_true")]
    included_in_grid: bool,
    #[serde(default)]
    has_ptz: bool,
    #[serde(default)]
    is_majestic: bool,
    ssh_port: Option<u16>,
    #[serde(default)]
    has_audio_in: bool,
    #[serde(default)]
    has_audio_out: bool,
}

fn default_true() -> bool {
    true
}

async fn list_cameras(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
) -> Response {
    if !identity.can(WebPermission::VIEW_LIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cams) = state.directory.list_cameras().await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error");
    };
    let groups = state.directory.groups.get_all().await.unwrap_or_default();
    let group_names: HashMap<i64, String> = groups.into_iter().map(|g| (g.id, g.name)).collect();
    let dtos: Vec<CameraDto> = cams
        .iter()
        .filter(|c| identity.can_see_camera(&c.id.to_string()))
        .map(|c| CameraDto::from_camera(c, &group_names))
        .collect();
    Json(dtos).into_response()
}

async fn create_camera(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Json(body): Json<CameraWriteBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    if body.name.trim().is_empty() || body.host.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "validation_error");
    }
    let Ok(main_uri) = Url::parse(&body.rtsp_main_uri) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_rtsp_uri");
    };
    let sub_uri = body
        .rtsp_sub_uri
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| Url::parse(s).ok());
    let creds = body
        .username
        .filter(|u| !u.is_empty())
        .map(|u| CameraCredentials::new(u, body.password.unwrap_or_default()));

    let req = NewCameraRequest {
        group_id: body.group_id,
        name: body.name.trim().to_string(),
        host: body.host.trim().to_string(),
        onvif_port: body.onvif_port,
        http_port: body.http_port.unwrap_or(80),
        rtsp_main_uri: main_uri,
        rtsp_sub_uri: sub_uri,
        credentials: creds,
        onvif_enabled: body.onvif_enabled,
        onvif_profile_token: body.onvif_profile_token,
        chip_model: body.chip_model,
        firmware_version: body.firmware_version,
        included_in_grid: body.included_in_grid,
        has_ptz: body.has_ptz,
        is_majestic: body.is_majestic,
        ssh_port: body.ssh_port,
        stream_quality_override: StreamQualityOverride::Auto,
        analytics: AnalyticsSettings::default(),
        has_audio_in: body.has_audio_in,
        has_audio_out: body.has_audio_out,
    };

    match state.directory.add_camera(req).await {
        Ok(cam) => (
            StatusCode::CREATED,
            Json(CameraDto::from_camera(&cam, &HashMap::new())),
        )
            .into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn update_camera(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    Json(body): Json<CameraWriteBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cam_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_camera_id");
    };
    let Ok(main_uri) = Url::parse(&body.rtsp_main_uri) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_rtsp_uri");
    };
    let existing = match state.directory.get_camera(cam_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "not_found"),
        Err(e) => return map_core_err(e),
    };
    let sub_uri = body
        .rtsp_sub_uri
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| Url::parse(s).ok());
    let creds = body
        .username
        .filter(|u| !u.is_empty())
        .map(|u| CameraCredentials::new(u, body.password.unwrap_or_default()));

    let req = UpdateCameraRequest {
        group_id: body.group_id,
        name: body.name.trim().to_string(),
        host: body.host.trim().to_string(),
        onvif_port: body.onvif_port,
        http_port: body.http_port.unwrap_or(80),
        rtsp_main_uri: main_uri,
        rtsp_sub_uri: sub_uri,
        credentials: creds,
        clear_credentials: body.clear_credentials,
        onvif_enabled: body.onvif_enabled,
        onvif_profile_token: body.onvif_profile_token,
        chip_model: body.chip_model,
        firmware_version: body.firmware_version,
        included_in_grid: body.included_in_grid,
        has_ptz: body.has_ptz,
        is_majestic: body.is_majestic,
        sort_order: existing.sort_order,
        ssh_port: body.ssh_port,
        stream_quality_override: existing.stream_quality_override,
        analytics: existing.analytics,
        has_audio_in: body.has_audio_in,
        has_audio_out: body.has_audio_out,
    };

    match state.directory.update_camera(cam_id, req).await {
        Ok(cam) => Json(CameraDto::from_camera(&cam, &HashMap::new())).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn delete_camera(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cam_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_camera_id");
    };
    state.live.stop_session(cam_id);
    match state.directory.remove_camera(cam_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeRequest {
    target: String,
    http_port: Option<u16>,
    onvif_port: Option<u16>,
    username: Option<String>,
    password: Option<String>,
}

async fn probe_camera(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Json(body): Json<ProbeRequest>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let creds = body
        .username
        .filter(|u| !u.is_empty())
        .map(|u| CameraCredentials::new(u, body.password.unwrap_or_default()));
    match state
        .probe_svc
        .probe(&body.target, body.http_port, body.onvif_port, creds)
        .await
    {
        Ok(res) => Json(serde_json::json!({
            "suggestedName": res.suggested_name,
            "host": res.host,
            "httpPort": res.http_port,
            "onvifPort": res.onvif_port,
            "rtspMainUri": res.rtsp_main_uri.to_string(),
            "rtspSubUri": res.rtsp_sub_uri.map(|u| u.to_string()),
            "isMajestic": res.is_majestic,
            "onvifEnabled": res.onvif_enabled,
            "onvifProfileToken": res.onvif_profile_token,
            "hasPtz": res.has_ptz,
            "hasAudioIn": res.has_audio_in,
            "hasAudioOut": res.has_audio_out,
            "chipModel": res.chip_model,
            "firmwareVersion": res.firmware_version,
            "notes": res.notes,
        }))
        .into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn live_ws(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    if !identity.can(WebPermission::VIEW_LIVE) || !identity.can_see_camera(&id) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cam_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_camera_id");
    };
    let Ok(Some(camera)) = state.directory.get_camera(cam_id).await else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    let creds = state.directory.get_credentials(cam_id).await.ok().flatten();
    if !state.live.is_running(cam_id) {
        state.live.start_session(
            camera,
            creds,
            StreamQuality::Sub,
            false,
            RtspTransport::Tcp,
            Duration::from_millis(1200),
        );
    }

    ws.on_upgrade(move |socket| handle_live_ws(socket, state, cam_id))
}

async fn handle_live_ws(mut socket: WebSocket, state: AppState, cam_id: CameraId) {
    if let Some(first) = state.live.latest_jpeg(cam_id) {
        if socket.send(Message::Binary(first)).await.is_err() {
            return;
        }
    }
    let Some(mut rx) = state.live.subscribe_jpeg(cam_id) else {
        return;
    };
    loop {
        tokio::select! {
            recv = rx.recv() => {
                match recv {
                    Ok(frame) => {
                        if socket.send(Message::Binary(frame)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

async fn resolve_majestic(
    state: &AppState,
    identity: &WebIdentity,
    id: &str,
) -> Result<(Camera, MajesticEndpoint), ApiErr> {
    if !identity.can(WebPermission::MANAGE) {
        return Err(ApiErr(StatusCode::FORBIDDEN, "forbidden".into()));
    }
    let cam_id = Uuid::parse_str(id)
        .map_err(|_| ApiErr(StatusCode::BAD_REQUEST, "invalid_camera_id".into()))?;
    let cam = state
        .directory
        .get_camera(cam_id)
        .await?
        .ok_or_else(|| ApiErr(StatusCode::NOT_FOUND, "not_found".into()))?;
    let creds = state.directory.get_credentials(cam_id).await.ok().flatten();
    let ep = MajesticHttpClient::build_endpoint(&cam.host, cam.http_port, creds)?;
    Ok((cam, ep))
}

async fn majestic_get(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    let (_cam, ep) = match resolve_majestic(&state, &identity, &id).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    let config = match state.majestic.get_config(&ep).await {
        Ok(c) => c,
        Err(e) => return map_core_err(e),
    };
    let info = state.majestic.get_info(&ep).await.ok();
    let model = MajesticConfigSchema::parse(&config.raw_json).ok();
    Json(serde_json::json!({
        "info": info,
        "nightMode": config.night_mode,
        "sections": model.map(|m| m.sections).unwrap_or_default(),
        "rawJson": config.raw_json,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct MajesticEditItem {
    path: String,
    value: String,
}

#[derive(Deserialize)]
struct MajesticEditsBody {
    edits: Vec<MajesticEditItem>,
}

async fn majestic_apply_edits(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    Json(body): Json<MajesticEditsBody>,
) -> Response {
    let (_cam, ep) = match resolve_majestic(&state, &identity, &id).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    let current = match state.majestic.get_config(&ep).await {
        Ok(c) => c,
        Err(e) => return map_core_err(e),
    };
    let Ok(model) = MajesticConfigSchema::parse(&current.raw_json) else {
        return json_error(StatusCode::BAD_GATEWAY, "invalid_camera_config");
    };
    let map: HashMap<String, String> = body.edits.into_iter().map(|e| (e.path, e.value)).collect();
    let edits: Vec<MajesticConfigFieldEdit> = model.compute_edits(&map);
    if edits.is_empty() {
        return Json(serde_json::json!({ "applied": 0, "restart": false })).into_response();
    }
    let restart = edits.iter().any(|e| {
        model
            .all_fields()
            .any(|f| f.section == e.section && f.key == e.key && f.requires_restart)
    });
    let Ok(updated) = MajesticConfigSchema::apply_edits(&current.raw_json, &edits) else {
        return json_error(StatusCode::BAD_REQUEST, "apply_failed");
    };
    match state.majestic.update_raw_config(&ep, &updated).await {
        Ok(()) => {
            Json(serde_json::json!({ "applied": edits.len(), "restart": restart })).into_response()
        }
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawJsonBody {
    raw_json: String,
}

async fn majestic_apply_raw(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    Json(body): Json<RawJsonBody>,
) -> Response {
    let (_cam, ep) = match resolve_majestic(&state, &identity, &id).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    match state.majestic.update_raw_config(&ep, &body.raw_json).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
struct NightBody {
    mode: String,
}

async fn majestic_night(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    Json(body): Json<NightBody>,
) -> Response {
    let (_cam, ep) = match resolve_majestic(&state, &identity, &id).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    let mode = NightMode::from_str_loose(&body.mode);
    match state.majestic.set_night_mode(&ep, mode).await {
        Ok(()) => Json(serde_json::json!({ "nightMode": mode })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn majestic_metrics(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    let (_cam, ep) = match resolve_majestic(&state, &identity, &id).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    match state.majestic.get_metrics(&ep).await {
        Ok(raw) => {
            let samples = PrometheusTextParser::parse(&raw);
            Json(serde_json::json!({ "samples": samples })).into_response()
        }
        Err(e) => map_core_err(e),
    }
}

async fn resolve_onvif(
    state: &AppState,
    identity: &WebIdentity,
    id: &str,
    perm: WebPermission,
) -> Result<(OnvifEndpoint, String), ApiErr> {
    if !identity.can(perm) || !identity.can_see_camera(id) {
        return Err(ApiErr(StatusCode::FORBIDDEN, "forbidden".into()));
    }
    let cam_id = Uuid::parse_str(id)
        .map_err(|_| ApiErr(StatusCode::BAD_REQUEST, "invalid_camera_id".into()))?;
    let cam = state
        .directory
        .get_camera(cam_id)
        .await?
        .ok_or_else(|| ApiErr(StatusCode::NOT_FOUND, "not_found".into()))?;
    let uri = cam
        .onvif_device_url()
        .ok_or_else(|| ApiErr(StatusCode::BAD_REQUEST, "onvif_not_enabled".into()))?;
    let creds = state.directory.get_credentials(cam_id).await.ok().flatten();
    let profile = cam
        .onvif_profile_token
        .unwrap_or_else(|| "profile_0".to_string());
    Ok((
        OnvifEndpoint {
            device_service_uri: uri,
            credentials: creds,
        },
        profile,
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PtzBody {
    #[serde(default)]
    pan_x: f32,
    #[serde(default)]
    tilt_y: f32,
    #[serde(default)]
    zoom: f32,
    #[serde(default = "default_speed")]
    speed: f32,
    timeout_ms: Option<u64>,
}

fn default_speed() -> f32 {
    0.5
}

async fn ptz_capabilities(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    let (ep, profile) = match resolve_onvif(&state, &identity, &id, WebPermission::VIEW_LIVE).await
    {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    match state.onvif.get_ptz_capabilities(&ep, &profile).await {
        Ok(caps) => Json(caps).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn ptz_move(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    Json(body): Json<PtzBody>,
) -> Response {
    let (ep, profile) = match resolve_onvif(&state, &identity, &id, WebPermission::PTZ).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    let vel = PtzVelocity {
        pan_x: body.pan_x,
        tilt_y: body.tilt_y,
        zoom: body.zoom,
    };
    let timeout = Some(body.timeout_ms.unwrap_or(1200).min(3000));
    match state
        .onvif
        .continuous_move(&ep, &profile, vel, timeout)
        .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn ptz_step(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    Json(body): Json<PtzBody>,
) -> Response {
    let (ep, profile) = match resolve_onvif(&state, &identity, &id, WebPermission::PTZ).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    let step = PtzVelocity {
        pan_x: body.pan_x,
        tilt_y: body.tilt_y,
        zoom: body.zoom,
    };
    match state
        .onvif
        .relative_move(&ep, &profile, step, body.speed)
        .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn ptz_stop(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    let (ep, profile) = match resolve_onvif(&state, &identity, &id, WebPermission::PTZ).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    match state.onvif.stop_ptz(&ep, &profile).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn ptz_home(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    body: Option<Json<PtzBody>>,
) -> Response {
    let (ep, profile) = match resolve_onvif(&state, &identity, &id, WebPermission::PTZ).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    let speed = body.map(|b| b.speed).unwrap_or(0.5);
    match state.onvif.goto_home(&ep, &profile, speed).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn ptz_presets(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    let (ep, profile) = match resolve_onvif(&state, &identity, &id, WebPermission::VIEW_LIVE).await
    {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    match state.onvif.get_presets(&ep, &profile).await {
        Ok(presets) => Json(presets).into_response(),
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
struct PresetBody {
    name: String,
}

async fn ptz_set_preset(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
    Json(body): Json<PresetBody>,
) -> Response {
    let (ep, profile) = match resolve_onvif(&state, &identity, &id, WebPermission::PTZ).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    match state.onvif.set_preset(&ep, &profile, &body.name).await {
        Ok(token) => Json(serde_json::json!({ "token": token })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn ptz_goto_preset(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path((id, token)): Path<(String, String)>,
) -> Response {
    let (ep, profile) = match resolve_onvif(&state, &identity, &id, WebPermission::PTZ).await {
        Ok(v) => v,
        Err(r) => return r.into_response(),
    };
    match state.onvif.goto_preset(&ep, &profile, &token).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn live_snapshot_jpg(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    if !identity.can(WebPermission::VIEW_LIVE) || !identity.can_see_camera(&id) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cam_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_camera_id");
    };
    let Ok(Some(cam)) = state.directory.get_camera(cam_id).await else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    let creds = state.directory.get_credentials(cam_id).await.ok().flatten();
    if let Ok(ep) = MajesticHttpClient::build_endpoint(&cam.host, cam.http_port, creds) {
        if let Ok(bytes) = state
            .majestic
            .snapshot_jpeg(&ep, MajesticSnapshotOptions::default())
            .await
        {
            return ([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response();
        }
    }
    if let Some(cached) = state.live.latest_jpeg(cam_id) {
        return ([(header::CONTENT_TYPE, "image/jpeg")], cached.to_vec()).into_response();
    }
    json_error(StatusCode::BAD_GATEWAY, "snapshot_unavailable")
}

async fn capture_snapshot(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    if !identity.can(WebPermission::VIEW_LIVE) || !identity.can_see_camera(&id) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cam_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_camera_id");
    };
    let Ok(Some(cam)) = state.directory.get_camera(cam_id).await else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    let creds = state.directory.get_credentials(cam_id).await.ok().flatten();
    match state
        .snap_mgr
        .capture(
            &cam,
            creds.as_ref(),
            Some(&state.live),
            SnapshotKind::Manual,
        )
        .await
    {
        Ok(snap) => (StatusCode::CREATED, Json(snap)).into_response(),
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
struct SnapQuery {
    camera_id: Option<String>,
}

async fn list_snapshots(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Query(q): Query<SnapQuery>,
) -> Response {
    if !identity.can(WebPermission::VIEW_ARCHIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let cam_filter = q.camera_id.and_then(|s| Uuid::parse_str(&s).ok());
    match state.snapshots.list(cam_filter, 200).await {
        Ok(list) => {
            let filtered: Vec<_> = list
                .into_iter()
                .filter(|s| identity.can_see_camera(&s.camera_id.to_string()))
                .map(|s| {
                    serde_json::json!({
                        "id": s.id,
                        "cameraId": s.camera_id,
                        "takenAt": s.taken_at,
                        "width": s.width,
                        "height": s.height,
                    })
                })
                .collect();
            Json(filtered).into_response()
        }
        Err(e) => map_core_err(e),
    }
}

async fn serve_snapshot_file(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    if !identity.can(WebPermission::VIEW_ARCHIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(snap_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_snapshot_id");
    };
    let Ok(Some(snap)) = state.snapshots.get(snap_id).await else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    if !identity.can_see_camera(&snap.camera_id.to_string()) {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    }
    match std::fs::read(&snap.path) {
        Ok(bytes) => ([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response(),
        Err(_) => json_error(StatusCode::NOT_FOUND, "file_missing"),
    }
}

#[derive(Deserialize)]
struct RecQuery {
    camera_id: Option<String>,
    #[serde(default)]
    motion_only: bool,
}

async fn list_recordings(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Query(q): Query<RecQuery>,
) -> Response {
    if !identity.can(WebPermission::VIEW_ARCHIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let cam_filter = q.camera_id.and_then(|s| Uuid::parse_str(&s).ok());
    match state
        .recordings
        .list(cam_filter, None, None, q.motion_only)
        .await
    {
        Ok(list) => {
            let filtered: Vec<_> = list
                .into_iter()
                .filter(|r| identity.can_see_camera(&r.camera_id.to_string()))
                .map(|r| {
                    serde_json::json!({
                        "id": r.id,
                        "cameraId": r.camera_id,
                        "filePath": r.file_path,
                        "startedAt": r.started_at,
                        "endedAt": r.ended_at,
                        "sizeBytes": r.size_bytes,
                        "codec": r.codec,
                        "hasMotion": r.has_motion,
                    })
                })
                .collect();
            Json(filtered).into_response()
        }
        Err(e) => map_core_err(e),
    }
}

async fn recordings_calendar(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
) -> Response {
    if !identity.can(WebPermission::VIEW_ARCHIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match state.rec_mgr.calendar_activity(None).await {
        Ok(days) => Json(days).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn start_recording(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) || !identity.can_see_camera(&id) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cam_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_camera_id");
    };
    let Ok(Some(cam)) = state.directory.get_camera(cam_id).await else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    let creds = state.directory.get_credentials(cam_id).await.ok().flatten();
    match state
        .rec_mgr
        .start_recording(&cam, creds.as_ref(), RtspTransport::Tcp)
        .await
    {
        Ok(rec) => (StatusCode::CREATED, Json(rec)).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn stop_recording(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) || !identity.can_see_camera(&id) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cam_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_camera_id");
    };
    match state.rec_mgr.stop_recording(cam_id).await {
        Ok(rec_id) => Json(serde_json::json!({ "stoppedRecordingId": rec_id })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn serve_recording_file(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<String>,
) -> Response {
    if !identity.can(WebPermission::VIEW_ARCHIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(rec_id) = Uuid::parse_str(&id) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_recording_id");
    };
    let Ok(Some(rec)) = state.recordings.get(rec_id).await else {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    };
    if !identity.can_see_camera(&rec.camera_id.to_string()) {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    }
    match std::fs::read(&rec.file_path) {
        Ok(bytes) => ([(header::CONTENT_TYPE, "video/mp4")], bytes).into_response(),
        Err(_) => json_error(StatusCode::NOT_FOUND, "file_missing"),
    }
}

async fn list_events(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
) -> Response {
    if !identity.can(WebPermission::VIEW_ARCHIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match state.events.list(None, None, 200).await {
        Ok(list) => {
            let filtered: Vec<_> = list
                .into_iter()
                .filter(|e| identity.can_see_camera(&e.camera_id.to_string()))
                .map(|e| {
                    serde_json::json!({
                        "id": e.id,
                        "cameraId": e.camera_id,
                        "kind": e.kind,
                        "severity": e.severity,
                        "occurredAt": e.occurred_at,
                        "source": e.source,
                        "summary": e.summary,
                    })
                })
                .collect();
            Json(filtered).into_response()
        }
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateEventBody {
    camera_id: CameraId,
    kind: Option<EventKind>,
    severity: Option<EventSeverity>,
    source: Option<String>,
    summary: Option<String>,
}

async fn create_event(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Json(body): Json<CreateEventBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let event = CameraEvent {
        id: Uuid::new_v4(),
        camera_id: body.camera_id,
        kind: body.kind.unwrap_or(EventKind::Motion),
        severity: body.severity.unwrap_or(EventSeverity::Info),
        occurred_at: Utc::now(),
        ended_at: None,
        source: body.source,
        summary: body.summary,
    };
    match state.events.insert(&event).await {
        Ok(()) => (StatusCode::CREATED, Json(event)).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn list_groups(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
) -> Response {
    if !identity.can(WebPermission::VIEW_LIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match state.directory.groups.get_all().await {
        Ok(groups) => Json(groups).into_response(),
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
struct NameBody {
    name: String,
}

async fn create_group(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Json(body): Json<NameBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    if body.name.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "empty_name");
    }
    match state.directory.groups.create(&body.name).await {
        Ok(g) => (StatusCode::CREATED, Json(g)).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn delete_group(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<i64>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match state.directory.groups.delete(id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn list_layouts(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
) -> Response {
    if !identity.can(WebPermission::VIEW_LIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(layouts) = state.directory.layouts.get_all().await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error");
    };
    let mut out = Vec::with_capacity(layouts.len());
    for l in layouts {
        let tiles = state
            .directory
            .layouts
            .get_tiles(l.id)
            .await
            .unwrap_or_default();
        out.push(serde_json::json!({
            "id": l.id,
            "name": l.name,
            "gridSize": l.grid_size,
            "sortOrder": l.sort_order,
            "cameraIds": tiles.into_iter().map(|t| t.camera_id).collect::<Vec<_>>(),
        }));
    }
    Json(out).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayoutBody {
    name: String,
    grid_size: i32,
}

async fn create_layout(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Json(body): Json<LayoutBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match state
        .directory
        .layouts
        .create(&body.name, body.grid_size)
        .await
    {
        Ok(l) => (StatusCode::CREATED, Json(l)).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn update_layout(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<i64>,
    Json(body): Json<LayoutBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match state
        .directory
        .layouts
        .update(id, &body.name, body.grid_size)
        .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => map_core_err(e),
    }
}

async fn delete_layout(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<i64>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match state.directory.layouts.delete(id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TilesBody {
    camera_ids: Vec<CameraId>,
}

async fn set_layout_tiles(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(id): Path<i64>,
    Json(body): Json<TilesBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match state
        .directory
        .layouts
        .set_tiles(id, &body.camera_ids)
        .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => map_core_err(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanBody {
    #[serde(default)]
    enable_subnet_sweep: bool,
    custom_ranges: Option<String>,
}

async fn discovery_scan(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Json(body): Json<ScanBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let opts = DiscoveryOptions {
        timeout: Duration::from_secs(3),
        enable_onvif_ws_discovery: true,
        enable_mdns: true,
        enable_subnet_sweep: body.enable_subnet_sweep,
        custom_ranges: body.custom_ranges,
    };
    let found = state.discovery.scan(&opts).await;
    let payload: Vec<_> = found
        .into_iter()
        .map(|d| {
            serde_json::json!({
                "host": d.host,
                "name": d.name,
                "model": d.model,
                "isOpenipc": d.is_openipc,
                "onvifPort": d.onvif_port,
                "httpPort": d.http_port,
                "rtspPort": d.rtsp_port,
                "deviceServiceUri": d.device_service_uri.map(|u| u.to_string()),
                "protocols": d.protocols,
                "confidence": d.confidence,
            })
        })
        .collect();
    Json(payload).into_response()
}

async fn system_health(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
) -> Response {
    if !identity.can(WebPermission::VIEW_LIVE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let Ok(cams) = state.directory.list_cameras().await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error");
    };
    let visible: Vec<_> = cams
        .into_iter()
        .filter(|c| identity.can_see_camera(&c.id.to_string()))
        .collect();

    let mut statuses = Vec::with_capacity(visible.len());
    let mut rows = Vec::with_capacity(visible.len());

    for cam in visible {
        let port = cam.rtsp_main_uri.port().unwrap_or(554);
        let reachable = state.reachability.is_reachable(&cam.host, port).await;
        let session = if state.live.is_running(cam.id) {
            Some(state.live.telemetry(cam.id).state)
        } else {
            None
        };
        let resolved = CameraStatusPolicy::resolve(CameraStatusInputs {
            session,
            reachable: Some(reachable),
            probe_in_flight: false,
        });
        statuses.push(resolved.status);
        rows.push(serde_json::json!({
            "id": cam.id,
            "name": cam.name,
            "host": cam.host,
            "status": resolved.status,
            "reason": resolved.reason,
        }));
    }

    let rollup = HealthRollup::from_statuses(statuses);
    Json(serde_json::json!({
        "rollup": rollup,
        "cameras": rows,
    }))
    .into_response()
}

async fn list_users(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let users: Vec<_> = state
        .users
        .list_users()
        .into_iter()
        .map(|u| {
            serde_json::json!({
                "name": u.name,
                "roles": u.roles,
                "permissions": u.permissions.names(),
                "cameras": u.cameras,
            })
        })
        .collect();
    Json(users).into_response()
}

#[derive(Deserialize)]
struct UpsertUserBody {
    name: String,
    password: String,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    cameras: Vec<String>,
}

async fn upsert_user(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Json(body): Json<UpsertUserBody>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    if body.name.trim().is_empty() || body.password.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "validation_error");
    }
    let perms = WebPermission::from_names(&body.permissions);
    match state.users.upsert_user(
        body.name.trim(),
        &body.password,
        body.roles,
        perms,
        body.cameras,
    ) {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "user_write_failed"),
    }
}

async fn delete_user(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<WebIdentity>,
    Path(name): Path<String>,
) -> Response {
    if !identity.can(WebPermission::MANAGE) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    if name.eq_ignore_ascii_case(&identity.name) {
        return json_error(StatusCode::BAD_REQUEST, "cannot_delete_self");
    }
    match state.users.delete_user(&name) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_error(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "user_delete_failed"),
    }
}

fn map_core_err(err: CoreError) -> Response {
    let status = match &err {
        CoreError::NotFound(_) => StatusCode::NOT_FOUND,
        CoreError::InvalidArgument(_) => StatusCode::BAD_REQUEST,
        CoreError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
        CoreError::Unreachable(_) => StatusCode::BAD_GATEWAY,
        CoreError::Protocol(_) => StatusCode::BAD_GATEWAY,
        CoreError::Storage(_) | CoreError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        Json(serde_json::json!({ "error": err.to_string() })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use openipc_core::traits::SecretsStore;
    use openipc_devices::{
        CameraProbeService, DiscoveryAggregator, MajesticHttpClient, SoapOnvifClient,
    };
    use openipc_infra::{
        CameraDirectoryService, EncryptedFileSecretsStore, SqliteCameraRepository, SqliteDb,
        SqliteEventRepository, SqliteGroupRepository, SqliteLayoutRepository,
        SqliteRecordingRepository, SqliteSnapshotRepository, TcpReachabilityProbe,
    };
    use openipc_video::{LiveSessionManager, RecordingManager, SnapshotManager};
    use std::sync::Arc;
    use tower::ServiceExt;

    fn test_state(dir: &std::path::Path) -> AppState {
        let db = SqliteDb::open_in_memory().unwrap();
        let cameras = Arc::new(SqliteCameraRepository::new(db.clone()));
        let groups = Arc::new(SqliteGroupRepository::new(db.clone()));
        let layouts = Arc::new(SqliteLayoutRepository::new(db.clone()));
        let recordings = Arc::new(SqliteRecordingRepository::new(db.clone()));
        let events = Arc::new(SqliteEventRepository::new(db.clone()));
        let snapshots = Arc::new(SqliteSnapshotRepository::new(db));
        let secrets: Arc<dyn SecretsStore> = Arc::new(EncryptedFileSecretsStore::with_passphrase(
            dir.join("sec.bin"),
            dir.join("sec.salt"),
            "test-web",
        ));
        let directory = CameraDirectoryService::new(cameras, groups, layouts, secrets);
        let (users, _) =
            WebUserStore::load_or_init(dir.join("users.json"), Some("secret-pass".into()));
        AppState {
            directory,
            recordings: recordings.clone(),
            events,
            snapshots: snapshots.clone(),
            live: LiveSessionManager::new(None),
            rec_mgr: RecordingManager::new(dir.join("rec"), recordings, None),
            snap_mgr: SnapshotManager::new(dir.join("snaps"), snapshots),
            majestic: MajesticHttpClient::new(),
            onvif: SoapOnvifClient::new(),
            probe_svc: CameraProbeService::new(),
            discovery: Arc::new(DiscoveryAggregator::new()),
            reachability: TcpReachabilityProbe::default(),
            users,
            sessions: crate::auth::SessionStore::default(),
            rate_limiter: crate::auth::LoginRateLimiter::default(),
        }
    }

    #[tokio::test]
    async fn web_auth_and_camera_crud_flow() {
        let dir = std::env::temp_dir().join(format!("rust_ipc_web_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = build_router(test_state(&dir));

        // 1. /healthz works unauthenticated
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 2. /api/v1/cameras rejects unauthenticated requests
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/v1/cameras")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 3. Cross-origin POST is rejected
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header("host", "localhost:8787")
                    .header("origin", "https://evil.example")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"user":"admin","password":"secret-pass"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 4. Login succeeds and returns bearer token
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"user":"admin","password":"secret-pass"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let login_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        let token = login_json["token"].as_str().unwrap().to_string();

        // 5. Create camera with bearer token
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/v1/cameras")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"name":"Gate","host":"192.168.1.99","rtspMainUri":"rtsp://192.168.1.99:554/stream=0","isMajestic":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
