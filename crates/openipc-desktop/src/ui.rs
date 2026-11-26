use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use eframe::egui;
use openipc_core::discovery::{DiscoveredDevice, DiscoveryOptions};
use openipc_core::entities::{
    parse_rtsp_link, AnalyticsSettings, Camera, CameraCredentials, CameraGroup, CameraId,
    GridLayout, LayoutTile, NewCameraRequest, StreamQualityOverride,
};
use openipc_core::events::{CameraEvent, EventKind, EventSeverity};
use openipc_core::majestic::{
    MajesticConfig, MajesticConfigFieldEdit, MajesticConfigModel, MajesticConfigSchema,
    MajesticFieldKind, MajesticInfo, MajesticMetricSample, NightMode, PrometheusTextParser,
};
use openipc_core::onvif::{OnvifEndpoint, PtzPreset, PtzVelocity};
use openipc_core::recording::Recording;
use openipc_core::snapshots::{Snapshot, SnapshotKind};
use openipc_core::status::{CameraStatus, CameraStatusInputs, CameraStatusPolicy, HealthRollup};
use openipc_core::traits::{MajesticClient, OnvifClient, ReachabilityProbe};
use openipc_core::video::{DigitalZoomViewport, StreamQuality, StreamQualityPolicy};
use openipc_devices::{AutoConnectResult, CameraProbeService, MajesticHttpClient};
use openipc_infra::{StartPage, ThemeMode};
use openipc_video::resolve_ffmpeg;
use openipc_web::{run_web_server, WebServerOptions};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::composition::AppRuntimeContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavPage {
    LiveGrid,
    SingleView,
    Cameras,
    Discovery,
    Majestic,
    Snapshots,
    Recordings,
    Events,
    Health,
    Settings,
}

enum UiEvent {
    LibraryLoaded {
        cameras: Vec<Camera>,
        groups: Vec<CameraGroup>,
        layouts: Vec<GridLayout>,
        tiles: HashMap<i64, Vec<LayoutTile>>,
    },
    ProbeDone(Result<AutoConnectResult, String>),
    DiscoveryDone(Vec<DiscoveredDevice>),
    MajesticLoaded(Result<(Option<MajesticInfo>, MajesticConfig, MajesticConfigModel), String>),
    MajesticMetrics(Result<Vec<MajesticMetricSample>, String>),
    MajesticSaved(Result<String, String>),
    PtzPresets(Vec<PtzPreset>),
    HealthResults(Vec<(CameraId, bool)>),
    SnapshotsLoaded(Vec<Snapshot>),
    RecordingsLoaded(Vec<Recording>),
    EventsLoaded(Vec<CameraEvent>),
    Toast(String, bool),
}

struct CachedTexture {
    frames_decoded: u64,
    handle: egui::TextureHandle,
}

pub struct RustIpcApp {
    rt: Arc<Runtime>,
    ctx_data: AppRuntimeContext,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,

    page: NavPage,
    cameras: Vec<Camera>,
    groups: Vec<CameraGroup>,
    layouts: Vec<GridLayout>,
    tiles: HashMap<i64, Vec<LayoutTile>>,
    active_layout_idx: usize,
    grid_size: i32,
    selected_camera_id: Option<CameraId>,

    // Live frames & digital zoom
    textures: HashMap<CameraId, CachedTexture>,
    zoom_viewport: DigitalZoomViewport,
    ptz_presets: Vec<PtzPreset>,
    new_preset_name: String,

    // Camera add / probe form
    search_query: String,
    add_target: String,
    add_name: String,
    add_user: String,
    add_pass: String,
    add_http_port: String,
    last_probe: Option<AutoConnectResult>,
    probe_busy: bool,

    // Discovery state
    disc_ws: bool,
    disc_mdns: bool,
    disc_sweep: bool,
    disc_range: String,
    disc_busy: bool,
    discovered: Vec<DiscoveredDevice>,

    // Majestic editor state
    majestic_cam_id: Option<CameraId>,
    majestic_info: Option<MajesticInfo>,
    majestic_model: Option<MajesticConfigModel>,
    majestic_edits: HashMap<String, String>,
    majestic_raw: String,
    majestic_metrics: Vec<MajesticMetricSample>,
    majestic_show_raw: bool,
    majestic_busy: bool,

    // Archive / Health / Events
    snapshots: Vec<Snapshot>,
    recordings: Vec<Recording>,
    events: Vec<CameraEvent>,
    reachability_map: HashMap<CameraId, bool>,
    health_busy: bool,

    // Embedded web console
    web_cancel: Option<CancellationToken>,
    web_port_input: String,
    ffmpeg_path_input: String,

    status_banner: Option<(String, bool)>,
}

impl RustIpcApp {
    pub fn new(rt: Arc<Runtime>, ctx_data: AppRuntimeContext) -> Self {
        let (tx, rx) = mpsc::channel();
        let initial_page = match ctx_data.settings.start_page {
            StartPage::LiveGrid => NavPage::LiveGrid,
            StartPage::Library => NavPage::Cameras,
        };
        let web_port_input = ctx_data.settings.web_server_port.to_string();
        let ffmpeg_path_input = ctx_data.settings.ffmpeg_path.clone().unwrap_or_default();

        let app = Self {
            rt,
            ctx_data,
            tx,
            rx,
            page: initial_page,
            cameras: Vec::new(),
            groups: Vec::new(),
            layouts: Vec::new(),
            tiles: HashMap::new(),
            active_layout_idx: 0,
            grid_size: 2,
            selected_camera_id: None,
            textures: HashMap::new(),
            zoom_viewport: DigitalZoomViewport::default(),
            ptz_presets: Vec::new(),
            new_preset_name: String::new(),
            search_query: String::new(),
            add_target: String::new(),
            add_name: String::new(),
            add_user: "root".to_string(),
            add_pass: String::new(),
            add_http_port: "80".to_string(),
            last_probe: None,
            probe_busy: false,
            disc_ws: true,
            disc_mdns: true,
            disc_sweep: false,
            disc_range: String::new(),
            disc_busy: false,
            discovered: Vec::new(),
            majestic_cam_id: None,
            majestic_info: None,
            majestic_model: None,
            majestic_edits: HashMap::new(),
            majestic_raw: String::new(),
            majestic_metrics: Vec::new(),
            majestic_show_raw: false,
            majestic_busy: false,
            snapshots: Vec::new(),
            recordings: Vec::new(),
            events: Vec::new(),
            reachability_map: HashMap::new(),
            health_busy: false,
            web_cancel: None,
            web_port_input,
            ffmpeg_path_input,
            status_banner: None,
        };
        app.reload_library();
        app
    }

    fn reload_library(&self) {
        let state = self.ctx_data.state.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let cameras = state.directory.list_cameras().await.unwrap_or_default();
            let groups = state.directory.groups.get_all().await.unwrap_or_default();
            let layouts = state.directory.layouts.get_all().await.unwrap_or_default();
            let mut tiles = HashMap::new();
            for l in &layouts {
                let t = state
                    .directory
                    .layouts
                    .get_tiles(l.id)
                    .await
                    .unwrap_or_default();
                tiles.insert(l.id, t);
            }
            let _ = tx.send(UiEvent::LibraryLoaded {
                cameras,
                groups,
                layouts,
                tiles,
            });
        });
    }

    fn start_visible_streams(&self) {
        let grid_cams: Vec<Camera> = self
            .cameras
            .iter()
            .filter(|c| c.included_in_grid)
            .cloned()
            .collect();
        let settings = self.ctx_data.settings.clone();
        let state = self.ctx_data.state.clone();
        let grid_size = self.grid_size;

        self.rt.spawn(async move {
            for cam in grid_cams {
                if state.live.is_running(cam.id) {
                    continue;
                }
                let creds = state.directory.get_credentials(cam.id).await.ok().flatten();
                let quality = StreamQualityPolicy::resolve(
                    cam.stream_quality_override,
                    settings.auto_sd_hd,
                    grid_size,
                );
                state.live.start_session(
                    cam,
                    creds,
                    quality,
                    settings.stills_mode,
                    settings.rtsp_transport,
                    Duration::from_millis(settings.stills_poll_interval_ms),
                );
            }
        });
    }

    fn restart_all_streams(&self) {
        self.ctx_data.state.live.stop_all();
        self.start_visible_streams();
    }

    fn open_single_view(&mut self, cam_id: CameraId) {
        self.selected_camera_id = Some(cam_id);
        self.zoom_viewport.reset();
        self.ptz_presets.clear();
        self.page = NavPage::SingleView;

        if let Some(cam) = self.cameras.iter().find(|c| c.id == cam_id).cloned() {
            let state = self.ctx_data.state.clone();
            let settings = self.ctx_data.settings.clone();
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                let creds = state.directory.get_credentials(cam.id).await.ok().flatten();
                state.live.start_session(
                    cam.clone(),
                    creds.clone(),
                    StreamQuality::Main,
                    settings.stills_mode,
                    settings.rtsp_transport,
                    Duration::from_millis(settings.stills_poll_interval_ms),
                );
                if cam.has_ptz {
                    if let Some(uri) = cam.onvif_device_url() {
                        let ep = OnvifEndpoint {
                            device_service_uri: uri,
                            credentials: creds,
                        };
                        let profile = cam
                            .onvif_profile_token
                            .unwrap_or_else(|| "profile_0".into());
                        if let Ok(presets) = state.onvif.get_presets(&ep, &profile).await {
                            let _ = tx.send(UiEvent::PtzPresets(presets));
                        }
                    }
                }
            });
        }
    }

    fn process_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiEvent::LibraryLoaded {
                    cameras,
                    groups,
                    layouts,
                    tiles,
                } => {
                    self.cameras = cameras;
                    self.groups = groups;
                    self.layouts = layouts;
                    self.tiles = tiles;
                    if let Some(layout) = self.layouts.get(self.active_layout_idx) {
                        self.grid_size = layout.grid_size;
                    }
                    if self.selected_camera_id.is_none() {
                        self.selected_camera_id = self.cameras.first().map(|c| c.id);
                    }
                    if self.majestic_cam_id.is_none() {
                        self.majestic_cam_id = self
                            .cameras
                            .iter()
                            .find(|c| c.is_majestic)
                            .or_else(|| self.cameras.first())
                            .map(|c| c.id);
                    }
                    if self.page == NavPage::LiveGrid {
                        self.start_visible_streams();
                    }
                }
                UiEvent::ProbeDone(res) => {
                    self.probe_busy = false;
                    match res {
                        Ok(probe) => {
                            if self.add_name.trim().is_empty() {
                                self.add_name = probe.suggested_name.clone();
                            }
                            self.status_banner = Some((
                                format!(
                                    "Probed {}: {}",
                                    probe.host,
                                    if probe.notes.is_empty() {
                                        "RTSP endpoint ready".to_string()
                                    } else {
                                        probe.notes.join(" • ")
                                    }
                                ),
                                false,
                            ));
                            self.last_probe = Some(probe);
                        }
                        Err(e) => {
                            self.status_banner = Some((format!("Probe failed: {e}"), true));
                        }
                    }
                }
                UiEvent::DiscoveryDone(devices) => {
                    self.disc_busy = false;
                    let count = devices.len();
                    self.discovered = devices;
                    self.status_banner = Some((
                        format!("Discovery complete: {count} device(s) found"),
                        false,
                    ));
                }
                UiEvent::MajesticLoaded(res) => {
                    self.majestic_busy = false;
                    match res {
                        Ok((info, cfg, model)) => {
                            self.majestic_info = info;
                            self.majestic_raw = cfg.raw_json.clone();
                            self.majestic_edits.clear();
                            for f in model.all_fields() {
                                self.majestic_edits.insert(f.path(), f.value.clone());
                            }
                            self.majestic_model = Some(model);
                            self.status_banner = Some(("Majestic config loaded".into(), false));
                        }
                        Err(e) => {
                            self.status_banner =
                                Some((format!("Failed to load Majestic config: {e}"), true));
                        }
                    }
                }
                UiEvent::MajesticMetrics(res) => match res {
                    Ok(samples) => self.majestic_metrics = samples,
                    Err(e) => {
                        self.status_banner = Some((format!("Metrics load failed: {e}"), true));
                    }
                },
                UiEvent::MajesticSaved(res) => {
                    self.majestic_busy = false;
                    match res {
                        Ok(msg) => self.status_banner = Some((msg, false)),
                        Err(e) => {
                            self.status_banner = Some((format!("Majestic save error: {e}"), true))
                        }
                    }
                }
                UiEvent::PtzPresets(presets) => {
                    self.ptz_presets = presets;
                }
                UiEvent::HealthResults(pairs) => {
                    self.health_busy = false;
                    for (id, ok) in pairs {
                        self.reachability_map.insert(id, ok);
                    }
                }
                UiEvent::SnapshotsLoaded(list) => self.snapshots = list,
                UiEvent::RecordingsLoaded(list) => self.recordings = list,
                UiEvent::EventsLoaded(list) => self.events = list,
                UiEvent::Toast(msg, is_err) => {
                    self.status_banner = Some((msg, is_err));
                }
            }
        }
    }

    fn sync_texture(&mut self, ctx: &egui::Context, cam_id: CameraId) -> Option<egui::TextureId> {
        let frame = self.ctx_data.state.live.latest_frame(cam_id)?;
        let telemetry = self.ctx_data.state.live.telemetry(cam_id);
        let decoded = telemetry.frames_decoded;

        if let Some(entry) = self.textures.get_mut(&cam_id) {
            if entry.frames_decoded != decoded {
                let color_img = egui::ColorImage::from_rgba_unmultiplied(
                    [frame.width as usize, frame.height as usize],
                    &frame.rgba,
                );
                entry.handle.set(color_img, egui::TextureOptions::LINEAR);
                entry.frames_decoded = decoded;
            }
            return Some(entry.handle.id());
        }

        let color_img = egui::ColorImage::from_rgba_unmultiplied(
            [frame.width as usize, frame.height as usize],
            &frame.rgba,
        );
        let handle = ctx.load_texture(
            format!("cam-{cam_id}"),
            color_img,
            egui::TextureOptions::LINEAR,
        );
        let tex_id = handle.id();
        self.textures.insert(
            cam_id,
            CachedTexture {
                frames_decoded: decoded,
                handle,
            },
        );
        Some(tex_id)
    }

    fn camera_status(&self, cam_id: CameraId) -> CameraStatus {
        let session = if self.ctx_data.state.live.is_running(cam_id) {
            Some(self.ctx_data.state.live.telemetry(cam_id).state)
        } else {
            None
        };
        let reachable = self.reachability_map.get(&cam_id).copied();
        CameraStatusPolicy::resolve(CameraStatusInputs {
            session,
            reachable,
            probe_in_flight: self.health_busy,
        })
        .status
    }

    fn status_badge(status: CameraStatus) -> (&'static str, egui::Color32) {
        match status {
            CameraStatus::Online => ("ONLINE", egui::Color32::from_rgb(34, 197, 94)),
            CameraStatus::Connecting => ("CONNECTING", egui::Color32::from_rgb(56, 189, 248)),
            CameraStatus::Attention => ("ATTENTION", egui::Color32::from_rgb(245, 158, 11)),
            CameraStatus::Offline => ("OFFLINE", egui::Color32::from_rgb(239, 68, 68)),
            CameraStatus::Unknown => ("IDLE", egui::Color32::from_gray(140)),
        }
    }

    fn trigger_snapshot(&self, cam: Camera) {
        let state = self.ctx_data.state.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let creds = state.directory.get_credentials(cam.id).await.ok().flatten();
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
                Ok(snap) => {
                    let _ = tx.send(UiEvent::Toast(
                        format!("Snapshot saved ({}x{})", snap.width, snap.height),
                        false,
                    ));
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::Toast(format!("Snapshot failed: {e}"), true));
                }
            }
        });
    }

    fn toggle_recording(&self, cam: Camera) {
        let state = self.ctx_data.state.clone();
        let transport = self.ctx_data.settings.rtsp_transport;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if state.rec_mgr.is_recording(cam.id) {
                match state.rec_mgr.stop_recording(cam.id).await {
                    Ok(_) => {
                        let _ = tx.send(UiEvent::Toast(
                            format!("Stopped recording {}", cam.name),
                            false,
                        ));
                    }
                    Err(e) => {
                        let _ =
                            tx.send(UiEvent::Toast(format!("Stop recording failed: {e}"), true));
                    }
                }
            } else {
                let creds = state.directory.get_credentials(cam.id).await.ok().flatten();
                match state
                    .rec_mgr
                    .start_recording(&cam, creds.as_ref(), transport)
                    .await
                {
                    Ok(_) => {
                        let _ = tx.send(UiEvent::Toast(
                            format!("Recording started for {}", cam.name),
                            false,
                        ));
                    }
                    Err(e) => {
                        let _ = tx.send(UiEvent::Toast(format!("Record failed: {e}"), true));
                    }
                }
            }
        });
    }

    fn send_ptz_step(&self, cam: &Camera, pan_x: f32, tilt_y: f32, zoom: f32) {
        let Some(uri) = cam.onvif_device_url() else {
            return;
        };
        let state = self.ctx_data.state.clone();
        let cam_id = cam.id;
        let profile = cam
            .onvif_profile_token
            .clone()
            .unwrap_or_else(|| "profile_0".into());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let creds = state.directory.get_credentials(cam_id).await.ok().flatten();
            let ep = OnvifEndpoint {
                device_service_uri: uri,
                credentials: creds,
            };
            if let Err(e) = state
                .onvif
                .relative_move(
                    &ep,
                    &profile,
                    PtzVelocity {
                        pan_x,
                        tilt_y,
                        zoom,
                    },
                    0.5,
                )
                .await
            {
                let _ = tx.send(UiEvent::Toast(format!("PTZ step failed: {e}"), true));
            }
        });
    }

    fn send_ptz_home(&self, cam: &Camera) {
        let Some(uri) = cam.onvif_device_url() else {
            return;
        };
        let state = self.ctx_data.state.clone();
        let cam_id = cam.id;
        let profile = cam
            .onvif_profile_token
            .clone()
            .unwrap_or_else(|| "profile_0".into());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let creds = state.directory.get_credentials(cam_id).await.ok().flatten();
            let ep = OnvifEndpoint {
                device_service_uri: uri,
                credentials: creds,
            };
            if let Err(e) = state.onvif.goto_home(&ep, &profile, 0.5).await {
                let _ = tx.send(UiEvent::Toast(format!("PTZ home failed: {e}"), true));
            }
        });
    }

    fn refresh_health(&mut self) {
        self.health_busy = true;
        let cams = self.cameras.clone();
        let probe = self.ctx_data.state.reachability.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let mut results = Vec::with_capacity(cams.len());
            for c in cams {
                let port = c.rtsp_main_uri.port().unwrap_or(554);
                let ok = probe.is_reachable(&c.host, port).await;
                results.push((c.id, ok));
            }
            let _ = tx.send(UiEvent::HealthResults(results));
        });
    }

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .default_width(210.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.heading(egui::RichText::new("Rust-IPC").strong());
                ui.label(
                    egui::RichText::new("OpenIPC Viewer in Rust")
                        .small()
                        .color(egui::Color32::from_gray(150)),
                );
                ui.separator();

                let nav_items = [
                    (NavPage::LiveGrid, "Live Grid"),
                    (NavPage::SingleView, "Single View + PTZ"),
                    (NavPage::Cameras, "Cameras & Library"),
                    (NavPage::Discovery, "Discovery"),
                    (NavPage::Majestic, "Majestic Control"),
                    (NavPage::Snapshots, "Snapshots"),
                    (NavPage::Recordings, "Recordings"),
                    (NavPage::Events, "Events"),
                    (NavPage::Health, "Health Center"),
                    (NavPage::Settings, "Settings & Web"),
                ];

                for (page, label) in nav_items {
                    let selected = self.page == page;
                    if ui.selectable_label(selected, label).clicked() {
                        self.page = page;
                        match page {
                            NavPage::LiveGrid => self.start_visible_streams(),
                            NavPage::Snapshots => self.load_snapshots(),
                            NavPage::Recordings => self.load_recordings(),
                            NavPage::Events => self.load_events(),
                            NavPage::Health => self.refresh_health(),
                            _ => {}
                        }
                    }
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(6.0);
                    let ff = resolve_ffmpeg(self.ctx_data.settings.ffmpeg_path.as_deref());
                    let ff_label = if ff.is_some() {
                        "FFmpeg: detected"
                    } else {
                        "FFmpeg: not found (Stills/HTTP mode)"
                    };
                    ui.label(egui::RichText::new(ff_label).small());
                    if self.web_cancel.is_some() {
                        ui.label(
                            egui::RichText::new(format!(
                                "Web Console: :{}",
                                self.ctx_data.settings.web_server_port
                            ))
                            .small()
                            .color(egui::Color32::from_rgb(56, 189, 248)),
                        );
                    }
                    ui.label(
                        egui::RichText::new(format!("{} camera(s)", self.cameras.len())).small(),
                    );
                    ui.separator();
                });
            });
    }

    fn load_snapshots(&self) {
        let repo = self.ctx_data.state.snapshots.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let list = repo.list(None, 200).await.unwrap_or_default();
            let _ = tx.send(UiEvent::SnapshotsLoaded(list));
        });
    }

    fn load_recordings(&self) {
        let repo = self.ctx_data.state.recordings.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let list = repo.list(None, None, None, false).await.unwrap_or_default();
            let _ = tx.send(UiEvent::RecordingsLoaded(list));
        });
    }

    fn load_events(&self) {
        let repo = self.ctx_data.state.events.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let list = repo.list(None, None, 200).await.unwrap_or_default();
            let _ = tx.send(UiEvent::EventsLoaded(list));
        });
    }

    fn render_live_grid(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.heading("Live Multi-Camera Grid");
            ui.separator();

            for (idx, layout) in self.layouts.iter().enumerate() {
                if ui
                    .selectable_label(self.active_layout_idx == idx, &layout.name)
                    .clicked()
                {
                    self.active_layout_idx = idx;
                    self.grid_size = layout.grid_size;
                    self.restart_all_streams();
                }
            }

            ui.separator();
            for sz in 1..=5 {
                if ui
                    .selectable_label(self.grid_size == sz, format!("{sz}×{sz}"))
                    .clicked()
                {
                    self.grid_size = sz;
                    self.restart_all_streams();
                }
            }

            ui.separator();
            let mut stills = self.ctx_data.settings.stills_mode;
            if ui.checkbox(&mut stills, "Stills Mode (HTTP)").changed() {
                self.ctx_data.settings.stills_mode = stills;
                let _ = self
                    .ctx_data
                    .settings
                    .save(&self.ctx_data.paths.settings_path);
                self.restart_all_streams();
            }

            let mut auto_sd = self.ctx_data.settings.auto_sd_hd;
            if ui.checkbox(&mut auto_sd, "Auto SD/HD").changed() {
                self.ctx_data.settings.auto_sd_hd = auto_sd;
                let _ = self
                    .ctx_data
                    .settings
                    .save(&self.ctx_data.paths.settings_path);
                self.restart_all_streams();
            }

            if ui.button("Refresh Streams").clicked() {
                self.restart_all_streams();
            }
        });
        ui.separator();

        let visible: Vec<Camera> = self
            .cameras
            .iter()
            .filter(|c| c.included_in_grid)
            .cloned()
            .collect();

        if visible.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(60.0);
                ui.heading("No cameras in grid yet");
                ui.label("Add a camera manually or scan your network via Discovery.");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Add Camera").clicked() {
                        self.page = NavPage::Cameras;
                    }
                    if ui.button("Discover Cameras").clicked() {
                        self.page = NavPage::Discovery;
                    }
                });
            });
            return;
        }

        let cols = self.grid_size.max(1) as usize;
        let max_tiles = cols * cols;
        let avail = ui.available_size();
        let spacing = 8.0;
        let tile_w = ((avail.x - spacing * (cols as f32)) / cols as f32).max(160.0);
        let tile_h = (tile_w * 9.0 / 16.0).min(420.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("live_camera_grid")
                .spacing([spacing, spacing])
                .show(ui, |ui| {
                    for (idx, cam) in visible.iter().take(max_tiles).enumerate() {
                        let status = self.camera_status(cam.id);
                        let (status_txt, status_col) = Self::status_badge(status);
                        let telemetry = self.ctx_data.state.live.telemetry(cam.id);
                        let tex_id = self.sync_texture(ctx, cam.id);
                        let is_rec = self.ctx_data.state.rec_mgr.is_recording(cam.id);

                        egui::Frame::group(ui.style())
                            .fill(egui::Color32::from_rgb(13, 19, 29))
                            .show(ui, |ui| {
                                ui.set_width(tile_w);
                                ui.horizontal(|ui| {
                                    ui.colored_label(status_col, format!("● {status_txt}"));
                                    ui.strong(&cam.name);
                                    if telemetry.width > 0 {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{}×{} {:.1}fps",
                                                telemetry.width, telemetry.height, telemetry.fps
                                            ))
                                            .small(),
                                        );
                                    }
                                });

                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(tile_w - 8.0, tile_h),
                                    egui::Sense::click(),
                                );
                                ui.painter().rect_filled(
                                    rect,
                                    4.0,
                                    egui::Color32::from_rgb(6, 9, 14),
                                );

                                if let Some(tid) = tex_id {
                                    ui.painter().image(
                                        tid,
                                        rect,
                                        egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        ),
                                        egui::Color32::WHITE,
                                    );
                                } else {
                                    let msg = telemetry
                                        .last_error
                                        .as_deref()
                                        .unwrap_or("Waiting for frame...");
                                    ui.painter().text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        msg,
                                        egui::FontId::proportional(13.0),
                                        egui::Color32::from_gray(150),
                                    );
                                }

                                if resp.double_clicked() {
                                    self.open_single_view(cam.id);
                                }

                                ui.horizontal(|ui| {
                                    if ui.small_button("View").clicked() {
                                        self.open_single_view(cam.id);
                                    }
                                    if ui.small_button("Snapshot").clicked() {
                                        self.trigger_snapshot(cam.clone());
                                    }
                                    let rec_label = if is_rec { "■ Stop" } else { "● Rec" };
                                    if ui.small_button(rec_label).clicked() {
                                        self.toggle_recording(cam.clone());
                                    }
                                    if cam.is_majestic && ui.small_button("Majestic").clicked() {
                                        self.majestic_cam_id = Some(cam.id);
                                        self.page = NavPage::Majestic;
                                        self.load_majestic(cam.id);
                                    }
                                });
                            });

                        if (idx + 1) % cols == 0 {
                            ui.end_row();
                        }
                    }
                });
        });
    }

    fn render_single_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Single Camera & PTZ");
            ui.separator();
            let current_name = self
                .selected_camera_id
                .and_then(|id| self.cameras.iter().find(|c| c.id == id))
                .map(|c| c.name.clone())
                .unwrap_or_else(|| "Select Camera".to_string());

            egui::ComboBox::from_id_salt("single_cam_picker")
                .selected_text(current_name)
                .show_ui(ui, |ui| {
                    let cams = self.cameras.clone();
                    for c in cams {
                        if ui
                            .selectable_label(self.selected_camera_id == Some(c.id), &c.name)
                            .clicked()
                        {
                            self.open_single_view(c.id);
                        }
                    }
                });

            ui.separator();
            ui.label(format!("Zoom: {:.1}×", self.zoom_viewport.zoom));
            if ui.button("Reset Zoom").clicked() {
                self.zoom_viewport.reset();
            }
        });
        ui.separator();

        let Some(cam) = self
            .selected_camera_id
            .and_then(|id| self.cameras.iter().find(|c| c.id == id))
            .cloned()
        else {
            ui.label("Select or add a camera first.");
            return;
        };

        let tex_id = self.sync_texture(ctx, cam.id);
        let telemetry = self.ctx_data.state.live.telemetry(cam.id);

        ui.columns(2, |cols| {
            // Left: Video canvas with 1x..8x digital zoom & pan
            let avail = cols[0].available_size();
            let canvas_size = egui::vec2(avail.x.max(320.0), (avail.y - 36.0).max(240.0));
            let (rect, resp) =
                cols[0].allocate_exact_size(canvas_size, egui::Sense::click_and_drag());

            self.zoom_viewport
                .set_view_size(rect.width() as f64, rect.height() as f64);
            if telemetry.width > 0 && telemetry.height > 0 {
                self.zoom_viewport
                    .set_content_aspect(telemetry.width as f64 / telemetry.height as f64);
            }

            if resp.hovered() {
                let scroll = ctx.input(|i| i.smooth_scroll_delta.y);
                if scroll.abs() > 0.1 {
                    let factor = if scroll > 0.0 { 1.15 } else { 1.0 / 1.15 };
                    if let Some(pointer) = ctx.input(|i| i.pointer.hover_pos()) {
                        self.zoom_viewport.zoom_at(
                            (pointer.x - rect.min.x) as f64,
                            (pointer.y - rect.min.y) as f64,
                            factor,
                        );
                    }
                }
            }
            if resp.dragged() {
                let delta = resp.drag_delta();
                self.zoom_viewport
                    .pan_by_screen(delta.x as f64, delta.y as f64);
            }

            cols[0]
                .painter()
                .rect_filled(rect, 4.0, egui::Color32::from_rgb(5, 8, 12));

            if let Some(tid) = tex_id {
                let (vx, vy, vw, vh) = self.zoom_viewport.visible_content();
                let uv = egui::Rect::from_min_max(
                    egui::pos2(vx as f32, vy as f32),
                    egui::pos2((vx + vw) as f32, (vy + vh) as f32),
                );
                cols[0].painter().image(tid, rect, uv, egui::Color32::WHITE);

                // Minimap overlay when zoomed > 1x
                if self.zoom_viewport.is_zoomed() {
                    let mini_w = 120.0;
                    let mini_h = 68.0;
                    let mini = egui::Rect::from_min_size(
                        egui::pos2(rect.max.x - mini_w - 10.0, rect.max.y - mini_h - 10.0),
                        egui::vec2(mini_w, mini_h),
                    );
                    cols[0]
                        .painter()
                        .rect_filled(mini, 3.0, egui::Color32::from_black_alpha(180));
                    cols[0].painter().rect_stroke(
                        mini,
                        3.0,
                        egui::Stroke::new(1.0_f32, egui::Color32::WHITE),
                        egui::StrokeKind::Inside,
                    );
                    let box_rect = egui::Rect::from_min_size(
                        egui::pos2(
                            mini.min.x + (vx as f32) * mini_w,
                            mini.min.y + (vy as f32) * mini_h,
                        ),
                        egui::vec2((vw as f32) * mini_w, (vh as f32) * mini_h),
                    );
                    cols[0].painter().rect_stroke(
                        box_rect,
                        1.0,
                        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(56, 189, 248)),
                        egui::StrokeKind::Inside,
                    );
                }
            } else {
                cols[0].painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Connecting stream... (scroll to zoom, drag to pan)",
                    egui::FontId::proportional(14.0),
                    egui::Color32::from_gray(160),
                );
            }

            cols[0].horizontal(|ui| {
                ui.label(format!(
                    "State: {:?} | Codec: {} | {}×{} | {:.1} fps | Frames: {}",
                    telemetry.state,
                    telemetry.codec.as_deref().unwrap_or("MJPEG/RTSP"),
                    telemetry.width,
                    telemetry.height,
                    telemetry.fps,
                    telemetry.frames_decoded
                ));
            });

            // Right: Controls + PTZ
            let ui = &mut cols[1];
            ui.group(|ui| {
                ui.heading("Camera Controls");
                ui.label(format!("Host: {} | RTSP: {}", cam.host, cam.rtsp_main_uri));
                ui.horizontal(|ui| {
                    if ui.button("Snapshot").clicked() {
                        self.trigger_snapshot(cam.clone());
                    }
                    let is_rec = self.ctx_data.state.rec_mgr.is_recording(cam.id);
                    if ui
                        .button(if is_rec {
                            "■ Stop Recording"
                        } else {
                            "● Record MP4"
                        })
                        .clicked()
                    {
                        self.toggle_recording(cam.clone());
                    }
                    if cam.is_majestic && ui.button("Open Majestic").clicked() {
                        self.majestic_cam_id = Some(cam.id);
                        self.page = NavPage::Majestic;
                        self.load_majestic(cam.id);
                    }
                });
            });

            ui.add_space(10.0);
            ui.group(|ui| {
                ui.heading("ONVIF PTZ");
                if !cam.has_ptz && !cam.onvif_enabled {
                    ui.label("PTZ not reported on this camera.");
                } else {
                    egui::Grid::new("ptz_pad_grid").show(ui, |ui| {
                        ui.label("");
                        if ui.button("  ▲  ").clicked() {
                            self.send_ptz_step(&cam, 0.0, 0.35, 0.0);
                        }
                        ui.label("");
                        ui.end_row();

                        if ui.button("  ◀  ").clicked() {
                            self.send_ptz_step(&cam, -0.35, 0.0, 0.0);
                        }
                        if ui.button(" Home ").clicked() {
                            self.send_ptz_home(&cam);
                        }
                        if ui.button("  ▶  ").clicked() {
                            self.send_ptz_step(&cam, 0.35, 0.0, 0.0);
                        }
                        ui.end_row();

                        if ui.button(" Z- ").clicked() {
                            self.send_ptz_step(&cam, 0.0, 0.0, -0.25);
                        }
                        if ui.button("  ▼  ").clicked() {
                            self.send_ptz_step(&cam, 0.0, -0.35, 0.0);
                        }
                        if ui.button(" Z+ ").clicked() {
                            self.send_ptz_step(&cam, 0.0, 0.0, 0.25);
                        }
                        ui.end_row();
                    });

                    ui.separator();
                    ui.label("Presets:");
                    ui.horizontal(|ui| {
                        ui.text_edit_singleline(&mut self.new_preset_name);
                        if ui.button("Save Preset").clicked()
                            && !self.new_preset_name.trim().is_empty()
                        {
                            if let Some(uri) = cam.onvif_device_url() {
                                let state = self.ctx_data.state.clone();
                                let pname = self.new_preset_name.trim().to_string();
                                let profile = cam
                                    .onvif_profile_token
                                    .clone()
                                    .unwrap_or_else(|| "profile_0".into());
                                let cam_id = cam.id;
                                let tx = self.tx.clone();
                                self.rt.spawn(async move {
                                    let creds = state
                                        .directory
                                        .get_credentials(cam_id)
                                        .await
                                        .ok()
                                        .flatten();
                                    let ep = OnvifEndpoint {
                                        device_service_uri: uri,
                                        credentials: creds,
                                    };
                                    if state.onvif.set_preset(&ep, &profile, &pname).await.is_ok() {
                                        if let Ok(list) =
                                            state.onvif.get_presets(&ep, &profile).await
                                        {
                                            let _ = tx.send(UiEvent::PtzPresets(list));
                                        }
                                    }
                                });
                            }
                        }
                    });
                    for p in &self.ptz_presets {
                        if ui.button(format!("Go to {}", p.name)).clicked() {
                            if let Some(uri) = cam.onvif_device_url() {
                                let state = self.ctx_data.state.clone();
                                let token = p.token.clone();
                                let profile = cam
                                    .onvif_profile_token
                                    .clone()
                                    .unwrap_or_else(|| "profile_0".into());
                                let cam_id = cam.id;
                                self.rt.spawn(async move {
                                    let creds = state
                                        .directory
                                        .get_credentials(cam_id)
                                        .await
                                        .ok()
                                        .flatten();
                                    let ep = OnvifEndpoint {
                                        device_service_uri: uri,
                                        credentials: creds,
                                    };
                                    let _ = state.onvif.goto_preset(&ep, &profile, &token).await;
                                });
                            }
                        }
                    }
                }
            });
        });
    }

    fn render_cameras(&mut self, ui: &mut egui::Ui) {
        ui.heading("Camera Library & Add Camera");
        ui.separator();

        ui.group(|ui| {
            ui.strong("Add / Probe Camera");
            ui.horizontal_wrapped(|ui| {
                ui.label("Host or rtsp://:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.add_target)
                        .hint_text("192.168.1.10 or rtsp://root:12345@192.168.1.10/stream=0"),
                );
                ui.label("Name:");
                ui.text_edit_singleline(&mut self.add_name);
                ui.label("HTTP Port:");
                ui.add(egui::TextEdit::singleline(&mut self.add_http_port).desired_width(48.0));
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Username:");
                ui.text_edit_singleline(&mut self.add_user);
                ui.label("Password:");
                ui.add(egui::TextEdit::singleline(&mut self.add_pass).password(true));

                if ui
                    .add_enabled(!self.probe_busy, egui::Button::new("Connect & Auto-Detect"))
                    .clicked()
                    && !self.add_target.trim().is_empty()
                {
                    self.probe_busy = true;
                    let target = self.add_target.clone();
                    let hp = self.add_http_port.trim().parse::<u16>().ok();
                    let creds = (!self.add_user.trim().is_empty())
                        .then(|| CameraCredentials::new(self.add_user.trim(), &self.add_pass));
                    let probe_svc = self.ctx_data.state.probe_svc.clone();
                    let tx = self.tx.clone();
                    self.rt.spawn(async move {
                        let res = probe_svc
                            .probe(&target, hp, None, creds)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx.send(UiEvent::ProbeDone(res));
                    });
                }

                if ui.button("Save Camera").clicked() && !self.add_target.trim().is_empty() {
                    let creds = (!self.add_user.trim().is_empty())
                        .then(|| CameraCredentials::new(self.add_user.trim(), &self.add_pass));
                    let name_ov = (!self.add_name.trim().is_empty())
                        .then(|| self.add_name.trim().to_string());

                    let req = if let Some(probe) = self.last_probe.take() {
                        CameraProbeService::to_new_camera_request(probe, name_ov, creds)
                    } else if let Ok(parsed) = parse_rtsp_link(&self.add_target) {
                        NewCameraRequest {
                            group_id: None,
                            name: name_ov.unwrap_or_else(|| format!("Camera ({})", parsed.host)),
                            host: parsed.host,
                            onvif_port: None,
                            http_port: self.add_http_port.trim().parse().unwrap_or(80),
                            rtsp_main_uri: parsed.clean_uri,
                            rtsp_sub_uri: None,
                            credentials: creds.or(parsed.credentials),
                            onvif_enabled: false,
                            onvif_profile_token: None,
                            chip_model: None,
                            firmware_version: None,
                            included_in_grid: true,
                            has_ptz: false,
                            is_majestic: false,
                            ssh_port: Some(22),
                            stream_quality_override: StreamQualityOverride::Auto,
                            analytics: AnalyticsSettings::default(),
                            has_audio_in: false,
                            has_audio_out: false,
                        }
                    } else {
                        let host = self.add_target.trim().to_string();
                        let hp = self.add_http_port.trim().parse().unwrap_or(80);
                        let main_uri = Url::parse(&format!("rtsp://{host}:554/stream=0"))
                            .unwrap_or_else(|_| {
                                Url::parse("rtsp://127.0.0.1:554/stream=0").unwrap()
                            });
                        NewCameraRequest {
                            group_id: None,
                            name: name_ov.unwrap_or_else(|| format!("Camera ({host})")),
                            host,
                            onvif_port: None,
                            http_port: hp,
                            rtsp_main_uri: main_uri,
                            rtsp_sub_uri: None,
                            credentials: creds,
                            onvif_enabled: false,
                            onvif_profile_token: None,
                            chip_model: None,
                            firmware_version: None,
                            included_in_grid: true,
                            has_ptz: false,
                            is_majestic: false,
                            ssh_port: Some(22),
                            stream_quality_override: StreamQualityOverride::Auto,
                            analytics: AnalyticsSettings::default(),
                            has_audio_in: false,
                            has_audio_out: false,
                        }
                    };

                    let state = self.ctx_data.state.clone();
                    let tx = self.tx.clone();
                    self.rt.spawn(async move {
                        match state.directory.add_camera(req).await {
                            Ok(cam) => {
                                let _ = tx.send(UiEvent::Toast(
                                    format!("Added camera '{}'", cam.name),
                                    false,
                                ));
                                let cameras =
                                    state.directory.list_cameras().await.unwrap_or_default();
                                let groups =
                                    state.directory.groups.get_all().await.unwrap_or_default();
                                let layouts =
                                    state.directory.layouts.get_all().await.unwrap_or_default();
                                let mut tiles = HashMap::new();
                                for l in &layouts {
                                    tiles.insert(
                                        l.id,
                                        state
                                            .directory
                                            .layouts
                                            .get_tiles(l.id)
                                            .await
                                            .unwrap_or_default(),
                                    );
                                }
                                let _ = tx.send(UiEvent::LibraryLoaded {
                                    cameras,
                                    groups,
                                    layouts,
                                    tiles,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(UiEvent::Toast(format!("Save failed: {e}"), true));
                            }
                        }
                    });
                    self.add_target.clear();
                    self.add_name.clear();
                }
            });
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label("Search:");
            ui.text_edit_singleline(&mut self.search_query);
        });
        ui.separator();

        let query = self.search_query.to_ascii_lowercase();
        let cams: Vec<Camera> = self
            .cameras
            .iter()
            .filter(|c| {
                query.is_empty()
                    || c.name.to_ascii_lowercase().contains(&query)
                    || c.host.to_ascii_lowercase().contains(&query)
            })
            .cloned()
            .collect();

        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("camera_library_table")
                .striped(true)
                .min_col_width(90.0)
                .show(ui, |ui| {
                    ui.strong("Name");
                    ui.strong("Host");
                    ui.strong("Capabilities");
                    ui.strong("RTSP Main");
                    ui.strong("Actions");
                    ui.end_row();

                    for cam in cams {
                        ui.label(&cam.name);
                        ui.label(&cam.host);
                        let mut caps = Vec::new();
                        if cam.is_majestic {
                            caps.push("Majestic");
                        }
                        if cam.onvif_enabled {
                            caps.push("ONVIF");
                        }
                        if cam.has_ptz {
                            caps.push("PTZ");
                        }
                        ui.label(if caps.is_empty() {
                            "RTSP".into()
                        } else {
                            caps.join(", ")
                        });
                        ui.label(cam.rtsp_main_uri.as_str());
                        ui.horizontal(|ui| {
                            if ui.small_button("View").clicked() {
                                self.open_single_view(cam.id);
                            }
                            if ui.small_button("Delete").clicked() {
                                let state = self.ctx_data.state.clone();
                                let tx = self.tx.clone();
                                let id = cam.id;
                                self.rt.spawn(async move {
                                    state.live.stop_session(id);
                                    let _ = state.directory.remove_camera(id).await;
                                    let cameras =
                                        state.directory.list_cameras().await.unwrap_or_default();
                                    let groups =
                                        state.directory.groups.get_all().await.unwrap_or_default();
                                    let layouts =
                                        state.directory.layouts.get_all().await.unwrap_or_default();
                                    let mut tiles = HashMap::new();
                                    for l in &layouts {
                                        tiles.insert(
                                            l.id,
                                            state
                                                .directory
                                                .layouts
                                                .get_tiles(l.id)
                                                .await
                                                .unwrap_or_default(),
                                        );
                                    }
                                    let _ = tx.send(UiEvent::LibraryLoaded {
                                        cameras,
                                        groups,
                                        layouts,
                                        tiles,
                                    });
                                });
                            }
                        });
                        ui.end_row();
                    }
                });
        });
    }

    fn render_discovery(&mut self, ui: &mut egui::Ui) {
        ui.heading("Network Camera Discovery");
        ui.separator();

        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.disc_ws, "ONVIF WS-Discovery");
            ui.checkbox(&mut self.disc_mdns, "mDNS");
            ui.checkbox(&mut self.disc_sweep, "Active Subnet Sweep");
            ui.label("Range:");
            ui.add(
                egui::TextEdit::singleline(&mut self.disc_range)
                    .hint_text("192.168.1.0/24 or blank for local"),
            );
            if ui
                .add_enabled(!self.disc_busy, egui::Button::new("Scan Network"))
                .clicked()
            {
                self.disc_busy = true;
                let opts = DiscoveryOptions {
                    timeout: Duration::from_secs(3),
                    enable_onvif_ws_discovery: self.disc_ws,
                    enable_mdns: self.disc_mdns,
                    enable_subnet_sweep: self.disc_sweep,
                    custom_ranges: (!self.disc_range.trim().is_empty())
                        .then(|| self.disc_range.trim().to_string()),
                };
                let agg = self.ctx_data.state.discovery.clone();
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    let devices = agg.scan(&opts).await;
                    let _ = tx.send(UiEvent::DiscoveryDone(devices));
                });
            }
        });
        ui.separator();

        if self.disc_busy {
            ui.spinner();
            ui.label("Scanning local network...");
        }

        let devices = self.discovered.clone();
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("discovery_grid")
                .striped(true)
                .min_col_width(110.0)
                .show(ui, |ui| {
                    ui.strong("Host");
                    ui.strong("Name / Model");
                    ui.strong("OpenIPC");
                    ui.strong("Protocols");
                    ui.strong("Action");
                    ui.end_row();

                    for dev in devices {
                        ui.label(&dev.host);
                        ui.label(
                            dev.name
                                .as_deref()
                                .or(dev.model.as_deref())
                                .unwrap_or("Unknown"),
                        );
                        ui.label(if dev.is_openipc {
                            "Yes (Majestic)"
                        } else {
                            "No"
                        });
                        ui.label(format!("{:?}", dev.protocols));
                        if ui.button("Add Camera").clicked() {
                            self.add_target = dev.host.clone();
                            self.add_name = dev
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("OpenIPC ({})", dev.host));
                            self.add_http_port = dev.http_port.unwrap_or(80).to_string();
                            self.page = NavPage::Cameras;
                        }
                        ui.end_row();
                    }
                });
        });
    }

    fn load_majestic(&mut self, cam_id: CameraId) {
        let Some(cam) = self.cameras.iter().find(|c| c.id == cam_id).cloned() else {
            return;
        };
        self.majestic_busy = true;
        let state = self.ctx_data.state.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let creds = state.directory.get_credentials(cam.id).await.ok().flatten();
            let Ok(ep) = MajesticHttpClient::build_endpoint(&cam.host, cam.http_port, creds) else {
                let _ = tx.send(UiEvent::MajesticLoaded(Err("invalid camera URL".into())));
                return;
            };
            match state.majestic.get_config(&ep).await {
                Ok(cfg) => {
                    let info = state.majestic.get_info(&ep).await.ok();
                    match MajesticConfigSchema::parse(&cfg.raw_json) {
                        Ok(model) => {
                            let _ = tx.send(UiEvent::MajesticLoaded(Ok((info, cfg, model))));
                        }
                        Err(e) => {
                            let _ = tx.send(UiEvent::MajesticLoaded(Err(e.to_string())));
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::MajesticLoaded(Err(e.to_string())));
                }
            }
        });
    }

    fn render_majestic(&mut self, ui: &mut egui::Ui) {
        ui.heading("OpenIPC Majestic Control Center");
        ui.separator();

        ui.horizontal_wrapped(|ui| {
            let selected_name = self
                .majestic_cam_id
                .and_then(|id| self.cameras.iter().find(|c| c.id == id))
                .map(|c| c.name.clone())
                .unwrap_or_else(|| "Select Camera".into());

            egui::ComboBox::from_id_salt("majestic_cam_combo")
                .selected_text(selected_name)
                .show_ui(ui, |ui| {
                    for c in &self.cameras {
                        if ui
                            .selectable_label(self.majestic_cam_id == Some(c.id), &c.name)
                            .clicked()
                        {
                            self.majestic_cam_id = Some(c.id);
                        }
                    }
                });

            if ui
                .add_enabled(!self.majestic_busy, egui::Button::new("Load Config"))
                .clicked()
            {
                if let Some(id) = self.majestic_cam_id {
                    self.load_majestic(id);
                }
            }

            if ui.button("Load /metrics").clicked() {
                if let Some(cam) = self
                    .majestic_cam_id
                    .and_then(|id| self.cameras.iter().find(|c| c.id == id))
                    .cloned()
                {
                    let state = self.ctx_data.state.clone();
                    let tx = self.tx.clone();
                    self.rt.spawn(async move {
                        let creds = state.directory.get_credentials(cam.id).await.ok().flatten();
                        if let Ok(ep) =
                            MajesticHttpClient::build_endpoint(&cam.host, cam.http_port, creds)
                        {
                            let res = state
                                .majestic
                                .get_metrics(&ep)
                                .await
                                .map(|raw| PrometheusTextParser::parse(&raw))
                                .map_err(|e| e.to_string());
                            let _ = tx.send(UiEvent::MajesticMetrics(res));
                        }
                    });
                }
            }

            ui.separator();
            ui.label("Night Mode:");
            for (mode, label) in [
                (NightMode::Day, "Day"),
                (NightMode::Night, "Night"),
                (NightMode::Auto, "Auto"),
            ] {
                if ui.button(label).clicked() {
                    if let Some(cam) = self
                        .majestic_cam_id
                        .and_then(|id| self.cameras.iter().find(|c| c.id == id))
                        .cloned()
                    {
                        let state = self.ctx_data.state.clone();
                        let tx = self.tx.clone();
                        self.rt.spawn(async move {
                            let creds =
                                state.directory.get_credentials(cam.id).await.ok().flatten();
                            if let Ok(ep) =
                                MajesticHttpClient::build_endpoint(&cam.host, cam.http_port, creds)
                            {
                                let res = state
                                    .majestic
                                    .set_night_mode(&ep, mode)
                                    .await
                                    .map(|()| format!("Night mode set to {label}"))
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(UiEvent::MajesticSaved(res));
                            }
                        });
                    }
                }
            }

            ui.checkbox(&mut self.majestic_show_raw, "Raw JSON");
        });

        if let Some(info) = &self.majestic_info {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "Model: {} | Chip: {} | Firmware: {} | Uptime: {}",
                    info.model.as_deref().unwrap_or("-"),
                    info.chip_model.as_deref().unwrap_or("-"),
                    info.firmware_version.as_deref().unwrap_or("-"),
                    info.uptime.as_deref().unwrap_or("-")
                ));
            });
        }
        ui.separator();

        if self.majestic_show_raw {
            egui::ScrollArea::vertical()
                .max_height(420.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.majestic_raw)
                            .code_editor()
                            .desired_width(f32::INFINITY),
                    );
                });
            if ui.button("Apply Raw config.json").clicked() {
                if let Some(cam) = self
                    .majestic_cam_id
                    .and_then(|id| self.cameras.iter().find(|c| c.id == id))
                    .cloned()
                {
                    let raw = self.majestic_raw.clone();
                    let state = self.ctx_data.state.clone();
                    let tx = self.tx.clone();
                    self.rt.spawn(async move {
                        let creds = state.directory.get_credentials(cam.id).await.ok().flatten();
                        if let Ok(ep) =
                            MajesticHttpClient::build_endpoint(&cam.host, cam.http_port, creds)
                        {
                            let res = state
                                .majestic
                                .update_raw_config(&ep, &raw)
                                .await
                                .map(|()| "Raw Majestic config applied".to_string())
                                .map_err(|e| e.to_string());
                            let _ = tx.send(UiEvent::MajesticSaved(res));
                        }
                    });
                }
            }
        } else if let Some(model) = self.majestic_model.clone() {
            ui.horizontal(|ui| {
                if ui.button("Apply Changed Fields").clicked() {
                    let edits: Vec<MajesticConfigFieldEdit> =
                        model.compute_edits(&self.majestic_edits);
                    if edits.is_empty() {
                        self.status_banner = Some(("No fields modified".into(), false));
                    } else if let Some(cam) = self
                        .majestic_cam_id
                        .and_then(|id| self.cameras.iter().find(|c| c.id == id))
                        .cloned()
                    {
                        if let Ok(updated) =
                            MajesticConfigSchema::apply_edits(&model.raw_json, &edits)
                        {
                            let count = edits.len();
                            let state = self.ctx_data.state.clone();
                            let tx = self.tx.clone();
                            self.rt.spawn(async move {
                                let creds =
                                    state.directory.get_credentials(cam.id).await.ok().flatten();
                                if let Ok(ep) = MajesticHttpClient::build_endpoint(
                                    &cam.host,
                                    cam.http_port,
                                    creds,
                                ) {
                                    let res = state
                                        .majestic
                                        .update_raw_config(&ep, &updated)
                                        .await
                                        .map(|()| format!("Applied {count} Majestic edit(s)"))
                                        .map_err(|e| e.to_string());
                                    let _ = tx.send(UiEvent::MajesticSaved(res));
                                }
                            });
                        }
                    }
                }
            });

            egui::ScrollArea::vertical()
                .max_height(380.0)
                .show(ui, |ui| {
                    for section in &model.sections {
                        let title = if section.name.is_empty() {
                            "root"
                        } else {
                            &section.name
                        };
                        egui::CollapsingHeader::new(title)
                            .default_open(matches!(title, "video0" | "isp" | "rtsp" | "audio"))
                            .show(ui, |ui| {
                                egui::Grid::new(format!("maj_sec_{title}")).show(ui, |ui| {
                                    for field in &section.fields {
                                        let path = field.path();
                                        let label = if field.requires_restart {
                                            format!("{} (restart)", field.key)
                                        } else {
                                            field.key.clone()
                                        };
                                        ui.label(label);
                                        let val = self
                                            .majestic_edits
                                            .entry(path.clone())
                                            .or_insert_with(|| field.value.clone());
                                        match field.kind {
                                            MajesticFieldKind::Bool => {
                                                let mut b = val.eq_ignore_ascii_case("true");
                                                if ui.checkbox(&mut b, "").changed() {
                                                    *val = b.to_string();
                                                }
                                            }
                                            MajesticFieldKind::Enum => {
                                                let opts =
                                                    field.options.clone().unwrap_or_default();
                                                egui::ComboBox::from_id_salt(&path)
                                                    .selected_text(val.as_str())
                                                    .show_ui(ui, |ui| {
                                                        for o in opts {
                                                            ui.selectable_value(val, o.clone(), o);
                                                        }
                                                    });
                                            }
                                            _ => {
                                                ui.text_edit_singleline(val);
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });
                            });
                    }
                });
        }

        if !self.majestic_metrics.is_empty() {
            ui.separator();
            ui.strong("Prometheus /metrics");
            egui::ScrollArea::vertical()
                .max_height(180.0)
                .show(ui, |ui| {
                    for m in &self.majestic_metrics {
                        ui.label(format!(
                            "{}{} = {}",
                            m.name,
                            m.labels.as_deref().unwrap_or(""),
                            m.value
                        ));
                    }
                });
        }
    }

    fn render_snapshots(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Snapshots Gallery");
            if ui.button("Refresh").clicked() {
                self.load_snapshots();
            }
        });
        ui.separator();
        if self.snapshots.is_empty() {
            ui.label("No snapshots captured yet.");
            return;
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for snap in &self.snapshots {
                ui.group(|ui| {
                    ui.label(format!(
                        "{} | {}×{} | {}",
                        snap.taken_at.format("%Y-%m-%d %H:%M:%S UTC"),
                        snap.width,
                        snap.height,
                        snap.path
                    ));
                });
            }
        });
    }

    fn render_recordings(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Recordings Archive");
            if ui.button("Refresh").clicked() {
                self.load_recordings();
            }
        });
        ui.separator();
        if self.recordings.is_empty() {
            ui.label(
                "No recordings yet. Recording uses FFmpeg (-c:v copy) to write segmented MP4s.",
            );
            return;
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("rec_table").striped(true).show(ui, |ui| {
                ui.strong("Started");
                ui.strong("Codec");
                ui.strong("Size");
                ui.strong("File Path");
                ui.end_row();
                for r in &self.recordings {
                    ui.label(r.started_at.format("%Y-%m-%d %H:%M:%S").to_string());
                    ui.label(r.codec.as_deref().unwrap_or("-"));
                    ui.label(format!("{} KB", r.size_bytes / 1024));
                    ui.label(&r.file_path);
                    ui.end_row();
                }
            });
        });
    }

    fn render_events(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Events Timeline");
            if ui.button("Refresh").clicked() {
                self.load_events();
            }
            if let Some(cam) = self.cameras.first().cloned() {
                if ui.button("Log Test Motion Event").clicked() {
                    let repo = self.ctx_data.state.events.clone();
                    let tx = self.tx.clone();
                    self.rt.spawn(async move {
                        let ev = CameraEvent {
                            id: Uuid::new_v4(),
                            camera_id: cam.id,
                            kind: EventKind::Motion,
                            severity: EventSeverity::Info,
                            occurred_at: Utc::now(),
                            ended_at: None,
                            source: Some("manual".into()),
                            summary: Some(format!("Manual motion marker on {}", cam.name)),
                        };
                        let _ = repo.insert(&ev).await;
                        let list = repo.list(None, None, 200).await.unwrap_or_default();
                        let _ = tx.send(UiEvent::EventsLoaded(list));
                    });
                }
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("events_table")
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("Time (UTC)");
                    ui.strong("Kind");
                    ui.strong("Source");
                    ui.strong("Summary");
                    ui.end_row();
                    for ev in &self.events {
                        ui.label(ev.occurred_at.format("%Y-%m-%d %H:%M:%S").to_string());
                        ui.label(format!("{:?}", ev.kind));
                        ui.label(ev.source.as_deref().unwrap_or("-"));
                        ui.label(ev.summary.as_deref().unwrap_or("-"));
                        ui.end_row();
                    }
                });
        });
    }

    fn render_health(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Health Center");
            if ui
                .add_enabled(!self.health_busy, egui::Button::new("Probe All Cameras"))
                .clicked()
            {
                self.refresh_health();
            }
        });
        ui.separator();

        let statuses: Vec<CameraStatus> = self
            .cameras
            .iter()
            .map(|c| self.camera_status(c.id))
            .collect();
        let rollup = HealthRollup::from_statuses(statuses);

        ui.horizontal(|ui| {
            ui.label(format!("Total: {}", rollup.total));
            ui.colored_label(
                egui::Color32::from_rgb(34, 197, 94),
                format!("Online: {}", rollup.online),
            );
            ui.colored_label(
                egui::Color32::from_rgb(245, 158, 11),
                format!("Attention: {}", rollup.attention),
            );
            ui.colored_label(
                egui::Color32::from_rgb(239, 68, 68),
                format!("Offline: {}", rollup.offline),
            );
        });
        ui.separator();

        egui::Grid::new("health_table")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("Camera");
                ui.strong("Host");
                ui.strong("Status");
                ui.end_row();
                for cam in &self.cameras {
                    let st = self.camera_status(cam.id);
                    let (txt, col) = Self::status_badge(st);
                    ui.label(&cam.name);
                    ui.label(&cam.host);
                    ui.colored_label(col, txt);
                    ui.end_row();
                }
            });
    }

    fn render_settings(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.heading("Settings & Self-Hosted Web Console");
        ui.separator();

        ui.group(|ui| {
            ui.strong("Appearance & Video");
            ui.horizontal(|ui| {
                ui.label("Theme:");
                if ui
                    .selectable_label(self.ctx_data.settings.theme == ThemeMode::Dark, "Dark")
                    .clicked()
                {
                    self.ctx_data.settings.theme = ThemeMode::Dark;
                    ctx.set_visuals(egui::Visuals::dark());
                    let _ = self
                        .ctx_data
                        .settings
                        .save(&self.ctx_data.paths.settings_path);
                }
                if ui
                    .selectable_label(self.ctx_data.settings.theme == ThemeMode::Light, "Light")
                    .clicked()
                {
                    self.ctx_data.settings.theme = ThemeMode::Light;
                    ctx.set_visuals(egui::Visuals::light());
                    let _ = self
                        .ctx_data
                        .settings
                        .save(&self.ctx_data.paths.settings_path);
                }
            });
            ui.horizontal(|ui| {
                ui.label("FFmpeg binary path (optional override):");
                ui.text_edit_singleline(&mut self.ffmpeg_path_input);
                if ui.button("Apply").clicked() {
                    let val = (!self.ffmpeg_path_input.trim().is_empty())
                        .then(|| self.ffmpeg_path_input.trim().to_string());
                    self.ctx_data.settings.ffmpeg_path = val.clone();
                    self.ctx_data.state.live.set_ffmpeg_override(val);
                    let _ = self
                        .ctx_data
                        .settings
                        .save(&self.ctx_data.paths.settings_path);
                    self.status_banner = Some(("FFmpeg setting updated".into(), false));
                }
            });
        });

        ui.add_space(10.0);
        ui.group(|ui| {
            ui.strong("Embedded Web Console (Axum)");
            ui.horizontal(|ui| {
                ui.label("Port:");
                ui.add(egui::TextEdit::singleline(&mut self.web_port_input).desired_width(70.0));
                ui.checkbox(
                    &mut self.ctx_data.settings.web_server_lan,
                    "Expose on LAN (0.0.0.0)",
                );
            });
            if let Some(pw) = &self.ctx_data.generated_admin_password {
                ui.label(format!("Initial Web Console login: admin / {pw}"));
            }
            ui.horizontal(|ui| {
                if self.web_cancel.is_none() {
                    if ui.button("Start Web Server").clicked() {
                        let port = self.web_port_input.trim().parse::<u16>().unwrap_or(8787);
                        self.ctx_data.settings.web_server_port = port;
                        let _ = self
                            .ctx_data
                            .settings
                            .save(&self.ctx_data.paths.settings_path);
                        let token = CancellationToken::new();
                        let opts = WebServerOptions {
                            port,
                            bind_lan: self.ctx_data.settings.web_server_lan,
                        };
                        let state = self.ctx_data.state.clone();
                        let shutdown = token.clone();
                        self.rt.spawn(async move {
                            let _ = run_web_server(state, opts, shutdown).await;
                        });
                        self.web_cancel = Some(token);
                        self.status_banner = Some((
                            format!("Web console listening on http://127.0.0.1:{port}"),
                            false,
                        ));
                    }
                } else if ui.button("Stop Web Server").clicked() {
                    if let Some(tok) = self.web_cancel.take() {
                        tok.cancel();
                    }
                    self.status_banner = Some(("Web console stopped".into(), false));
                }
            });
        });

        ui.add_space(10.0);
        ui.label(format!("Data root: {}", self.ctx_data.paths.root.display()));
    }
}

impl eframe::App for RustIpcApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_events();

        if matches!(self.page, NavPage::LiveGrid | NavPage::SingleView) && !self.cameras.is_empty()
        {
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        self.render_sidebar(ctx);

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some((msg, is_err)) = self.status_banner.clone() {
                let col = if is_err {
                    egui::Color32::from_rgb(239, 68, 68)
                } else {
                    egui::Color32::from_rgb(56, 189, 248)
                };
                ui.horizontal(|ui| {
                    ui.colored_label(col, msg);
                    if ui.small_button("✕").clicked() {
                        self.status_banner = None;
                    }
                });
                ui.separator();
            }

            match self.page {
                NavPage::LiveGrid => self.render_live_grid(ctx, ui),
                NavPage::SingleView => self.render_single_view(ctx, ui),
                NavPage::Cameras => self.render_cameras(ui),
                NavPage::Discovery => self.render_discovery(ui),
                NavPage::Majestic => self.render_majestic(ui),
                NavPage::Snapshots => self.render_snapshots(ui),
                NavPage::Recordings => self.render_recordings(ui),
                NavPage::Events => self.render_events(ui),
                NavPage::Health => self.render_health(ui),
                NavPage::Settings => self.render_settings(ctx, ui),
            }
        });
    }
}
