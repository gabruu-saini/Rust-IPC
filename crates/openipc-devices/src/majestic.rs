use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use openipc_core::entities::CameraCredentials;
use openipc_core::majestic::{
    looks_like_majestic_config, MajesticConfig, MajesticConfigPatch, MajesticEndpoint,
    MajesticInfo, MajesticSnapshotOptions, NightMode,
};
use openipc_core::traits::MajesticClient;
use openipc_core::{CoreError, CoreResult};
use reqwest::{Client, Method, Response, StatusCode};
use serde_json::{Map, Value};

#[derive(Clone)]
pub struct MajesticHttpClient {
    http: Client,
}

impl Default for MajesticHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl MajesticHttpClient {
    pub fn new() -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");
        Self { http }
    }

    async fn send(
        &self,
        endpoint: &MajesticEndpoint,
        method: Method,
        relative_path: &str,
        json_body: Option<String>,
    ) -> CoreResult<Response> {
        let url = endpoint
            .base_url
            .join(relative_path)
            .map_err(|e| CoreError::InvalidArgument(format!("bad majestic URL: {e}")))?;

        let mut req = self.http.request(method, url);
        if let Some(creds) = &endpoint.credentials {
            let raw = format!("{}:{}", creds.username, creds.password);
            let encoded = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
            req = req.header(reqwest::header::AUTHORIZATION, format!("Basic {encoded}"));
        }
        if let Some(body) = json_body {
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
        }

        req.send()
            .await
            .map_err(|e| CoreError::Unreachable(format!("majestic request failed: {e}")))
    }

    async fn ensure_success(resp: Response) -> CoreResult<Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(CoreError::Unauthorized(
                "Majestic returned 401 Unauthorized".into(),
            ));
        }
        let body = resp.text().await.unwrap_or_default();
        Err(CoreError::Protocol(format!(
            "Majestic returned HTTP {}: {}",
            status.as_u16(),
            body
        )))
    }

    pub fn parse_config(raw_json: &str) -> CoreResult<MajesticConfig> {
        let root: Value = serde_json::from_str(raw_json)
            .map_err(|e| CoreError::Protocol(format!("invalid majestic config json: {e}")))?;

        let video = root.get("video0").or_else(|| root.get("video"));
        let isp = root.get("isp");
        let rtmp = root.get("rtmp");
        let audio = root.get("audio");

        let night_mode = isp
            .and_then(|v| v.get("ircut"))
            .and_then(|v| v.as_str())
            .map(NightMode::from_str_loose)
            .unwrap_or(NightMode::Unknown);

        Ok(MajesticConfig {
            raw_json: raw_json.to_string(),
            codec: video
                .and_then(|v| v.get("codec"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            fps: video
                .and_then(|v| v.get("fps"))
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
            resolution: video
                .and_then(|v| v.get("size"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            bitrate: video
                .and_then(|v| v.get("bitrate"))
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
            profile: video
                .and_then(|v| v.get("profile"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            night_mode,
            rtmp_enabled: rtmp
                .and_then(|v| v.get("enabled"))
                .and_then(|v| v.as_bool()),
            rtmp_url: rtmp
                .and_then(|v| v.get("url"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            audio_enabled: audio
                .and_then(|v| v.get("enabled"))
                .and_then(|v| v.as_bool()),
        })
    }

    pub fn build_endpoint(
        host: &str,
        http_port: u16,
        creds: Option<CameraCredentials>,
    ) -> CoreResult<MajesticEndpoint> {
        let url_str = if http_port == 80 {
            format!("http://{host}/")
        } else {
            format!("http://{host}:{http_port}/")
        };
        let url = url::Url::parse(&url_str).map_err(|e| {
            CoreError::InvalidArgument(format!("invalid camera host '{host}': {e}"))
        })?;
        Ok(MajesticEndpoint::new(url, creds))
    }
}

#[async_trait]
impl MajesticClient for MajesticHttpClient {
    async fn ping(&self, endpoint: &MajesticEndpoint) -> bool {
        if let Ok(resp) = self
            .send(endpoint, Method::GET, "api/v1/config.json", None)
            .await
        {
            if resp.status() == StatusCode::UNAUTHORIZED {
                return true;
            }
            if resp.status().is_success() {
                if let Ok(body) = resp.text().await {
                    if looks_like_majestic_config(&body) {
                        return true;
                    }
                }
            }
        }

        if let Ok(resp) = self.send(endpoint, Method::GET, "", None).await {
            if resp.status().is_success() {
                if let Ok(html) = resp.text().await {
                    let lower = html.to_ascii_lowercase();
                    return lower.contains("openipc") || lower.contains("majestic");
                }
            }
        }

        false
    }

    async fn get_config(&self, endpoint: &MajesticEndpoint) -> CoreResult<MajesticConfig> {
        let resp = Self::ensure_success(
            self.send(endpoint, Method::GET, "api/v1/config.json", None)
                .await?,
        )
        .await?;
        let raw = resp
            .text()
            .await
            .map_err(|e| CoreError::Protocol(format!("read majestic config: {e}")))?;
        Self::parse_config(&raw)
    }

    async fn get_info(&self, endpoint: &MajesticEndpoint) -> CoreResult<MajesticInfo> {
        let resp = self
            .send(endpoint, Method::GET, "api/v1/info.json", None)
            .await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(MajesticInfo::default());
        }
        let resp = Self::ensure_success(resp).await?;
        let raw = resp
            .text()
            .await
            .map_err(|e| CoreError::Protocol(format!("read majestic info: {e}")))?;
        if !raw.trim_start().starts_with('{') {
            return Ok(MajesticInfo::default());
        }
        let Ok(root) = serde_json::from_str::<Value>(&raw) else {
            return Ok(MajesticInfo::default());
        };
        Ok(MajesticInfo {
            model: root
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            firmware_version: root
                .get("firmware")
                .or_else(|| root.get("build"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            chip_model: root
                .get("chip")
                .or_else(|| root.get("soc"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            uptime: root
                .get("uptime")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        })
    }

    async fn update_config(
        &self,
        endpoint: &MajesticEndpoint,
        patch: &MajesticConfigPatch,
    ) -> CoreResult<()> {
        let current = self.get_config(endpoint).await?;
        let mut root: Value = serde_json::from_str(&current.raw_json)
            .map_err(|e| CoreError::Protocol(format!("parse majestic config: {e}")))?;
        let root_obj = root.as_object_mut().ok_or_else(|| {
            CoreError::Protocol("Majestic config root is not a JSON object".into())
        })?;

        let video_key = if root_obj.contains_key("video0") {
            "video0"
        } else {
            "video"
        };
        if let Some(Value::Object(video)) = root_obj.get_mut(video_key) {
            if let Some(c) = &patch.codec {
                video.insert("codec".into(), Value::String(c.clone()));
            }
            if let Some(fps) = patch.fps {
                video.insert("fps".into(), Value::from(fps));
            }
            if let Some(size) = &patch.resolution {
                video.insert("size".into(), Value::String(size.clone()));
            }
            if let Some(br) = patch.bitrate {
                video.insert("bitrate".into(), Value::from(br));
            }
            if let Some(prof) = &patch.profile {
                video.insert("profile".into(), Value::String(prof.clone()));
            }
        }

        if patch.rtmp_enabled.is_some() || patch.rtmp_url.is_some() {
            let rtmp = root_obj
                .entry("rtmp")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(rtmp_obj) = rtmp.as_object_mut() {
                if let Some(en) = patch.rtmp_enabled {
                    rtmp_obj.insert("enabled".into(), Value::Bool(en));
                }
                if let Some(url) = &patch.rtmp_url {
                    rtmp_obj.insert("url".into(), Value::String(url.clone()));
                }
            }
        }

        if let Some(audio_enabled) = patch.audio_enabled {
            let audio = root_obj
                .entry("audio")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(audio_obj) = audio.as_object_mut() {
                audio_obj.insert("enabled".into(), Value::Bool(audio_enabled));
            }
        }

        let body = serde_json::to_string(&root)
            .map_err(|e| CoreError::Protocol(format!("serialize majestic config: {e}")))?;
        let resp = self
            .send(endpoint, Method::POST, "api/v1/config.json", Some(body))
            .await?;
        Self::ensure_success(resp).await?;
        Ok(())
    }

    async fn update_raw_config(
        &self,
        endpoint: &MajesticEndpoint,
        raw_json: &str,
    ) -> CoreResult<()> {
        let _: Value = serde_json::from_str(raw_json)
            .map_err(|e| CoreError::InvalidArgument(format!("Invalid JSON: {e}")))?;
        let resp = self
            .send(
                endpoint,
                Method::POST,
                "api/v1/config.json",
                Some(raw_json.to_string()),
            )
            .await?;
        Self::ensure_success(resp).await?;
        Ok(())
    }

    async fn set_night_mode(&self, endpoint: &MajesticEndpoint, mode: NightMode) -> CoreResult<()> {
        let path = mode
            .endpoint_path()
            .ok_or_else(|| CoreError::InvalidArgument("unsupported night mode".into()))?;
        let resp = self.send(endpoint, Method::GET, path, None).await?;
        Self::ensure_success(resp).await?;
        Ok(())
    }

    async fn get_metrics(&self, endpoint: &MajesticEndpoint) -> CoreResult<String> {
        let resp =
            Self::ensure_success(self.send(endpoint, Method::GET, "metrics", None).await?).await?;
        resp.text()
            .await
            .map_err(|e| CoreError::Protocol(format!("read majestic metrics: {e}")))
    }

    async fn snapshot_jpeg(
        &self,
        endpoint: &MajesticEndpoint,
        options: MajesticSnapshotOptions,
    ) -> CoreResult<Vec<u8>> {
        let path = match (options.width, options.height) {
            (Some(w), Some(h)) => format!("image.jpg?width={w}&height={h}"),
            (Some(w), None) => format!("image.jpg?width={w}"),
            _ => "image.jpg".to_string(),
        };
        let resp =
            Self::ensure_success(self.send(endpoint, Method::GET, &path, None).await?).await?;
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| CoreError::Protocol(format!("read majestic snapshot: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn majestic_client_talks_to_mock_camera() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, ctype, body) = if req.contains("GET /api/v1/config.json") {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"video0":{"codec":"h265","fps":25,"size":"1920x1080","bitrate":4096},"isp":{"ircut":"auto"},"rtsp":{"enabled":true}}"#,
                    )
                } else if req.contains("GET /api/v1/info.json") {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"model":"OpenIPC Cam","firmware":"2.6.0","chip":"ssc338q","uptime":"2h"}"#,
                    )
                } else {
                    ("200 OK", "text/plain", "majestic_fps 25\n")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = MajesticHttpClient::new();
        let ep =
            MajesticHttpClient::build_endpoint(&addr.ip().to_string(), addr.port(), None).unwrap();
        assert!(client.ping(&ep).await);
        let cfg = client.get_config(&ep).await.unwrap();
        assert_eq!(cfg.codec.as_deref(), Some("h265"));
        assert_eq!(cfg.fps, Some(25));
        assert_eq!(cfg.night_mode, NightMode::Auto);
        let info = client.get_info(&ep).await.unwrap();
        assert_eq!(info.chip_model.as_deref(), Some("ssc338q"));
    }
}
