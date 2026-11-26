use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

use crate::entities::CameraCredentials;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MajesticEndpoint {
    pub base_url: Url,
    pub credentials: Option<CameraCredentials>,
}

impl MajesticEndpoint {
    pub fn new(base_url: Url, credentials: Option<CameraCredentials>) -> Self {
        Self {
            base_url,
            credentials,
        }
    }

    pub fn host(&self) -> &str {
        self.base_url.host_str().unwrap_or("")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NightMode {
    Day,
    Night,
    Auto,
    #[default]
    Unknown,
}

impl NightMode {
    pub fn endpoint_path(self) -> Option<&'static str> {
        match self {
            Self::Day => Some("night/off"),
            Self::Night => Some("night/on"),
            Self::Auto => Some("night/auto"),
            Self::Unknown => None,
        }
    }

    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "day" => Self::Day,
            "on" | "night" => Self::Night,
            "auto" => Self::Auto,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MajesticConfig {
    pub raw_json: String,
    pub codec: Option<String>,
    pub fps: Option<u32>,
    pub resolution: Option<String>,
    pub bitrate: Option<u32>,
    pub profile: Option<String>,
    pub night_mode: NightMode,
    pub rtmp_enabled: Option<bool>,
    pub rtmp_url: Option<String>,
    pub audio_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MajesticInfo {
    pub model: Option<String>,
    pub firmware_version: Option<String>,
    pub chip_model: Option<String>,
    pub uptime: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MajesticConfigPatch {
    pub codec: Option<String>,
    pub fps: Option<u32>,
    pub resolution: Option<String>,
    pub bitrate: Option<u32>,
    pub profile: Option<String>,
    pub rtmp_enabled: Option<bool>,
    pub rtmp_url: Option<String>,
    pub audio_enabled: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MajesticSnapshotOptions {
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MajesticMetricSample {
    pub name: String,
    pub labels: Option<String>,
    pub value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MajesticFieldKind {
    String,
    Integer,
    Float,
    Bool,
    Enum,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MajesticConfigField {
    pub section: String,
    pub key: String,
    pub kind: MajesticFieldKind,
    pub value: String,
    pub options: Option<Vec<String>>,
    pub requires_restart: bool,
}

impl MajesticConfigField {
    pub fn path(&self) -> String {
        if self.section.is_empty() {
            self.key.clone()
        } else {
            format!("{}.{}", self.section, self.key)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MajesticConfigSection {
    pub name: String,
    pub fields: Vec<MajesticConfigField>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MajesticConfigFieldEdit {
    pub section: String,
    pub key: String,
    pub kind: MajesticFieldKind,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MajesticConfigModel {
    pub raw_json: String,
    pub sections: Vec<MajesticConfigSection>,
}

impl MajesticConfigModel {
    pub fn all_fields(&self) -> impl Iterator<Item = &MajesticConfigField> {
        self.sections.iter().flat_map(|s| s.fields.iter())
    }

    pub fn compute_edits(
        &self,
        edited_by_path: &std::collections::HashMap<String, String>,
    ) -> Vec<MajesticConfigFieldEdit> {
        self.all_fields()
            .filter_map(|field| {
                let next = edited_by_path.get(&field.path())?;
                if next == &field.value {
                    return None;
                }
                Some(MajesticConfigFieldEdit {
                    section: field.section.clone(),
                    key: field.key.clone(),
                    kind: field.kind,
                    value: next.clone(),
                })
            })
            .collect()
    }
}

/// Checks whether a JSON response body looks like a Majestic `/api/v1/config.json` payload.
pub fn looks_like_majestic_config(body: &str) -> bool {
    let trimmed = body.trim_start();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    map.contains_key("system") || map.contains_key("video0") || map.contains_key("rtsp")
}

/// Schema parser/editor for Majestic `config.json` (read-modify-write preserving unshown nested structures).
pub struct MajesticConfigSchema;

impl MajesticConfigSchema {
    pub fn parse(raw_json: &str) -> Result<MajesticConfigModel, serde_json::Error> {
        let root: Value = serde_json::from_str(raw_json)?;
        let mut sections_map: std::collections::BTreeMap<String, Vec<MajesticConfigField>> =
            std::collections::BTreeMap::new();

        if let Value::Object(obj) = root {
            for (name, val) in obj {
                match val {
                    Value::Object(sec) => {
                        let entry = sections_map.entry(name.clone()).or_default();
                        for (k, v) in sec {
                            if let Some(field) = Self::describe_scalar(&name, &k, &v) {
                                entry.push(field);
                            }
                        }
                    }
                    other => {
                        if let Some(field) = Self::describe_scalar("", &name, &other) {
                            sections_map.entry(String::new()).or_default().push(field);
                        }
                    }
                }
            }
        }

        let sections = sections_map
            .into_iter()
            .filter(|(_, fields)| !fields.is_empty())
            .map(|(name, fields)| MajesticConfigSection { name, fields })
            .collect();

        Ok(MajesticConfigModel {
            raw_json: raw_json.to_string(),
            sections,
        })
    }

    pub fn apply_edits(
        raw_json: &str,
        edits: &[MajesticConfigFieldEdit],
    ) -> Result<String, serde_json::Error> {
        let mut root: Value = serde_json::from_str(raw_json)?;
        let Some(root_obj) = root.as_object_mut() else {
            return Ok(raw_json.to_string());
        };

        for edit in edits {
            let coerced = Self::coerce(edit.kind, &edit.value);
            if edit.section.is_empty() {
                root_obj.insert(edit.key.clone(), coerced);
            } else {
                let sec = root_obj
                    .entry(edit.section.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !sec.is_object() {
                    *sec = Value::Object(Map::new());
                }
                if let Some(sec_obj) = sec.as_object_mut() {
                    sec_obj.insert(edit.key.clone(), coerced);
                }
            }
        }

        serde_json::to_string_pretty(&root)
    }

    fn describe_scalar(section: &str, key: &str, val: &Value) -> Option<MajesticConfigField> {
        let (mut kind, text) = match val {
            Value::String(s) => (MajesticFieldKind::String, s.clone()),
            Value::Bool(b) => (MajesticFieldKind::Bool, b.to_string()),
            Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    (MajesticFieldKind::Integer, n.to_string())
                } else {
                    (MajesticFieldKind::Float, n.to_string())
                }
            }
            _ => return None,
        };

        let mut options = None;
        if kind == MajesticFieldKind::String {
            if let Some(known) = Self::known_options(section, key) {
                let mut merged: Vec<String> = known.iter().map(|s| (*s).to_string()).collect();
                if !merged.iter().any(|o| o.eq_ignore_ascii_case(&text)) {
                    merged.insert(0, text.clone());
                }
                options = Some(merged);
                kind = MajesticFieldKind::Enum;
            }
        }

        let requires_restart = section.to_ascii_lowercase().starts_with("video")
            || section.eq_ignore_ascii_case("rtsp")
            || section.eq_ignore_ascii_case("audio");

        Some(MajesticConfigField {
            section: section.to_string(),
            key: key.to_string(),
            kind,
            value: text,
            options,
            requires_restart,
        })
    }

    fn known_options(section: &str, key: &str) -> Option<&'static [&'static str]> {
        if section.to_ascii_lowercase().starts_with("video") {
            return match key {
                "codec" => Some(&["h264", "h265"]),
                "profile" => Some(&["baseline", "main", "high"]),
                "size" => Some(&["640x480", "1280x720", "1920x1080", "2560x1440", "3840x2160"]),
                _ => None,
            };
        }
        if section.eq_ignore_ascii_case("isp") && key == "ircut" {
            return Some(&["on", "off", "auto"]);
        }
        None
    }

    fn coerce(kind: MajesticFieldKind, text: &str) -> Value {
        match kind {
            MajesticFieldKind::Bool => {
                if text.eq_ignore_ascii_case("true") || text == "1" {
                    Value::Bool(true)
                } else {
                    Value::Bool(false)
                }
            }
            MajesticFieldKind::Integer => text
                .trim()
                .parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::String(text.to_string())),
            MajesticFieldKind::Float => text
                .trim()
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .unwrap_or_else(|| Value::String(text.to_string())),
            MajesticFieldKind::String | MajesticFieldKind::Enum => Value::String(text.to_string()),
        }
    }
}

/// Parses OpenIPC Majestic Prometheus `/metrics` text format into samples.
pub struct PrometheusTextParser;

impl PrometheusTextParser {
    pub fn parse(text: &str) -> Vec<MajesticMetricSample> {
        let mut result = Vec::new();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let (name_and_labels, remainder) = if let Some(brace) = line.find('{') {
                let Some(close) = line[brace..].find('}') else {
                    continue;
                };
                let close_idx = brace + close;
                (&line[..=close_idx], line[close_idx + 1..].trim())
            } else {
                let Some(sp) = line.find(char::is_whitespace) else {
                    continue;
                };
                (&line[..sp], line[sp + 1..].trim())
            };

            let value_token = remainder.split_whitespace().next().unwrap_or("");
            let Ok(value) = value_token.parse::<f64>() else {
                continue;
            };

            let (name, labels) = if let Some(lb) = name_and_labels.find('{') {
                (
                    &name_and_labels[..lb],
                    Some(name_and_labels[lb..].to_string()),
                )
            } else {
                (name_and_labels, None)
            };

            if name.is_empty() {
                continue;
            }

            result.push(MajesticMetricSample {
                name: name.to_string(),
                labels,
                value,
            });
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prometheus_metrics() {
        let text = "# HELP majestic_cpu_temp CPU temperature\n\
                    majestic_cpu_temp{sensor=\"main\"} 48.5 1700000\n\
                    majestic_fps 25\n\
                    broken line\n";
        let samples = PrometheusTextParser::parse(text);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].name, "majestic_cpu_temp");
        assert_eq!(samples[0].labels.as_deref(), Some("{sensor=\"main\"}"));
        assert!((samples[0].value - 48.5).abs() < 1e-6);
        assert_eq!(samples[1].name, "majestic_fps");
        assert!((samples[1].value - 25.0).abs() < 1e-6);
    }

    #[test]
    fn schema_roundtrip_preserves_nested_fields() {
        let raw =
            r#"{"video0":{"codec":"h264","fps":25,"nested":{"keep":true}},"isp":{"ircut":"auto"}}"#;
        let model = MajesticConfigSchema::parse(raw).unwrap();
        let edits = vec![MajesticConfigFieldEdit {
            section: "video0".into(),
            key: "fps".into(),
            kind: MajesticFieldKind::Integer,
            value: "30".into(),
        }];
        let updated = MajesticConfigSchema::apply_edits(&model.raw_json, &edits).unwrap();
        let val: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(val["video0"]["fps"], 30);
        assert_eq!(val["video0"]["nested"]["keep"], true);
    }
}
