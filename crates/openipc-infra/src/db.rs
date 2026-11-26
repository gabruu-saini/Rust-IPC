use std::path::Path;
use std::sync::{Arc, Mutex};

use openipc_core::{CoreError, CoreResult};
use rusqlite::Connection;

/// Thread-safe SQLite database handle running blocking queries on Tokio's blocking pool.
#[derive(Clone)]
pub struct SqliteDb {
    conn: Arc<Mutex<Connection>>,
}

struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "001_initial",
        sql: r#"
CREATE TABLE IF NOT EXISTS Groups (
    Id          INTEGER PRIMARY KEY AUTOINCREMENT,
    Name        TEXT    NOT NULL UNIQUE,
    SortOrder   INTEGER NOT NULL DEFAULT 0,
    CreatedAt   TEXT    NOT NULL
);

CREATE TABLE IF NOT EXISTS Cameras (
    Id                  TEXT    PRIMARY KEY,
    GroupId             INTEGER REFERENCES Groups(Id) ON DELETE SET NULL,
    Name                TEXT    NOT NULL,
    Host                TEXT    NOT NULL,
    OnvifPort           INTEGER,
    HttpPort            INTEGER NOT NULL DEFAULT 80,
    RtspMainUri         TEXT    NOT NULL,
    RtspSubUri          TEXT,
    UsernameRef         TEXT,
    PasswordRef         TEXT,
    OnvifEnabled        INTEGER NOT NULL DEFAULT 0,
    OnvifProfileToken   TEXT,
    ChipModel           TEXT,
    FirmwareVersion     TEXT,
    SortOrder           INTEGER NOT NULL DEFAULT 0,
    CreatedAt           TEXT    NOT NULL,
    UpdatedAt           TEXT    NOT NULL
);

CREATE TABLE IF NOT EXISTS PtzPresets (
    Id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    CameraId            TEXT    NOT NULL REFERENCES Cameras(Id) ON DELETE CASCADE,
    OnvifPresetToken    TEXT,
    Name                TEXT    NOT NULL,
    SortOrder           INTEGER NOT NULL DEFAULT 0
);
"#,
    },
    Migration {
        version: 2,
        name: "002_grid_filter",
        sql: "ALTER TABLE Cameras ADD COLUMN IncludedInGrid INTEGER NOT NULL DEFAULT 1;",
    },
    Migration {
        version: 3,
        name: "003_ptz_capability",
        sql: "ALTER TABLE Cameras ADD COLUMN HasPtz INTEGER NOT NULL DEFAULT 0;",
    },
    Migration {
        version: 4,
        name: "004_is_majestic",
        sql: "ALTER TABLE Cameras ADD COLUMN IsMajestic INTEGER NOT NULL DEFAULT 0;",
    },
    Migration {
        version: 5,
        name: "005_recordings",
        sql: r#"
DROP TABLE IF EXISTS Recordings;
CREATE TABLE Recordings (
    Id          TEXT NOT NULL PRIMARY KEY,
    CameraId    TEXT NOT NULL REFERENCES Cameras(Id) ON DELETE CASCADE,
    FilePath    TEXT NOT NULL UNIQUE,
    StartedAt   TEXT NOT NULL,
    EndedAt     TEXT,
    SizeBytes   INTEGER NOT NULL DEFAULT 0,
    Codec       TEXT,
    HasMotion   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX Idx_Recordings_CameraId_StartedAt ON Recordings(CameraId, StartedAt DESC);
"#,
    },
    Migration {
        version: 6,
        name: "006_events",
        sql: r#"
DROP TABLE IF EXISTS Events;
CREATE TABLE Events (
    Id          TEXT NOT NULL PRIMARY KEY,
    CameraId    TEXT NOT NULL REFERENCES Cameras(Id) ON DELETE CASCADE,
    Kind        INTEGER NOT NULL,
    Severity    INTEGER NOT NULL,
    OccurredAt  TEXT NOT NULL,
    EndedAt     TEXT,
    Source      TEXT,
    Summary     TEXT
);
CREATE INDEX Idx_Events_Camera_Occurred ON Events(CameraId, OccurredAt DESC);
CREATE INDEX Idx_Events_Kind_Occurred ON Events(Kind, OccurredAt DESC);
"#,
    },
    Migration {
        version: 7,
        name: "007_stream_quality_override",
        sql: "ALTER TABLE Cameras ADD COLUMN StreamQualityOverride INTEGER NOT NULL DEFAULT 0;",
    },
    Migration {
        version: 8,
        name: "008_ssh_port",
        sql: "ALTER TABLE Cameras ADD COLUMN SshPort INTEGER NULL;",
    },
    Migration {
        version: 9,
        name: "009_snapshots",
        sql: r#"
CREATE TABLE Snapshots (
    Id        TEXT NOT NULL PRIMARY KEY,
    CameraId  TEXT NOT NULL REFERENCES Cameras(Id) ON DELETE CASCADE,
    TakenAt   TEXT NOT NULL,
    Path      TEXT NOT NULL,
    ThumbPath TEXT,
    Width     INTEGER NOT NULL,
    Height    INTEGER NOT NULL,
    Source    INTEGER NOT NULL,
    Kind      INTEGER NOT NULL
);
CREATE INDEX Idx_Snapshots_Camera_Taken ON Snapshots(CameraId, TakenAt DESC);
CREATE INDEX Idx_Snapshots_Taken ON Snapshots(TakenAt DESC);
"#,
    },
    Migration {
        version: 10,
        name: "010_ai_analytics",
        sql: r#"
ALTER TABLE Cameras ADD COLUMN AiEnabled          INTEGER NOT NULL DEFAULT 0;
ALTER TABLE Cameras ADD COLUMN AiClasses          TEXT;
ALTER TABLE Cameras ADD COLUMN AiThreshold        REAL    NOT NULL DEFAULT 0.5;
ALTER TABLE Cameras ADD COLUMN AiFps              INTEGER NOT NULL DEFAULT 3;
ALTER TABLE Cameras ADD COLUMN AiAutoRecord       INTEGER NOT NULL DEFAULT 0;
ALTER TABLE Cameras ADD COLUMN AiPostEventSeconds INTEGER NOT NULL DEFAULT 15;
"#,
    },
    Migration {
        version: 11,
        name: "011_audio_capability",
        sql: r#"
ALTER TABLE Cameras ADD COLUMN HasAudioIn INTEGER NOT NULL DEFAULT 0;
ALTER TABLE Cameras ADD COLUMN HasAudioOut INTEGER NOT NULL DEFAULT 0;
"#,
    },
    Migration {
        version: 12,
        name: "012_layouts",
        sql: r#"
CREATE TABLE IF NOT EXISTS Layouts (
    Id        INTEGER PRIMARY KEY AUTOINCREMENT,
    Name      TEXT    NOT NULL,
    GridSize  INTEGER NOT NULL DEFAULT 2,
    SortOrder INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS LayoutTiles (
    LayoutId INTEGER NOT NULL REFERENCES Layouts(Id) ON DELETE CASCADE,
    CameraId TEXT    NOT NULL REFERENCES Cameras(Id) ON DELETE CASCADE,
    Position INTEGER NOT NULL,
    PRIMARY KEY (LayoutId, CameraId)
);

CREATE INDEX IF NOT EXISTS IX_LayoutTiles_Layout ON LayoutTiles (LayoutId, Position);

INSERT INTO Layouts (Name, GridSize, SortOrder)
SELECT 'Default', 2, 0
WHERE NOT EXISTS (SELECT 1 FROM Layouts);
"#,
    },
];

impl SqliteDb {
    pub fn open_file(path: &Path) -> CoreResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| CoreError::Storage(format!("create db dir: {e}")))?;
        }
        let conn =
            Connection::open(path).map_err(|e| CoreError::Storage(format!("open sqlite: {e}")))?;
        Self::init_conn(conn)
    }

    pub fn open_in_memory() -> CoreResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| CoreError::Storage(format!("open in-memory sqlite: {e}")))?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> CoreResult<Self> {
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")
            .map_err(|e| CoreError::Storage(format!("sqlite pragma: {e}")))?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.migrate_sync()?;
        Ok(db)
    }

    pub fn migrate_sync(&self) -> CoreResult<()> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Storage("sqlite mutex poisoned".into()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS SchemaMigrations (
                Version INTEGER PRIMARY KEY,
                Name TEXT NOT NULL,
                AppliedAt TEXT NOT NULL
            );",
        )
        .map_err(|e| CoreError::Storage(format!("create SchemaMigrations: {e}")))?;

        for mig in MIGRATIONS {
            let applied: i64 = conn
                .query_row(
                    "SELECT COUNT(1) FROM SchemaMigrations WHERE Version = ?1",
                    [mig.version],
                    |r| r.get(0),
                )
                .map_err(|e| CoreError::Storage(format!("check migration {}: {e}", mig.name)))?;

            if applied > 0 {
                continue;
            }

            let tx = conn
                .transaction()
                .map_err(|e| CoreError::Storage(format!("begin migration {}: {e}", mig.name)))?;
            tx.execute_batch(mig.sql)
                .map_err(|e| CoreError::Storage(format!("run migration {}: {e}", mig.name)))?;
            tx.execute(
                "INSERT INTO SchemaMigrations (Version, Name, AppliedAt) VALUES (?1, ?2, ?3)",
                rusqlite::params![mig.version, mig.name, chrono::Utc::now().to_rfc3339()],
            )
            .map_err(|e| CoreError::Storage(format!("record migration {}: {e}", mig.name)))?;
            tx.commit()
                .map_err(|e| CoreError::Storage(format!("commit migration {}: {e}", mig.name)))?;
        }

        Ok(())
    }

    pub async fn run<F, T>(&self, f: F) -> CoreResult<T>
    where
        F: FnOnce(&Connection) -> CoreResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| CoreError::Storage("sqlite mutex poisoned".into()))?;
            f(&guard)
        })
        .await
        .map_err(|e| CoreError::Storage(format!("blocking sqlite task failed: {e}")))?
    }
}
