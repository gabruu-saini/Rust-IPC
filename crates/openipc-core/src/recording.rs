use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::entities::{CameraId, RecordingId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recording {
    pub id: RecordingId,
    pub camera_id: CameraId,
    pub file_path: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub size_bytes: u64,
    pub codec: Option<String>,
    pub has_motion: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingOptions {
    pub segment_seconds: u32,
    pub transcode_audio_to_aac: bool,
}

impl Default for RecordingOptions {
    fn default() -> Self {
        Self {
            segment_seconds: 300,
            transcode_audio_to_aac: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipExportRequest {
    pub source_file: String,
    pub output_file: String,
    pub start_offset_secs: u64,
    pub duration_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarActivity {
    pub date: NaiveDate,
    pub recording_count: usize,
    pub has_motion: bool,
}
