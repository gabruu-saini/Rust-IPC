use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::entities::CameraCredentials;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshEndpoint {
    pub host: String,
    pub port: u16,
    pub credentials: CameraCredentials,
}

impl SshEndpoint {
    pub const DEFAULT_PORT: u16 = 22;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteEntryKind {
    File,
    Directory,
    SymbolicLink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteEntry {
    pub name: String,
    pub kind: RemoteEntryKind,
    pub size: u64,
    pub modified: Option<DateTime<Utc>>,
    pub permissions: String,
}

/// Guards against destructive root or top-level deletes on OpenIPC cameras (e.g. `/`, `/etc`).
pub struct RemotePathGuard;

impl RemotePathGuard {
    pub fn is_protected(path: &str) -> bool {
        let trimmed = path.trim().replace('\\', "/");
        if trimmed.is_empty() {
            return true;
        }
        let p = trimmed.trim_end_matches('/');
        if p.is_empty() || matches!(p, "/" | "." | "..") {
            return true;
        }
        if !p.starts_with('/') {
            return false;
        }
        p.split('/').filter(|s| !s.is_empty()).count() <= 1
    }
}

/// Tolerant parser for BusyBox `ls -la` directory listings on OpenIPC devices.
pub struct LsParser;

impl LsParser {
    const MONTHS: [&'static str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];

    pub fn parse(output: &str) -> Vec<RemoteEntry> {
        let mut entries = Vec::new();
        for raw in output.lines() {
            let line = raw.trim_end();
            if line.is_empty() || line.to_ascii_lowercase().starts_with("total ") {
                continue;
            }
            if let Some(entry) = Self::parse_line(line) {
                if entry.name != "." && entry.name != ".." {
                    entries.push(entry);
                }
            }
        }
        entries
    }

    fn parse_line(line: &str) -> Option<RemoteEntry> {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 9 {
            return None;
        }
        let perms = tokens[0];
        let kind = match perms.chars().next()? {
            'd' => RemoteEntryKind::Directory,
            'l' => RemoteEntryKind::SymbolicLink,
            '-' => RemoteEntryKind::File,
            _ => RemoteEntryKind::Other,
        };
        let size = tokens[4].parse::<u64>().unwrap_or(0);
        let modified = Self::parse_date(tokens[5], tokens[6], tokens[7]);

        let mut name = tokens[8..].join(" ");
        if kind == RemoteEntryKind::SymbolicLink {
            if let Some(idx) = name.find(" -> ") {
                name.truncate(idx);
            }
        }
        if name.is_empty() {
            return None;
        }

        Some(RemoteEntry {
            name,
            kind,
            size,
            modified,
            permissions: perms.to_string(),
        })
    }

    fn parse_date(month: &str, day: &str, year_or_time: &str) -> Option<DateTime<Utc>> {
        let m = Self::MONTHS
            .iter()
            .position(|m| m.eq_ignore_ascii_case(month))? as u32
            + 1;
        let d: u32 = day.parse().ok()?;
        if year_or_time.contains(':') {
            return None;
        }
        let year: i32 = year_or_time.parse().ok()?;
        Utc.with_ymd_and_hms(year, m, d, 0, 0, 0).single()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_top_level_camera_paths() {
        assert!(RemotePathGuard::is_protected("/"));
        assert!(RemotePathGuard::is_protected("/etc"));
        assert!(!RemotePathGuard::is_protected("/etc/majestic.yaml"));
        assert!(!RemotePathGuard::is_protected("/tmp/clip.mp4"));
    }

    #[test]
    fn parses_busybox_ls_output() {
        let raw = "total 12\ndrwxr-xr-x 2 root root 4096 Jan 1 2025 .\n\
                   drwxr-xr-x 3 root root 4096 Jan 1 2025 ..\n\
                   -rw-r--r-- 1 root root 1842 Feb 14 2025 majestic.yaml\n\
                   lrwxrwxrwx 1 root root 11 Mar 2 10:15 current -> majestic.yaml\n";
        let entries = LsParser::parse(raw);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "majestic.yaml");
        assert_eq!(entries[0].size, 1842);
        assert_eq!(entries[1].name, "current");
        assert_eq!(entries[1].kind, RemoteEntryKind::SymbolicLink);
    }
}
