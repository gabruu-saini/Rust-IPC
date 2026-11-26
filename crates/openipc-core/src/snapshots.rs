use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::entities::{CameraId, SnapshotId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSource {
    HttpMajestic = 0,
    LiveFrame = 1,
    RecordingFrame = 2,
}

impl SnapshotSource {
    pub fn from_i32(val: i32) -> Self {
        match val {
            1 => Self::LiveFrame,
            2 => Self::RecordingFrame,
            _ => Self::HttpMajestic,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    Manual = 0,
    Motion = 1,
    AiDetection = 2,
}

impl SnapshotKind {
    pub fn from_i32(val: i32) -> Self {
        match val {
            1 => Self::Motion,
            2 => Self::AiDetection,
            _ => Self::Manual,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub camera_id: CameraId,
    pub taken_at: DateTime<Utc>,
    pub path: String,
    pub thumb_path: Option<String>,
    pub width: u32,
    pub height: u32,
    pub source: SnapshotSource,
    pub kind: SnapshotKind,
}
