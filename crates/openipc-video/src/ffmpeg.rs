use std::path::{Path, PathBuf};
use std::process::Stdio;

use openipc_core::video::RtspTransport;
use openipc_core::{CoreError, CoreResult};
use tokio::process::{Child, Command};
use url::Url;

/// Resolves the `ffmpeg` binary (user override or system PATH).
pub fn resolve_ffmpeg(override_path: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|s| !s.trim().is_empty()) {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let exe_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Ok(paths) = std::env::var("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(exe_name);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Spawns `ffmpeg` decoding an RTSP stream into an MJPEG stdout pipe for cross-platform
/// pure-Rust RGBA texture display and browser WebSocket fan-out.
pub fn spawn_mjpeg_pipe(
    ffmpeg_bin: &Path,
    rtsp_url: &Url,
    transport: RtspTransport,
) -> CoreResult<Child> {
    let transport_arg = match transport {
        RtspTransport::Tcp => "tcp",
        RtspTransport::Udp => "udp",
    };

    Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-rtsp_transport",
            transport_arg,
            "-i",
            rtsp_url.as_str(),
            "-an",
            "-f",
            "mpjpeg",
            "-q:v",
            "5",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| CoreError::Io(format!("failed to spawn ffmpeg mjpeg pipe: {e}")))
}

/// Spawns `ffmpeg` remuxing RTSP video without re-encoding (`-c:v copy`) to MP4.
pub fn spawn_mp4_recorder(
    ffmpeg_bin: &Path,
    rtsp_url: &Url,
    output_file: &Path,
    transport: RtspTransport,
) -> CoreResult<Child> {
    let transport_arg = match transport {
        RtspTransport::Tcp => "tcp",
        RtspTransport::Udp => "udp",
    };

    Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-rtsp_transport",
            transport_arg,
            "-i",
            rtsp_url.as_str(),
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-movflags",
            "+frag_keyframe+empty_moov",
            "-y",
        ])
        .arg(output_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| CoreError::Io(format!("failed to spawn ffmpeg recorder: {e}")))
}

/// Exports a trimmed clip from an existing MP4 recording using stream copy.
pub async fn export_mp4_clip(
    ffmpeg_bin: &Path,
    input_file: &Path,
    output_file: &Path,
    start_offset_secs: u64,
    duration_secs: u64,
) -> CoreResult<()> {
    let status = Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &start_offset_secs.to_string(),
            "-t",
            &duration_secs.to_string(),
            "-i",
        ])
        .arg(input_file)
        .args(["-c", "copy", "-y"])
        .arg(output_file)
        .status()
        .await
        .map_err(|e| CoreError::Io(format!("ffmpeg clip export failed: {e}")))?;

    if !status.success() {
        return Err(CoreError::Protocol(format!(
            "ffmpeg clip export exited with status {:?}",
            status.code()
        )));
    }
    Ok(())
}
