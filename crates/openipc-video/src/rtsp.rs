use std::time::Duration;

use base64::Engine as _;
use md5::{Digest as _, Md5};
use openipc_core::entities::CameraCredentials;
use openipc_core::{CoreError, CoreResult};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdpMediaTrack {
    pub media_type: String,
    pub codec: Option<String>,
    pub clock_rate: Option<u32>,
    pub control: Option<String>,
    pub resolution: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspProbeResult {
    pub url: Url,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub resolution: Option<(u32, u32)>,
    pub tracks: Vec<SdpMediaTrack>,
    pub server_header: Option<String>,
}

/// Pure-Rust RTSP client & SDP parser supporting OPTIONS/DESCRIBE + Basic/Digest auth.
pub struct RtspClient;

impl RtspClient {
    pub async fn probe(
        url: &Url,
        credentials: Option<&CameraCredentials>,
        timeout: Duration,
    ) -> CoreResult<RtspProbeResult> {
        let host = url
            .host_str()
            .ok_or_else(|| CoreError::InvalidArgument("RTSP URL missing host".into()))?;
        let port = url.port().unwrap_or(554);
        let addr = format!("{host}:{port}");

        let stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| CoreError::Unreachable(format!("RTSP connect timeout to {addr}")))?
            .map_err(|e| CoreError::Unreachable(format!("RTSP connect to {addr} failed: {e}")))?;

        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let clean_url = strip_userinfo(url);
        let url_str = clean_url.as_str();

        // 1. OPTIONS
        let opts_req =
            format!("OPTIONS {url_str} RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: Rust-IPC/0.1\r\n\r\n");
        write_half
            .write_all(opts_req.as_bytes())
            .await
            .map_err(|e| CoreError::Io(format!("RTSP OPTIONS write: {e}")))?;
        let opts_resp = tokio::time::timeout(timeout, read_rtsp_response(&mut reader))
            .await
            .map_err(|_| CoreError::Unreachable("RTSP OPTIONS read timeout".into()))??;
        let server_header = opts_resp.header("server").map(str::to_string);

        // 2. DESCRIBE (handle unauthenticated first, then Basic/Digest on 401)
        let describe_req = format!(
            "DESCRIBE {url_str} RTSP/1.0\r\nCSeq: 2\r\nAccept: application/sdp\r\nUser-Agent: Rust-IPC/0.1\r\n\r\n"
        );
        write_half
            .write_all(describe_req.as_bytes())
            .await
            .map_err(|e| CoreError::Io(format!("RTSP DESCRIBE write: {e}")))?;

        let mut resp = tokio::time::timeout(timeout, read_rtsp_response(&mut reader))
            .await
            .map_err(|_| CoreError::Unreachable("RTSP DESCRIBE read timeout".into()))??;

        if resp.status_code == 401 {
            let creds = credentials
                .cloned()
                .or_else(|| creds_from_url(url))
                .ok_or_else(|| {
                    CoreError::Unauthorized("RTSP server requires credentials".into())
                })?;
            let www_auth = resp.header("www-authenticate").unwrap_or("");
            let auth_header = build_rtsp_auth(www_auth, "DESCRIBE", url_str, &creds)?;

            let auth_req = format!(
                "DESCRIBE {url_str} RTSP/1.0\r\nCSeq: 3\r\nAccept: application/sdp\r\nAuthorization: {auth_header}\r\nUser-Agent: Rust-IPC/0.1\r\n\r\n"
            );
            write_half
                .write_all(auth_req.as_bytes())
                .await
                .map_err(|e| CoreError::Io(format!("RTSP auth DESCRIBE write: {e}")))?;
            resp = tokio::time::timeout(timeout, read_rtsp_response(&mut reader))
                .await
                .map_err(|_| CoreError::Unreachable("RTSP auth DESCRIBE timeout".into()))??;
        }

        if resp.status_code == 401 {
            return Err(CoreError::Unauthorized("RTSP authentication failed".into()));
        }
        if resp.status_code != 200 {
            return Err(CoreError::Protocol(format!(
                "RTSP DESCRIBE returned status {}",
                resp.status_code
            )));
        }

        let sdp = String::from_utf8_lossy(&resp.body);
        let tracks = parse_sdp(&sdp);
        let video_track = tracks.iter().find(|t| t.media_type == "video");
        let audio_track = tracks.iter().find(|t| t.media_type == "audio");

        Ok(RtspProbeResult {
            url: clean_url,
            video_codec: video_track.and_then(|t| t.codec.clone()),
            audio_codec: audio_track.and_then(|t| t.codec.clone()),
            resolution: video_track.and_then(|t| t.resolution),
            tracks,
            server_header,
        })
    }
}

struct RtspResponse {
    status_code: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RtspResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn read_rtsp_response<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> CoreResult<RtspResponse> {
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .await
        .map_err(|e| CoreError::Io(format!("RTSP read status: {e}")))?;
    if n == 0 {
        return Err(CoreError::Protocol("RTSP server closed connection".into()));
    }
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| CoreError::Protocol(format!("malformed RTSP status: {status_line}")))?;

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|e| CoreError::Io(format!("RTSP read header: {e}")))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    let mut body = vec![0u8; content_length.min(1024 * 1024)];
    if !body.is_empty() {
        reader
            .read_exact(&mut body)
            .await
            .map_err(|e| CoreError::Io(format!("RTSP read body: {e}")))?;
    }

    Ok(RtspResponse {
        status_code,
        headers,
        body,
    })
}

pub fn parse_sdp(sdp: &str) -> Vec<SdpMediaTrack> {
    let mut tracks = Vec::new();
    let mut current: Option<SdpMediaTrack> = None;

    for raw in sdp.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some(prev) = current.take() {
                tracks.push(prev);
            }
            let media_type = rest.split_whitespace().next().unwrap_or("").to_string();
            current = Some(SdpMediaTrack {
                media_type,
                codec: None,
                clock_rate: None,
                control: None,
                resolution: None,
            });
        } else if let Some(track) = current.as_mut() {
            if let Some(rest) = line.strip_prefix("a=rtpmap:") {
                if let Some((_, encoding)) = rest.split_once(' ') {
                    let mut parts = encoding.split('/');
                    if let Some(codec) = parts.next() {
                        track.codec = Some(codec.trim().to_string());
                    }
                    if let Some(rate) = parts.next().and_then(|s| s.trim().parse::<u32>().ok()) {
                        track.clock_rate = Some(rate);
                    }
                }
            } else if let Some(ctrl) = line.strip_prefix("a=control:") {
                track.control = Some(ctrl.trim().to_string());
            } else if let Some(fs) = line.strip_prefix("a=framesize:") {
                if let Some((_, dims)) = fs.split_once(' ') {
                    if let Some((w, h)) = dims.trim().split_once('-') {
                        if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                            track.resolution = Some((w, h));
                        }
                    }
                }
            }
        }
    }
    if let Some(last) = current {
        tracks.push(last);
    }
    tracks
}

fn strip_userinfo(url: &Url) -> Url {
    let mut u = url.clone();
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u
}

fn creds_from_url(url: &Url) -> Option<CameraCredentials> {
    let u = url.username();
    if u.is_empty() {
        return None;
    }
    Some(CameraCredentials::new(u, url.password().unwrap_or("")))
}

fn build_rtsp_auth(
    www_auth: &str,
    method: &str,
    uri: &str,
    creds: &CameraCredentials,
) -> CoreResult<String> {
    if let Some(rest) = www_auth
        .trim()
        .strip_prefix("Digest ")
        .or_else(|| www_auth.trim().strip_prefix("digest "))
    {
        let mut realm = None;
        let mut nonce = None;
        for part in rest.split(',') {
            if let Some((k, v)) = part.trim().split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().trim_matches('"').to_string();
                if key == "realm" {
                    realm = Some(val);
                } else if key == "nonce" {
                    nonce = Some(val);
                }
            }
        }
        if let (Some(realm), Some(nonce)) = (realm, nonce) {
            let ha1 = md5_hex(&format!("{}:{}:{}", creds.username, realm, creds.password));
            let ha2 = md5_hex(&format!("{method}:{uri}"));
            let response = md5_hex(&format!("{ha1}:{nonce}:{ha2}"));
            return Ok(format!(
                "Digest username=\"{}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\"",
                creds.username
            ));
        }
    }

    let raw = format!("{}:{}", creds.username, creds.password);
    let b64 = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
    Ok(format!("Basic {b64}"))
}

fn md5_hex(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    let out = h.finalize();
    out.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parses_h265_and_audio_sdp() {
        let sdp = "v=0\r\n\
                   m=video 0 RTP/AVP 96\r\n\
                   a=rtpmap:96 H265/90000\r\n\
                   a=framesize:96 1920-1080\r\n\
                   a=control:track0\r\n\
                   m=audio 0 RTP/AVP 8\r\n\
                   a=rtpmap:8 PCMA/8000\r\n\
                   a=control:track1\r\n";
        let tracks = parse_sdp(sdp);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].codec.as_deref(), Some("H265"));
        assert_eq!(tracks[0].resolution, Some((1920, 1080)));
        assert_eq!(tracks[1].codec.as_deref(), Some("PCMA"));
    }

    #[tokio::test]
    async fn probes_mock_rtsp_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            let opts = "RTSP/1.0 200 OK\r\nCSeq: 1\r\nServer: Majestic-RTSP\r\nPublic: OPTIONS, DESCRIBE, SETUP, PLAY\r\n\r\n";
            sock.write_all(opts.as_bytes()).await.unwrap();

            let _ = sock.read(&mut buf).await.unwrap();
            let sdp = "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=framesize:96 1280-720\r\n";
            let desc = format!(
                "RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                sdp.len()
            );
            sock.write_all(desc.as_bytes()).await.unwrap();
        });

        let url = Url::parse(&format!("rtsp://{addr}/stream=0")).unwrap();
        let probe = RtspClient::probe(&url, None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(probe.video_codec.as_deref(), Some("H264"));
        assert_eq!(probe.resolution, Some((1280, 720)));
        assert_eq!(probe.server_header.as_deref(), Some("Majestic-RTSP"));
    }
}
