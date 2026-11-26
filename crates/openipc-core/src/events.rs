use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::entities::{CameraId, EventId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Motion = 0,
    AiDetection = 1,
    Connection = 2,
    Snapshot = 3,
    Recording = 4,
}

impl EventKind {
    pub fn from_i32(val: i32) -> Self {
        match val {
            1 => Self::AiDetection,
            2 => Self::Connection,
            3 => Self::Snapshot,
            4 => Self::Recording,
            _ => Self::Motion,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSeverity {
    Info = 0,
    Warning = 1,
    Alert = 2,
}

impl EventSeverity {
    pub fn from_i32(val: i32) -> Self {
        match val {
            1 => Self::Warning,
            2 => Self::Alert,
            _ => Self::Info,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraEvent {
    pub id: EventId,
    pub camera_id: CameraId,
    pub kind: EventKind,
    pub severity: EventSeverity,
    pub occurred_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub source: Option<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Detection {
    pub class_id: u16,
    pub label: String,
    pub confidence: f32,
    /// Normalized [0..1] bounding box (x, y, width, height).
    pub bbox: [f32; 4],
}

pub fn coco_class_name(id: u16) -> &'static str {
    match id {
        0 => "person",
        1 => "bicycle",
        2 => "car",
        3 => "motorcycle",
        5 => "bus",
        7 => "truck",
        14 => "bird",
        15 => "cat",
        16 => "dog",
        _ => "object",
    }
}
