use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bitflags::bitflags;
use chrono::{DateTime, Utc};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct WebPermission: u32 {
        const NONE         = 0;
        const VIEW_LIVE    = 1 << 0;
        const VIEW_ARCHIVE = 1 << 1;
        const PTZ          = 1 << 2;
        const EXPORT       = 1 << 3;
        const MANAGE       = 1 << 4;
        const TALK         = 1 << 5;
        const ALL          = Self::VIEW_LIVE.bits()
                           | Self::VIEW_ARCHIVE.bits()
                           | Self::PTZ.bits()
                           | Self::EXPORT.bits()
                           | Self::MANAGE.bits()
                           | Self::TALK.bits();
    }
}

impl WebPermission {
    pub fn names(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.contains(Self::VIEW_LIVE) {
            out.push("view_live");
        }
        if self.contains(Self::VIEW_ARCHIVE) {
            out.push("view_archive");
        }
        if self.contains(Self::PTZ) {
            out.push("ptz");
        }
        if self.contains(Self::EXPORT) {
            out.push("export");
        }
        if self.contains(Self::MANAGE) {
            out.push("manage");
        }
        if self.contains(Self::TALK) {
            out.push("talk");
        }
        out
    }

    pub fn from_names(names: &[String]) -> Self {
        let mut perm = Self::NONE;
        for name in names {
            match name.trim().to_ascii_lowercase().as_str() {
                "view_live" | "viewlive" => perm |= Self::VIEW_LIVE,
                "view_archive" | "viewarchive" => perm |= Self::VIEW_ARCHIVE,
                "ptz" => perm |= Self::PTZ,
                "export" => perm |= Self::EXPORT,
                "manage" => perm |= Self::MANAGE,
                "talk" => perm |= Self::TALK,
                "all" => perm |= Self::ALL,
                _ => {}
            }
        }
        perm
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebIdentity {
    pub name: String,
    pub roles: Vec<String>,
    pub permissions: WebPermission,
    /// Empty means unrestricted (all cameras visible).
    pub cameras: Vec<String>,
}

impl WebIdentity {
    pub fn can(&self, perm: WebPermission) -> bool {
        self.permissions.contains(perm)
    }

    pub fn can_see_camera(&self, camera_id: &str) -> bool {
        self.cameras.is_empty()
            || self
                .cameras
                .iter()
                .any(|c| c.eq_ignore_ascii_case(camera_id))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredUser {
    name: String,
    password_hash: String,
    roles: Vec<String>,
    permissions: u32,
    cameras: Vec<String>,
}

#[derive(Clone)]
pub struct WebUserStore {
    file_path: PathBuf,
    users: Arc<Mutex<Vec<StoredUser>>>,
}

impl WebUserStore {
    const PBKDF2_ITERS: u32 = 50_000;
    pub const SESSION_COOKIE_NAME: &'static str = "openipc_session";

    pub fn load_or_init(
        file_path: PathBuf,
        admin_password: Option<String>,
    ) -> (Self, Option<String>) {
        let mut generated_password = None;
        let users = if file_path.exists() {
            std::fs::read_to_string(&file_path)
                .ok()
                .and_then(|s| serde_json::from_str::<Vec<StoredUser>>(&s).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let store = Self {
            file_path,
            users: Arc::new(Mutex::new(users)),
        };

        let is_empty = store.users.lock().map(|u| u.is_empty()).unwrap_or(true);
        if is_empty {
            let pw = admin_password.filter(|p| !p.is_empty()).unwrap_or_else(|| {
                let mut bytes = [0u8; 12];
                rand::thread_rng().fill_bytes(&mut bytes);
                let gen = hex::encode(bytes);
                generated_password = Some(gen.clone());
                gen
            });
            let _ = store.upsert_user(
                "admin",
                &pw,
                vec!["admin".into()],
                WebPermission::ALL,
                Vec::new(),
            );
        }

        (store, generated_password)
    }

    pub fn validate_credentials(&self, username: &str, password: &str) -> Option<WebIdentity> {
        let guard = self.users.lock().ok()?;
        let user = guard
            .iter()
            .find(|u| u.name.eq_ignore_ascii_case(username.trim()))?;
        if verify_password(password, &user.password_hash) {
            Some(WebIdentity {
                name: user.name.clone(),
                roles: user.roles.clone(),
                permissions: WebPermission::from_bits_truncate(user.permissions),
                cameras: user.cameras.clone(),
            })
        } else {
            None
        }
    }

    pub fn list_users(&self) -> Vec<WebIdentity> {
        let Ok(guard) = self.users.lock() else {
            return Vec::new();
        };
        guard
            .iter()
            .map(|u| WebIdentity {
                name: u.name.clone(),
                roles: u.roles.clone(),
                permissions: WebPermission::from_bits_truncate(u.permissions),
                cameras: u.cameras.clone(),
            })
            .collect()
    }

    pub fn upsert_user(
        &self,
        name: &str,
        password: &str,
        roles: Vec<String>,
        permissions: WebPermission,
        cameras: Vec<String>,
    ) -> std::io::Result<()> {
        let mut guard = self
            .users
            .lock()
            .map_err(|_| std::io::Error::other("mutex poisoned"))?;
        let hash = hash_password(password);
        if let Some(existing) = guard.iter_mut().find(|u| u.name.eq_ignore_ascii_case(name)) {
            existing.password_hash = hash;
            existing.roles = roles;
            existing.permissions = permissions.bits();
            existing.cameras = cameras;
        } else {
            guard.push(StoredUser {
                name: name.to_string(),
                password_hash: hash,
                roles,
                permissions: permissions.bits(),
                cameras,
            });
        }
        self.persist(&guard)
    }

    pub fn delete_user(&self, name: &str) -> std::io::Result<bool> {
        let mut guard = self
            .users
            .lock()
            .map_err(|_| std::io::Error::other("mutex poisoned"))?;
        let before = guard.len();
        guard.retain(|u| !u.name.eq_ignore_ascii_case(name));
        let changed = guard.len() != before;
        if changed {
            self.persist(&guard)?;
        }
        Ok(changed)
    }

    fn persist(&self, users: &[StoredUser]) -> std::io::Result<()> {
        if let Some(parent) = self.file_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(users).map_err(std::io::Error::other)?;
        std::fs::write(&self.file_path, json)
    }
}

fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let mut dk = [0u8; 32];
    pbkdf2_hmac::<Sha256>(
        password.as_bytes(),
        &salt,
        WebUserStore::PBKDF2_ITERS,
        &mut dk,
    );
    format!("{}:{}", hex::encode(salt), hex::encode(dk))
}

fn verify_password(password: &str, stored: &str) -> bool {
    let Some((salt_hex, hash_hex)) = stored.split_once(':') else {
        return false;
    };
    let (Ok(salt), Ok(expected)) = (hex::decode(salt_hex), hex::decode(hash_hex)) else {
        return false;
    };
    let mut actual = vec![0u8; expected.len()];
    pbkdf2_hmac::<Sha256>(
        password.as_bytes(),
        &salt,
        WebUserStore::PBKDF2_ITERS,
        &mut actual,
    );
    actual.ct_eq(&expected).into()
}

#[derive(Clone)]
struct SessionEntry {
    identity: WebIdentity,
    expires_at: DateTime<Utc>,
}

#[derive(Clone, Default)]
pub struct SessionStore {
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

impl SessionStore {
    pub fn create(&self, identity: WebIdentity) -> (String, DateTime<Utc>) {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let expires_at = Utc::now() + chrono::Duration::hours(24);
        if let Ok(mut guard) = self.sessions.lock() {
            guard.retain(|_, v| v.expires_at > Utc::now());
            guard.insert(
                token.clone(),
                SessionEntry {
                    identity,
                    expires_at,
                },
            );
        }
        (token, expires_at)
    }

    pub fn validate(&self, token: &str) -> Option<WebIdentity> {
        let mut guard = self.sessions.lock().ok()?;
        let entry = guard.get(token)?.clone();
        if entry.expires_at <= Utc::now() {
            guard.remove(token);
            return None;
        }
        Some(entry.identity)
    }

    pub fn revoke(&self, token: &str) {
        if let Ok(mut guard) = self.sessions.lock() {
            guard.remove(token);
        }
    }
}

#[derive(Clone, Default)]
pub struct LoginRateLimiter {
    attempts: Arc<Mutex<HashMap<IpAddr, Vec<Instant>>>>,
}

impl LoginRateLimiter {
    pub fn check_and_record(&self, ip: IpAddr) -> bool {
        let Ok(mut guard) = self.attempts.lock() else {
            return true;
        };
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let list = guard.entry(ip).or_default();
        list.retain(|t| now.duration_since(*t) < window);
        if list.len() >= 10 {
            return false;
        }
        list.push(now);
        true
    }
}

pub fn extract_token(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            let t = bearer.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }

    if let Some(cookie) = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
    {
        for part in cookie.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == WebUserStore::SESSION_COOKIE_NAME {
                    let val = v.trim();
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
    }

    None
}

pub fn origin_allowed(method: &Method, headers: &HeaderMap) -> bool {
    if !matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return true;
    }
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return true;
    };
    let Some(host) = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(axum::http::header::HOST))
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    if let Ok(parsed) = url::Url::parse(origin) {
        let origin_host = parsed.host_str().unwrap_or("");
        let origin_port = parsed.port_or_known_default();
        let req_host = host.split(':').next().unwrap_or("");
        let req_port = host.split(':').nth(1).and_then(|p| p.parse::<u16>().ok());
        return origin_host.eq_ignore_ascii_case(req_host)
            && (req_port.is_none() || origin_port == req_port);
    }
    false
}

pub fn json_error(status: StatusCode, code: &str) -> Response {
    (status, Json(serde_json::json!({ "error": code }))).into_response()
}
