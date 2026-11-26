use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use openipc_core::entities::{
    AnalyticsSettings, Camera, CameraCredentials, CameraGroup, CameraId, EventId, GridLayout,
    GroupId, LayoutId, LayoutTile, NewCameraRequest, RecordingId, SnapshotId,
    StreamQualityOverride, UpdateCameraRequest,
};
use openipc_core::events::{CameraEvent, EventKind, EventSeverity};
use openipc_core::recording::Recording;
use openipc_core::snapshots::{Snapshot, SnapshotKind, SnapshotSource};
use openipc_core::traits::{
    CameraRepository, EventRepository, GroupRepository, LayoutRepository, RecordingRepository,
    SecretsStore, SnapshotRepository,
};
use openipc_core::{CoreError, CoreResult};
use rusqlite::{params, OptionalExtension, Row};
use url::Url;
use uuid::Uuid;

use crate::db::SqliteDb;

fn sql_err(ctx: &str, err: rusqlite::Error) -> CoreError {
    CoreError::Storage(format!("{ctx}: {err}"))
}

fn parse_dt(raw: String) -> CoreResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| CoreError::Storage(format!("invalid datetime '{raw}': {e}")))
}

fn parse_uuid(raw: String) -> CoreResult<Uuid> {
    Uuid::parse_str(&raw).map_err(|e| CoreError::Storage(format!("invalid uuid '{raw}': {e}")))
}

#[derive(Clone)]
pub struct SqliteCameraRepository {
    db: SqliteDb,
}

impl SqliteCameraRepository {
    pub fn new(db: SqliteDb) -> Self {
        Self { db }
    }

    fn map_row(row: &Row<'_>) -> rusqlite::Result<Camera> {
        let id_str: String = row.get("Id")?;
        let main_str: String = row.get("RtspMainUri")?;
        let sub_str: Option<String> = row.get("RtspSubUri")?;
        let created_str: String = row.get("CreatedAt")?;
        let updated_str: String = row.get("UpdatedAt")?;
        let ai_classes_csv: Option<String> = row.get("AiClasses")?;

        let id = Uuid::parse_str(&id_str).unwrap_or_default();
        let rtsp_main_uri = Url::parse(&main_str)
            .unwrap_or_else(|_| Url::parse("rtsp://127.0.0.1/stream=0").unwrap());
        let rtsp_sub_uri = sub_str.and_then(|s| Url::parse(&s).ok());
        let created_at = DateTime::parse_from_rfc3339(&created_str)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        let updated_at = DateTime::parse_from_rfc3339(&updated_str)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());

        let onvif_port: Option<i64> = row.get("OnvifPort")?;
        let http_port: i64 = row.get("HttpPort")?;
        let ssh_port: Option<i64> = row.get("SshPort")?;
        let ai_fps: i64 = row.get("AiFps")?;
        let ai_post: i64 = row.get("AiPostEventSeconds")?;
        let ai_thresh: f64 = row.get("AiThreshold")?;

        Ok(Camera {
            id,
            group_id: row.get("GroupId")?,
            name: row.get("Name")?,
            host: row.get("Host")?,
            onvif_port: onvif_port.and_then(|p| u16::try_from(p).ok()),
            http_port: u16::try_from(http_port).unwrap_or(80),
            rtsp_main_uri,
            rtsp_sub_uri,
            username_ref: row.get("UsernameRef")?,
            password_ref: row.get("PasswordRef")?,
            onvif_enabled: row.get::<_, i64>("OnvifEnabled")? != 0,
            onvif_profile_token: row.get("OnvifProfileToken")?,
            chip_model: row.get("ChipModel")?,
            firmware_version: row.get("FirmwareVersion")?,
            included_in_grid: row.get::<_, i64>("IncludedInGrid")? != 0,
            has_ptz: row.get::<_, i64>("HasPtz")? != 0,
            is_majestic: row.get::<_, i64>("IsMajestic")? != 0,
            sort_order: row.get("SortOrder")?,
            created_at,
            updated_at,
            stream_quality_override: StreamQualityOverride::from_i32(
                row.get("StreamQualityOverride")?,
            ),
            ssh_port: ssh_port.and_then(|p| u16::try_from(p).ok()),
            analytics: AnalyticsSettings {
                enabled: row.get::<_, i64>("AiEnabled")? != 0,
                classes: AnalyticsSettings::parse_classes_csv(ai_classes_csv.as_deref()),
                threshold: ai_thresh as f32,
                fps: u32::try_from(ai_fps).unwrap_or(3),
                auto_record: row.get::<_, i64>("AiAutoRecord")? != 0,
                post_event_seconds: u32::try_from(ai_post).unwrap_or(15),
            },
            has_audio_in: row.get::<_, i64>("HasAudioIn")? != 0,
            has_audio_out: row.get::<_, i64>("HasAudioOut")? != 0,
        })
    }
}

#[async_trait]
impl CameraRepository for SqliteCameraRepository {
    async fn get_all(&self) -> CoreResult<Vec<Camera>> {
        self.db
            .run(|conn| {
                let mut stmt = conn
                    .prepare("SELECT * FROM Cameras ORDER BY SortOrder, Name COLLATE NOCASE")
                    .map_err(|e| sql_err("prepare get_all cameras", e))?;
                let rows = stmt
                    .query_map([], Self::map_row)
                    .map_err(|e| sql_err("query cameras", e))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| sql_err("map camera row", e))?);
                }
                Ok(out)
            })
            .await
    }

    async fn get(&self, id: CameraId) -> CoreResult<Option<Camera>> {
        self.db
            .run(move |conn| {
                conn.query_row(
                    "SELECT * FROM Cameras WHERE Id = ?1",
                    [id.to_string()],
                    Self::map_row,
                )
                .optional()
                .map_err(|e| sql_err("get camera", e))
            })
            .await
    }

    async fn insert(&self, req: &NewCameraRequest, id: CameraId) -> CoreResult<Camera> {
        let req = req.clone();
        self.db
            .run(move |conn| {
                let now = Utc::now().to_rfc3339();
                let next_order: i32 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(SortOrder), -1) + 1 FROM Cameras",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let has_creds = req.credentials.is_some();
                let user_ref = has_creds.then(|| format!("cam:{id}:username"));
                let pass_ref = has_creds.then(|| format!("cam:{id}:password"));

                conn.execute(
                    "INSERT INTO Cameras (
                        Id, GroupId, Name, Host, OnvifPort, HttpPort,
                        RtspMainUri, RtspSubUri, UsernameRef, PasswordRef,
                        OnvifEnabled, OnvifProfileToken, ChipModel, FirmwareVersion,
                        IncludedInGrid, HasPtz, IsMajestic, SortOrder, CreatedAt, UpdatedAt,
                        StreamQualityOverride, SshPort,
                        AiEnabled, AiClasses, AiThreshold, AiFps, AiAutoRecord, AiPostEventSeconds,
                        HasAudioIn, HasAudioOut
                    ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6,
                        ?7, ?8, ?9, ?10,
                        ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17, ?18, ?19, ?20,
                        ?21, ?22,
                        ?23, ?24, ?25, ?26, ?27, ?28,
                        ?29, ?30
                    )",
                    params![
                        id.to_string(),
                        req.group_id,
                        req.name,
                        req.host,
                        req.onvif_port.map(i64::from),
                        i64::from(req.http_port),
                        req.rtsp_main_uri.as_str(),
                        req.rtsp_sub_uri.as_ref().map(|u| u.as_str()),
                        user_ref,
                        pass_ref,
                        i64::from(req.onvif_enabled),
                        req.onvif_profile_token,
                        req.chip_model,
                        req.firmware_version,
                        i64::from(req.included_in_grid),
                        i64::from(req.has_ptz),
                        i64::from(req.is_majestic),
                        next_order,
                        &now,
                        &now,
                        req.stream_quality_override.as_i32(),
                        req.ssh_port.map(i64::from),
                        i64::from(req.analytics.enabled),
                        req.analytics.classes_csv(),
                        f64::from(req.analytics.threshold),
                        i64::from(req.analytics.fps),
                        i64::from(req.analytics.auto_record),
                        i64::from(req.analytics.post_event_seconds),
                        i64::from(req.has_audio_in),
                        i64::from(req.has_audio_out),
                    ],
                )
                .map_err(|e| sql_err("insert camera", e))?;

                conn.query_row(
                    "SELECT * FROM Cameras WHERE Id = ?1",
                    [id.to_string()],
                    Self::map_row,
                )
                .map_err(|e| sql_err("fetch inserted camera", e))
            })
            .await
    }

    async fn update(&self, id: CameraId, req: &UpdateCameraRequest) -> CoreResult<Camera> {
        let req = req.clone();
        self.db
            .run(move |conn| {
                let now = Utc::now().to_rfc3339();
                let (existing_user_ref, existing_pass_ref): (Option<String>, Option<String>) = conn
                    .query_row(
                        "SELECT UsernameRef, PasswordRef FROM Cameras WHERE Id = ?1",
                        [id.to_string()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| sql_err("check existing camera", e))?
                    .ok_or_else(|| CoreError::NotFound(format!("camera {id}")))?;

                let (user_ref, pass_ref) = if req.clear_credentials {
                    (None, None)
                } else if req.credentials.is_some() {
                    (
                        Some(format!("cam:{id}:username")),
                        Some(format!("cam:{id}:password")),
                    )
                } else {
                    (existing_user_ref, existing_pass_ref)
                };

                conn.execute(
                    "UPDATE Cameras SET
                        GroupId = ?2, Name = ?3, Host = ?4, OnvifPort = ?5, HttpPort = ?6,
                        RtspMainUri = ?7, RtspSubUri = ?8, UsernameRef = ?9, PasswordRef = ?10,
                        OnvifEnabled = ?11, OnvifProfileToken = ?12, ChipModel = ?13, FirmwareVersion = ?14,
                        IncludedInGrid = ?15, HasPtz = ?16, IsMajestic = ?17, SortOrder = ?18, UpdatedAt = ?19,
                        StreamQualityOverride = ?20, SshPort = ?21,
                        AiEnabled = ?22, AiClasses = ?23, AiThreshold = ?24, AiFps = ?25,
                        AiAutoRecord = ?26, AiPostEventSeconds = ?27,
                        HasAudioIn = ?28, HasAudioOut = ?29
                     WHERE Id = ?1",
                    params![
                        id.to_string(),
                        req.group_id,
                        req.name,
                        req.host,
                        req.onvif_port.map(i64::from),
                        i64::from(req.http_port),
                        req.rtsp_main_uri.as_str(),
                        req.rtsp_sub_uri.as_ref().map(|u| u.as_str()),
                        user_ref,
                        pass_ref,
                        i64::from(req.onvif_enabled),
                        req.onvif_profile_token,
                        req.chip_model,
                        req.firmware_version,
                        i64::from(req.included_in_grid),
                        i64::from(req.has_ptz),
                        i64::from(req.is_majestic),
                        req.sort_order,
                        now,
                        req.stream_quality_override.as_i32(),
                        req.ssh_port.map(i64::from),
                        i64::from(req.analytics.enabled),
                        req.analytics.classes_csv(),
                        f64::from(req.analytics.threshold),
                        i64::from(req.analytics.fps),
                        i64::from(req.analytics.auto_record),
                        i64::from(req.analytics.post_event_seconds),
                        i64::from(req.has_audio_in),
                        i64::from(req.has_audio_out),
                    ],
                )
                .map_err(|e| sql_err("update camera", e))?;

                conn.query_row(
                    "SELECT * FROM Cameras WHERE Id = ?1",
                    [id.to_string()],
                    Self::map_row,
                )
                .map_err(|e| sql_err("fetch updated camera", e))
            })
            .await
    }

    async fn delete(&self, id: CameraId) -> CoreResult<()> {
        self.db
            .run(move |conn| {
                conn.execute("DELETE FROM Cameras WHERE Id = ?1", [id.to_string()])
                    .map_err(|e| sql_err("delete camera", e))?;
                Ok(())
            })
            .await
    }
}

#[derive(Clone)]
pub struct SqliteGroupRepository {
    db: SqliteDb,
}

impl SqliteGroupRepository {
    pub fn new(db: SqliteDb) -> Self {
        Self { db }
    }
}

#[async_trait]
impl GroupRepository for SqliteGroupRepository {
    async fn get_all(&self) -> CoreResult<Vec<CameraGroup>> {
        self.db
            .run(|conn| {
                let mut stmt = conn
                    .prepare("SELECT Id, Name, SortOrder, CreatedAt FROM Groups ORDER BY SortOrder, Name COLLATE NOCASE")
                    .map_err(|e| sql_err("prepare get_all groups", e))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i32>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    })
                    .map_err(|e| sql_err("query groups", e))?;
                let mut out = Vec::new();
                for row in rows {
                    let (id, name, sort_order, created_raw) =
                        row.map_err(|e| sql_err("map group", e))?;
                    out.push(CameraGroup {
                        id,
                        name,
                        sort_order,
                        created_at: parse_dt(created_raw)?,
                    });
                }
                Ok(out)
            })
            .await
    }

    async fn create(&self, name: &str) -> CoreResult<CameraGroup> {
        let name = name.trim().to_string();
        self.db
            .run(move |conn| {
                let now = Utc::now();
                let next_order: i32 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(SortOrder), -1) + 1 FROM Groups",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                conn.execute(
                    "INSERT INTO Groups (Name, SortOrder, CreatedAt) VALUES (?1, ?2, ?3)",
                    params![&name, next_order, now.to_rfc3339()],
                )
                .map_err(|e| sql_err("insert group", e))?;
                let id = conn.last_insert_rowid();
                Ok(CameraGroup {
                    id,
                    name,
                    sort_order: next_order,
                    created_at: now,
                })
            })
            .await
    }

    async fn rename(&self, id: GroupId, name: &str) -> CoreResult<()> {
        let name = name.trim().to_string();
        self.db
            .run(move |conn| {
                conn.execute(
                    "UPDATE Groups SET Name = ?2 WHERE Id = ?1",
                    params![id, name],
                )
                .map_err(|e| sql_err("rename group", e))?;
                Ok(())
            })
            .await
    }

    async fn delete(&self, id: GroupId) -> CoreResult<()> {
        self.db
            .run(move |conn| {
                conn.execute("DELETE FROM Groups WHERE Id = ?1", [id])
                    .map_err(|e| sql_err("delete group", e))?;
                Ok(())
            })
            .await
    }
}

#[derive(Clone)]
pub struct SqliteLayoutRepository {
    db: SqliteDb,
}

impl SqliteLayoutRepository {
    pub fn new(db: SqliteDb) -> Self {
        Self { db }
    }
}

#[async_trait]
impl LayoutRepository for SqliteLayoutRepository {
    async fn get_all(&self) -> CoreResult<Vec<GridLayout>> {
        self.db
            .run(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT Id, Name, GridSize, SortOrder FROM Layouts ORDER BY SortOrder, Id",
                    )
                    .map_err(|e| sql_err("prepare get_all layouts", e))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok(GridLayout {
                            id: r.get(0)?,
                            name: r.get(1)?,
                            grid_size: r.get(2)?,
                            sort_order: r.get(3)?,
                        })
                    })
                    .map_err(|e| sql_err("query layouts", e))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| sql_err("map layout", e))?);
                }
                Ok(out)
            })
            .await
    }

    async fn get_tiles(&self, layout_id: LayoutId) -> CoreResult<Vec<LayoutTile>> {
        self.db
            .run(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT LayoutId, CameraId, Position FROM LayoutTiles WHERE LayoutId = ?1 ORDER BY Position",
                    )
                    .map_err(|e| sql_err("prepare get_tiles", e))?;
                let rows = stmt
                    .query_map([layout_id], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i32>(2)?))
                    })
                    .map_err(|e| sql_err("query tiles", e))?;
                let mut out = Vec::new();
                for r in rows {
                    let (lid, cid, pos) = r.map_err(|e| sql_err("map tile", e))?;
                    out.push(LayoutTile {
                        layout_id: lid,
                        camera_id: parse_uuid(cid)?,
                        position: pos,
                    });
                }
                Ok(out)
            })
            .await
    }

    async fn create(&self, name: &str, grid_size: i32) -> CoreResult<GridLayout> {
        let name = name.trim().to_string();
        let grid_size = grid_size.clamp(1, 5);
        self.db
            .run(move |conn| {
                let next_order: i32 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(SortOrder), -1) + 1 FROM Layouts",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                conn.execute(
                    "INSERT INTO Layouts (Name, GridSize, SortOrder) VALUES (?1, ?2, ?3)",
                    params![&name, grid_size, next_order],
                )
                .map_err(|e| sql_err("insert layout", e))?;
                Ok(GridLayout {
                    id: conn.last_insert_rowid(),
                    name,
                    grid_size,
                    sort_order: next_order,
                })
            })
            .await
    }

    async fn update(&self, id: LayoutId, name: &str, grid_size: i32) -> CoreResult<()> {
        let name = name.trim().to_string();
        let grid_size = grid_size.clamp(1, 5);
        self.db
            .run(move |conn| {
                conn.execute(
                    "UPDATE Layouts SET Name = ?2, GridSize = ?3 WHERE Id = ?1",
                    params![id, name, grid_size],
                )
                .map_err(|e| sql_err("update layout", e))?;
                Ok(())
            })
            .await
    }

    async fn delete(&self, id: LayoutId) -> CoreResult<()> {
        self.db
            .run(move |conn| {
                conn.execute("DELETE FROM Layouts WHERE Id = ?1", [id])
                    .map_err(|e| sql_err("delete layout", e))?;
                Ok(())
            })
            .await
    }

    async fn set_tiles(&self, layout_id: LayoutId, camera_ids: &[CameraId]) -> CoreResult<()> {
        let ids: Vec<String> = camera_ids.iter().map(|id| id.to_string()).collect();
        self.db
            .run(move |conn| {
                conn.execute("DELETE FROM LayoutTiles WHERE LayoutId = ?1", [layout_id])
                    .map_err(|e| sql_err("clear layout tiles", e))?;
                for (pos, cid) in ids.into_iter().enumerate() {
                    conn.execute(
                        "INSERT INTO LayoutTiles (LayoutId, CameraId, Position) VALUES (?1, ?2, ?3)",
                        params![layout_id, cid, pos as i32],
                    )
                    .map_err(|e| sql_err("insert layout tile", e))?;
                }
                Ok(())
            })
            .await
    }
}

#[derive(Clone)]
pub struct SqliteRecordingRepository {
    db: SqliteDb,
}

impl SqliteRecordingRepository {
    pub fn new(db: SqliteDb) -> Self {
        Self { db }
    }
}

#[async_trait]
impl RecordingRepository for SqliteRecordingRepository {
    async fn list(
        &self,
        camera_id: Option<CameraId>,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        motion_only: bool,
    ) -> CoreResult<Vec<Recording>> {
        self.db
            .run(move |conn| {
                let mut sql = String::from(
                    "SELECT Id, CameraId, FilePath, StartedAt, EndedAt, SizeBytes, Codec, HasMotion FROM Recordings WHERE 1=1",
                );
                let mut bind: Vec<String> = Vec::new();
                if let Some(cid) = camera_id {
                    bind.push(cid.to_string());
                    sql.push_str(&format!(" AND CameraId = ?{}", bind.len()));
                }
                if let Some(f) = from {
                    bind.push(f.to_rfc3339());
                    sql.push_str(&format!(" AND StartedAt >= ?{}", bind.len()));
                }
                if let Some(t) = to {
                    bind.push(t.to_rfc3339());
                    sql.push_str(&format!(" AND StartedAt <= ?{}", bind.len()));
                }
                if motion_only {
                    sql.push_str(" AND HasMotion = 1");
                }
                sql.push_str(" ORDER BY StartedAt DESC LIMIT 500");

                let mut stmt = conn.prepare(&sql).map_err(|e| sql_err("prepare list recordings", e))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, i64>(7)?,
                        ))
                    })
                    .map_err(|e| sql_err("query recordings", e))?;

                let mut out = Vec::new();
                for row in rows {
                    let (id_s, cid_s, path, start_s, end_s, size, codec, motion) =
                        row.map_err(|e| sql_err("map recording", e))?;
                    out.push(Recording {
                        id: parse_uuid(id_s)?,
                        camera_id: parse_uuid(cid_s)?,
                        file_path: path,
                        started_at: parse_dt(start_s)?,
                        ended_at: end_s.map(parse_dt).transpose()?,
                        size_bytes: u64::try_from(size).unwrap_or(0),
                        codec,
                        has_motion: motion != 0,
                    });
                }
                Ok(out)
            })
            .await
    }

    async fn get(&self, id: RecordingId) -> CoreResult<Option<Recording>> {
        self.db
            .run(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT Id, CameraId, FilePath, StartedAt, EndedAt, SizeBytes, Codec, HasMotion FROM Recordings WHERE Id = ?1",
                        [id.to_string()],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<String>>(4)?,
                                r.get::<_, i64>(5)?,
                                r.get::<_, Option<String>>(6)?,
                                r.get::<_, i64>(7)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| sql_err("get recording", e))?;
                match row {
                    None => Ok(None),
                    Some((id_s, cid_s, path, start_s, end_s, size, codec, motion)) => Ok(Some(Recording {
                        id: parse_uuid(id_s)?,
                        camera_id: parse_uuid(cid_s)?,
                        file_path: path,
                        started_at: parse_dt(start_s)?,
                        ended_at: end_s.map(parse_dt).transpose()?,
                        size_bytes: u64::try_from(size).unwrap_or(0),
                        codec,
                        has_motion: motion != 0,
                    })),
                }
            })
            .await
    }

    async fn insert(&self, rec: &Recording) -> CoreResult<()> {
        let rec = rec.clone();
        self.db
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO Recordings (Id, CameraId, FilePath, StartedAt, EndedAt, SizeBytes, Codec, HasMotion)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        rec.id.to_string(),
                        rec.camera_id.to_string(),
                        rec.file_path,
                        rec.started_at.to_rfc3339(),
                        rec.ended_at.map(|d| d.to_rfc3339()),
                        rec.size_bytes as i64,
                        rec.codec,
                        i64::from(rec.has_motion),
                    ],
                )
                .map_err(|e| sql_err("insert recording", e))?;
                Ok(())
            })
            .await
    }

    async fn finalize(
        &self,
        id: RecordingId,
        ended_at: DateTime<Utc>,
        size_bytes: u64,
    ) -> CoreResult<()> {
        self.db
            .run(move |conn| {
                conn.execute(
                    "UPDATE Recordings SET EndedAt = ?2, SizeBytes = ?3 WHERE Id = ?1",
                    params![id.to_string(), ended_at.to_rfc3339(), size_bytes as i64],
                )
                .map_err(|e| sql_err("finalize recording", e))?;
                Ok(())
            })
            .await
    }

    async fn delete(&self, id: RecordingId) -> CoreResult<()> {
        self.db
            .run(move |conn| {
                conn.execute("DELETE FROM Recordings WHERE Id = ?1", [id.to_string()])
                    .map_err(|e| sql_err("delete recording", e))?;
                Ok(())
            })
            .await
    }
}

#[derive(Clone)]
pub struct SqliteEventRepository {
    db: SqliteDb,
}

impl SqliteEventRepository {
    pub fn new(db: SqliteDb) -> Self {
        Self { db }
    }
}

#[async_trait]
impl EventRepository for SqliteEventRepository {
    async fn list(
        &self,
        camera_id: Option<CameraId>,
        kind: Option<EventKind>,
        limit: usize,
    ) -> CoreResult<Vec<CameraEvent>> {
        self.db
            .run(move |conn| {
                let mut sql = String::from(
                    "SELECT Id, CameraId, Kind, Severity, OccurredAt, EndedAt, Source, Summary FROM Events WHERE 1=1",
                );
                let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(cid) = camera_id {
                    params_vec.push(rusqlite::types::Value::Text(cid.to_string()));
                    sql.push_str(&format!(" AND CameraId = ?{}", params_vec.len()));
                }
                if let Some(k) = kind {
                    params_vec.push(rusqlite::types::Value::Integer(i64::from(k.as_i32())));
                    sql.push_str(&format!(" AND Kind = ?{}", params_vec.len()));
                }
                params_vec.push(rusqlite::types::Value::Integer(limit.clamp(1, 1000) as i64));
                sql.push_str(&format!(" ORDER BY OccurredAt DESC LIMIT ?{}", params_vec.len()));

                let mut stmt = conn.prepare(&sql).map_err(|e| sql_err("prepare list events", e))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params_vec.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i32>(2)?,
                            r.get::<_, i32>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, Option<String>>(7)?,
                        ))
                    })
                    .map_err(|e| sql_err("query events", e))?;

                let mut out = Vec::new();
                for row in rows {
                    let (id_s, cid_s, k, sev, occ_s, end_s, src, sum) =
                        row.map_err(|e| sql_err("map event", e))?;
                    out.push(CameraEvent {
                        id: parse_uuid(id_s)?,
                        camera_id: parse_uuid(cid_s)?,
                        kind: EventKind::from_i32(k),
                        severity: EventSeverity::from_i32(sev),
                        occurred_at: parse_dt(occ_s)?,
                        ended_at: end_s.map(parse_dt).transpose()?,
                        source: src,
                        summary: sum,
                    });
                }
                Ok(out)
            })
            .await
    }

    async fn insert(&self, event: &CameraEvent) -> CoreResult<()> {
        let ev = event.clone();
        self.db
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO Events (Id, CameraId, Kind, Severity, OccurredAt, EndedAt, Source, Summary)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        ev.id.to_string(),
                        ev.camera_id.to_string(),
                        ev.kind.as_i32(),
                        ev.severity.as_i32(),
                        ev.occurred_at.to_rfc3339(),
                        ev.ended_at.map(|d| d.to_rfc3339()),
                        ev.source,
                        ev.summary,
                    ],
                )
                .map_err(|e| sql_err("insert event", e))?;
                Ok(())
            })
            .await
    }

    async fn delete(&self, id: EventId) -> CoreResult<()> {
        self.db
            .run(move |conn| {
                conn.execute("DELETE FROM Events WHERE Id = ?1", [id.to_string()])
                    .map_err(|e| sql_err("delete event", e))?;
                Ok(())
            })
            .await
    }
}

#[derive(Clone)]
pub struct SqliteSnapshotRepository {
    db: SqliteDb,
}

impl SqliteSnapshotRepository {
    pub fn new(db: SqliteDb) -> Self {
        Self { db }
    }
}

#[async_trait]
impl SnapshotRepository for SqliteSnapshotRepository {
    async fn list(&self, camera_id: Option<CameraId>, limit: usize) -> CoreResult<Vec<Snapshot>> {
        self.db
            .run(move |conn| {
                let mut sql = String::from(
                    "SELECT Id, CameraId, TakenAt, Path, ThumbPath, Width, Height, Source, Kind FROM Snapshots WHERE 1=1",
                );
                let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(cid) = camera_id {
                    params_vec.push(rusqlite::types::Value::Text(cid.to_string()));
                    sql.push_str(&format!(" AND CameraId = ?{}", params_vec.len()));
                }
                params_vec.push(rusqlite::types::Value::Integer(limit.clamp(1, 500) as i64));
                sql.push_str(&format!(" ORDER BY TakenAt DESC LIMIT ?{}", params_vec.len()));

                let mut stmt = conn.prepare(&sql).map_err(|e| sql_err("prepare list snapshots", e))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params_vec.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, i64>(6)?,
                            r.get::<_, i32>(7)?,
                            r.get::<_, i32>(8)?,
                        ))
                    })
                    .map_err(|e| sql_err("query snapshots", e))?;

                let mut out = Vec::new();
                for row in rows {
                    let (id_s, cid_s, taken_s, path, thumb, w, h, src, kind) =
                        row.map_err(|e| sql_err("map snapshot", e))?;
                    out.push(Snapshot {
                        id: parse_uuid(id_s)?,
                        camera_id: parse_uuid(cid_s)?,
                        taken_at: parse_dt(taken_s)?,
                        path,
                        thumb_path: thumb,
                        width: u32::try_from(w).unwrap_or(0),
                        height: u32::try_from(h).unwrap_or(0),
                        source: SnapshotSource::from_i32(src),
                        kind: SnapshotKind::from_i32(kind),
                    });
                }
                Ok(out)
            })
            .await
    }

    async fn get(&self, id: SnapshotId) -> CoreResult<Option<Snapshot>> {
        self.db
            .run(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT Id, CameraId, TakenAt, Path, ThumbPath, Width, Height, Source, Kind FROM Snapshots WHERE Id = ?1",
                        [id.to_string()],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<String>>(4)?,
                                r.get::<_, i64>(5)?,
                                r.get::<_, i64>(6)?,
                                r.get::<_, i32>(7)?,
                                r.get::<_, i32>(8)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| sql_err("get snapshot", e))?;
                match row {
                    None => Ok(None),
                    Some((id_s, cid_s, taken_s, path, thumb, w, h, src, kind)) => Ok(Some(Snapshot {
                        id: parse_uuid(id_s)?,
                        camera_id: parse_uuid(cid_s)?,
                        taken_at: parse_dt(taken_s)?,
                        path,
                        thumb_path: thumb,
                        width: u32::try_from(w).unwrap_or(0),
                        height: u32::try_from(h).unwrap_or(0),
                        source: SnapshotSource::from_i32(src),
                        kind: SnapshotKind::from_i32(kind),
                    })),
                }
            })
            .await
    }

    async fn insert(&self, snap: &Snapshot) -> CoreResult<()> {
        let snap = snap.clone();
        self.db
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO Snapshots (Id, CameraId, TakenAt, Path, ThumbPath, Width, Height, Source, Kind)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        snap.id.to_string(),
                        snap.camera_id.to_string(),
                        snap.taken_at.to_rfc3339(),
                        snap.path,
                        snap.thumb_path,
                        i64::from(snap.width),
                        i64::from(snap.height),
                        snap.source.as_i32(),
                        snap.kind.as_i32(),
                    ],
                )
                .map_err(|e| sql_err("insert snapshot", e))?;
                Ok(())
            })
            .await
    }

    async fn delete(&self, id: SnapshotId) -> CoreResult<()> {
        self.db
            .run(move |conn| {
                conn.execute("DELETE FROM Snapshots WHERE Id = ?1", [id.to_string()])
                    .map_err(|e| sql_err("delete snapshot", e))?;
                Ok(())
            })
            .await
    }
}

/// Coordinates camera persistence in SQLite with credential storage in `SecretsStore`.
#[derive(Clone)]
pub struct CameraDirectoryService {
    pub cameras: Arc<dyn CameraRepository>,
    pub groups: Arc<dyn GroupRepository>,
    pub layouts: Arc<dyn LayoutRepository>,
    pub secrets: Arc<dyn SecretsStore>,
}

impl CameraDirectoryService {
    pub fn new(
        cameras: Arc<dyn CameraRepository>,
        groups: Arc<dyn GroupRepository>,
        layouts: Arc<dyn LayoutRepository>,
        secrets: Arc<dyn SecretsStore>,
    ) -> Self {
        Self {
            cameras,
            groups,
            layouts,
            secrets,
        }
    }

    pub async fn list_cameras(&self) -> CoreResult<Vec<Camera>> {
        self.cameras.get_all().await
    }

    pub async fn get_camera(&self, id: CameraId) -> CoreResult<Option<Camera>> {
        self.cameras.get(id).await
    }

    pub async fn add_camera(&self, req: NewCameraRequest) -> CoreResult<Camera> {
        let id = Uuid::new_v4();
        let cam = self.cameras.insert(&req, id).await?;
        if let Some(creds) = req.credentials {
            self.secrets.set_camera_credentials(id, &creds).await?;
        }
        // Automatically place new grid-included cameras into the default layout if empty or requested
        if cam.included_in_grid {
            if let Ok(layouts) = self.layouts.get_all().await {
                if let Some(first) = layouts.first() {
                    let mut tiles = self.layouts.get_tiles(first.id).await.unwrap_or_default();
                    if !tiles.iter().any(|t| t.camera_id == id) {
                        let mut ids: Vec<CameraId> = tiles.drain(..).map(|t| t.camera_id).collect();
                        ids.push(id);
                        let _ = self.layouts.set_tiles(first.id, &ids).await;
                    }
                }
            }
        }
        Ok(cam)
    }

    pub async fn update_camera(
        &self,
        id: CameraId,
        req: UpdateCameraRequest,
    ) -> CoreResult<Camera> {
        let clear = req.clear_credentials;
        let creds = req.credentials.clone();
        let cam = self.cameras.update(id, &req).await?;
        if clear {
            self.secrets.delete_camera_credentials(id).await?;
        } else if let Some(c) = creds {
            self.secrets.set_camera_credentials(id, &c).await?;
        }
        Ok(cam)
    }

    pub async fn remove_camera(&self, id: CameraId) -> CoreResult<()> {
        self.cameras.delete(id).await?;
        let _ = self.secrets.delete_camera_credentials(id).await;
        Ok(())
    }

    pub async fn get_credentials(&self, id: CameraId) -> CoreResult<Option<CameraCredentials>> {
        self.secrets.get_camera_credentials(id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::EncryptedFileSecretsStore;
    use openipc_core::entities::AnalyticsSettings;

    #[tokio::test]
    async fn sqlite_camera_crud_and_secrets_integration() {
        let dir = std::env::temp_dir().join(format!("rust_ipc_repo_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let db = SqliteDb::open_in_memory().unwrap();
        let cameras = Arc::new(SqliteCameraRepository::new(db.clone()));
        let groups = Arc::new(SqliteGroupRepository::new(db.clone()));
        let layouts = Arc::new(SqliteLayoutRepository::new(db.clone()));
        let secrets: Arc<dyn SecretsStore> = Arc::new(EncryptedFileSecretsStore::with_passphrase(
            dir.join("secrets.bin"),
            dir.join("secrets.salt"),
            "repo-test",
        ));

        let svc = CameraDirectoryService::new(cameras, groups.clone(), layouts.clone(), secrets);
        let grp = groups.create("Backyard").await.unwrap();

        let cam = svc
            .add_camera(NewCameraRequest {
                group_id: Some(grp.id),
                name: "OpenIPC Cam 1".into(),
                host: "192.168.1.55".into(),
                onvif_port: Some(80),
                http_port: 80,
                rtsp_main_uri: Url::parse("rtsp://192.168.1.55:554/stream=0").unwrap(),
                rtsp_sub_uri: Some(Url::parse("rtsp://192.168.1.55:554/stream=1").unwrap()),
                credentials: Some(CameraCredentials::new("root", "12345")),
                onvif_enabled: true,
                onvif_profile_token: Some("main".into()),
                chip_model: Some("gk7205v200".into()),
                firmware_version: Some("2.6".into()),
                included_in_grid: true,
                has_ptz: false,
                is_majestic: true,
                ssh_port: Some(22),
                stream_quality_override: StreamQualityOverride::Auto,
                analytics: AnalyticsSettings::default(),
                has_audio_in: true,
                has_audio_out: false,
            })
            .await
            .unwrap();

        let all = svc.list_cameras().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "OpenIPC Cam 1");
        assert!(all[0].is_majestic);

        let creds = svc.get_credentials(cam.id).await.unwrap().unwrap();
        assert_eq!(creds.password, "12345");

        let layouts_list = layouts.get_all().await.unwrap();
        assert_eq!(layouts_list.len(), 1);
        let tiles = layouts.get_tiles(layouts_list[0].id).await.unwrap();
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].camera_id, cam.id);

        svc.remove_camera(cam.id).await.unwrap();
        assert!(svc.list_cameras().await.unwrap().is_empty());
        assert!(svc.get_credentials(cam.id).await.unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
