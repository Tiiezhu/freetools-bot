use std::borrow::Cow;
use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::{timeout, Instant};

const INFO_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_URL_LEN: usize = 2048;
const STDERR_TAIL_LINES: usize = 30;
const STDERR_LINE_LIMIT: usize = 512;

#[derive(Debug, Clone)]
pub struct CancellationToken(Arc<watch::Sender<bool>>);

impl CancellationToken {
    pub fn new() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }

    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.0.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() && !*rx.borrow() {}
    }
}

#[derive(Debug)]
pub enum OmnigetError {
    Cancelled,
    Timeout,
}

impl std::fmt::Display for OmnigetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "Unduhan dibatalkan",
            Self::Timeout => "Proses melebihi batas waktu",
        })
    }
}

impl std::error::Error for OmnigetError {}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MediaInfo {
    pub url: String,
    pub platform: String,
    pub title: String,
    pub duration: f64,
    pub uploader: String,
    pub media_type: Option<String>,
    pub format_count: usize,
    pub thumbnail_url: Option<String>,
    pub file_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DownloadProgress {
    pub percent: f64,
    pub downloaded_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub speed_bps: Option<f64>,
    pub eta_seconds: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DownloadResult {
    pub platform: String,
    pub file_path: PathBuf,
    pub size: u64,
    pub duration: Option<f64>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum CliEvent {
    Progress(DownloadProgress),
    Complete {
        #[serde(default)]
        success: bool,
        #[serde(default)]
        platform: String,
        file_path: Option<PathBuf>,
        size: Option<u64>,
        duration: Option<f64>,
        error: Option<String>,
    },
}

/// Checks case-insensitively whether the trimmed input begins with `http://` or `https://`.
pub fn looks_like_url(raw: &str) -> bool {
    let s = raw.trim();
    s.get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        || s.get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
}

pub fn validate_url(raw: &str) -> Result<String> {
    let url = raw.trim();
    if url.is_empty() || url.len() > MAX_URL_LEN {
        bail!("URL kosong atau melebihi {MAX_URL_LEN} karakter");
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("URL tidak boleh mengandung spasi atau karakter kontrol");
    }
    let rest = if url
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        &url[8..]
    } else if url
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        &url[7..]
    } else {
        bail!("URL harus diawali http:// atau https://");
    };
    let auth = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if auth.contains('@') {
        bail!("URL tidak boleh mengandung kredensial (user:pass@)");
    }
    let host = if let Some(v6) = auth.strip_prefix('[') {
        let end = v6
            .find(']')
            .ok_or_else(|| anyhow!("Host IPv6 tidak valid"))?;
        let tail = &v6[end + 1..];
        if !tail.is_empty() {
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .filter(|&p| p > 0);
            if port.is_none() {
                bail!("Port pada URL tidak valid");
            }
        }
        &v6[..end]
    } else if let Some((h, port)) = auth.rsplit_once(':') {
        let parsed = port.parse::<u16>().ok().filter(|&p| p > 0);
        if parsed.is_none() {
            bail!("Port pada URL tidak valid");
        }
        if h.contains(':') {
            bail!("Host IPv6 harus diapit tanda kurung siku [...]");
        }
        h
    } else {
        auth
    };
    if host.is_empty()
        || host.contains(['\\', '<', '>', '"', '\'', '[', ']'])
        || host.starts_with('.')
    {
        bail!("Host pada URL tidak valid");
    }
    Ok(url.to_string())
}

pub async fn run_info(bin: &str, url: &str) -> Result<MediaInfo> {
    let clean = validate_url(url)?;
    let child = spawn_cli(bin, &["--json", "info", &clean])?;
    // kill_on_drop(true) terminates the child immediately if timeout drops the future.
    let output = timeout(INFO_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!(OmnigetError::Timeout))?
        .context("Gagal menunggu proses omniget info")?;
    let out = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        bail!(
            "omniget info gagal ({:?}): {}",
            output.status.code(),
            last_err(&err, &out)
        );
    }
    let mut last_parse_err = None;
    for line in out.lines().rev().map(str::trim) {
        if !line.starts_with('{') {
            continue;
        }
        match serde_json::from_str::<MediaInfo>(line) {
            Ok(info) => return Ok(info),
            Err(e) => last_parse_err = Some(e),
        }
    }
    match last_parse_err {
        Some(e) => Err(e).context("Gagal mem-parsing JSON dari omniget info"),
        None => bail!("Output JSON dari omniget info tidak ditemukan"),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_download<F, Fut>(
    bin: &str,
    url: &str,
    quality: Option<u32>,
    audio_only: bool,
    out_dir: &Path,
    timeout_secs: u64,
    mut on_progress: F,
    cancel: CancellationToken,
) -> Result<DownloadResult>
where
    F: FnMut(DownloadProgress) -> Fut,
    Fut: Future<Output = ()>,
{
    let clean = validate_url(url)?;
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder unduhan")?;

    let out_str = out_dir.to_string_lossy().into_owned();
    let q_str = quality.map(|q| q.to_string());
    let mut args = vec!["--json", "download", &clean, "--output", &out_str];
    if audio_only {
        args.push("--audio-only");
    } else if let Some(ref q) = q_str {
        args.extend(["--quality", q.as_str()]);
    }

    let mut child = spawn_cli(bin, &args)?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("Stdout gagal"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("Stderr gagal"))?;
    let stderr_task = tokio::spawn(drain_tail(stderr));

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut lines = BufReader::new(stdout).lines();
    let mut completion: Option<Result<DownloadResult, String>> = None;

    let status_res: Result<std::process::ExitStatus> = async {
        while let Some(raw) = wait_or_abort(&cancel, deadline, lines.next_line()).await? {
            let trimmed = raw.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            match parse_cli_event(trimmed) {
                Ok(CliEvent::Progress(p)) => on_progress(p).await,
                Ok(CliEvent::Complete {
                    success: true,
                    platform,
                    file_path: Some(file_path),
                    size,
                    duration,
                    ..
                }) => {
                    completion = Some(Ok(DownloadResult {
                        platform,
                        file_path,
                        size: size.unwrap_or(0),
                        duration,
                    }));
                }
                Ok(CliEvent::Complete { error, .. }) => {
                    completion = Some(Err(error.unwrap_or_else(|| "Unduhan gagal".into())));
                }
                Err(e) => tracing::debug!(error = %e, "Baris stdout non-event diabaikan"),
            }
        }
        wait_or_abort(&cancel, deadline, child.wait()).await
    }
    .await;

    let status = match status_res {
        Ok(s) => s,
        Err(e) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            return Err(e);
        }
    };
    let err_out = stderr_task.await.unwrap_or_default();

    match completion {
        Some(Ok(mut res)) => {
            // v70 audit: file_path dari CLI wajib di dalam out_dir.
            let canon_out = tokio::fs::canonicalize(out_dir)
                .await
                .unwrap_or_else(|_| out_dir.to_path_buf());
            let canon_file = tokio::fs::canonicalize(&res.file_path)
                .await
                .with_context(|| {
                    format!(
                        "File hasil unduhan tidak ditemukan: {}",
                        res.file_path.display()
                    )
                })?;
            if !canon_file.starts_with(&canon_out) {
                bail!("File hasil unduhan di luar folder unduhan ditolak");
            }
            res.file_path = canon_file;
            let meta = tokio::fs::metadata(&res.file_path).await.with_context(|| {
                format!(
                    "File hasil unduhan tidak ditemukan: {}",
                    res.file_path.display()
                )
            })?;
            if !meta.is_file() || meta.len() == 0 {
                bail!("File hasil unduhan kosong atau tidak valid");
            }
            res.size = meta.len();
            Ok(res)
        }
        Some(Err(msg)) => bail!("{msg}"),
        None if status.success() => bail!("omniget selesai tanpa mengirim event complete"),
        None => bail!(
            "omniget download gagal ({:?}): {}",
            status.code(),
            last_err(&err_out, "")
        ),
    }
}

pub async fn run_thumbnail(
    ytdlp_bin: &str,
    ffmpeg_bin: &str,
    url: &str,
    out_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf> {
    let clean = validate_url(url)?;
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder thumbnail")?;

    let mut args: Vec<String> = vec![
        "--write-thumbnail".into(),
        "--convert-thumbnails".into(),
        "jpg".into(),
        "--skip-download".into(),
        "--no-playlist".into(),
        "-o".into(),
        "thumb.%(ext)s".into(),
    ];
    push_ffmpeg_location(&mut args, ffmpeg_bin);
    args.push(clean);

    let output = run_cmd_with_cancel(ytdlp_bin, &args, Some(out_dir), INFO_TIMEOUT, &cancel)
        .await
        .context("Gagal menjalankan yt-dlp thumbnail")?;
    if !output.status.success() {
        bail!(
            "yt-dlp thumbnail gagal ({:?}): {}",
            output.status.code(),
            last_err(&output.stderr, &output.stdout)
        );
    }
    find_image_in_dir(out_dir)
        .await?
        .ok_or_else(|| anyhow!("Thumbnail tidak ditemukan untuk link ini"))
}

/// Fallback download via `yt-dlp` for CapCut links when HTML extraction fails.
pub async fn run_ytdlp_capcut(
    ytdlp_bin: &str,
    ffmpeg_bin: &str,
    url: &str,
    out_dir: &Path,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let clean = validate_url(url)?;
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder CapCut")?;
    let mut args: Vec<String> = vec![
        "--no-playlist".into(),
        "--max-filesize".into(),
        "200M".into(),
        "-o".into(),
        "capcut.%(ext)s".into(),
    ];
    push_ffmpeg_location(&mut args, ffmpeg_bin);
    args.push(clean);

    let output = run_cmd_with_cancel(
        ytdlp_bin,
        &args,
        Some(out_dir),
        Duration::from_secs(timeout_secs),
        cancel,
    )
    .await
    .context("Gagal menjalankan yt-dlp untuk CapCut")?;
    if !output.status.success() {
        bail!(
            "yt-dlp CapCut gagal ({:?}): {}",
            output.status.code(),
            last_err(&output.stderr, &output.stdout)
        );
    }
    let mut entries = tokio::fs::read_dir(out_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if entry
            .file_type()
            .await
            .map(|t| t.is_file())
            .unwrap_or(false)
        {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(
                ext.as_deref(),
                Some("mp4" | "mkv" | "webm" | "mov" | "unknown_video")
            ) {
                if ext.as_deref() == Some("unknown_video") {
                    let mp4 = path.with_extension("mp4");
                    tokio::fs::rename(&path, &mp4).await?;
                    return Ok(mp4);
                }
                return Ok(path);
            }
        }
    }
    bail!("File video CapCut tidak ditemukan setelah unduhan selesai")
}

/// Searches YouTube via `yt-dlp ytsearch1:<query>` and extracts MP3 using `ffmpeg`.
pub async fn run_ytdlp_audio_search(
    ytdlp_bin: &str,
    ffmpeg_bin: &str,
    query: &str,
    out_dir: &Path,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let q = query.trim();
    if q.is_empty() {
        bail!("Query pencarian audio kosong");
    }
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder audio")?;
    let search_target = format!("ytsearch1:{q}");
    let mut args: Vec<String> = vec![
        "--no-playlist".into(),
        "--max-filesize".into(),
        "200M".into(),
        "-x".into(),
        "--audio-format".into(),
        "mp3".into(),
        "--audio-quality".into(),
        "0".into(),
        "-o".into(),
        "track.%(ext)s".into(),
    ];
    push_ffmpeg_location(&mut args, ffmpeg_bin);
    args.push(search_target);

    let output = run_cmd_with_cancel(
        ytdlp_bin,
        &args,
        Some(out_dir),
        Duration::from_secs(timeout_secs),
        cancel,
    )
    .await
    .context("Gagal menjalankan yt-dlp pencarian audio")?;
    if !output.status.success() {
        bail!(
            "Gagal mengunduh audio ({:?}): {}",
            output.status.code(),
            last_err(&output.stderr, &output.stdout)
        );
    }
    let mut entries = tokio::fs::read_dir(out_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if entry
            .file_type()
            .await
            .map(|t| t.is_file())
            .unwrap_or(false)
            && matches!(
                path.extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("mp3" | "m4a" | "opus" | "ogg")
            )
        {
            return Ok(path);
        }
    }
    bail!("File audio MP3 tidak ditemukan setelah proses ekstraksi")
}

/// Downloads audio directly from a public URL (e.g. SoundCloud) as MP3 using `yt-dlp`.
pub async fn run_ytdlp_audio_url(
    ytdlp_bin: &str,
    ffmpeg_bin: &str,
    url: &str,
    out_dir: &Path,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let clean = validate_url(url)?;
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder audio")?;
    let mut args: Vec<String> = vec![
        "--no-playlist".into(),
        "--max-filesize".into(),
        "200M".into(),
        "-x".into(),
        "--audio-format".into(),
        "mp3".into(),
        "--audio-quality".into(),
        "0".into(),
        "-o".into(),
        "track.%(ext)s".into(),
    ];
    push_ffmpeg_location(&mut args, ffmpeg_bin);
    args.push(clean);

    let output = run_cmd_with_cancel(
        ytdlp_bin,
        &args,
        Some(out_dir),
        Duration::from_secs(timeout_secs),
        cancel,
    )
    .await
    .context("Gagal menjalankan yt-dlp untuk unduh audio")?;
    if !output.status.success() {
        bail!(
            "Gagal mengunduh audio ({:?}): {}",
            output.status.code(),
            last_err(&output.stderr, &output.stdout)
        );
    }
    let mut entries = tokio::fs::read_dir(out_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if entry
            .file_type()
            .await
            .map(|t| t.is_file())
            .unwrap_or(false)
            && matches!(
                path.extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("mp3" | "m4a" | "opus" | "ogg")
            )
        {
            return Ok(path);
        }
    }
    bail!("File audio MP3 tidak ditemukan setelah proses unduhan")
}

/// Extracts an MP3 audio track from a local video file using `ffmpeg`.
pub async fn extract_audio_mp3(
    ffmpeg_bin: &str,
    input: &Path,
    output_mp3: &Path,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<()> {
    let args = vec![
        "-y".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-vn".into(),
        "-c:a".into(),
        "libmp3lame".into(),
        "-q:a".into(),
        "2".into(),
        output_mp3.to_string_lossy().into_owned(),
    ];
    let out = run_cmd_with_cancel(
        ffmpeg_bin,
        &args,
        None,
        Duration::from_secs(timeout_secs),
        cancel,
    )
    .await
    .context("Gagal menjalankan ffmpeg untuk ekstraksi audio")?;
    if !out.status.success() {
        bail!(
            "ffmpeg gagal mengekstrak audio ({:?}): {}",
            out.status.code(),
            last_err(&out.stderr, &out.stdout)
        );
    }
    Ok(())
}

/// Converts an image (e.g. WebP/AVIF) to JPEG using `ffmpeg` so Telegram `send_photo` accepts it.
pub async fn convert_image_to_jpg(
    ffmpeg_bin: &str,
    input: &Path,
    output_jpg: &Path,
    cancel: &CancellationToken,
) -> Result<()> {
    let args = vec![
        "-y".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-frames:v".into(),
        "1".into(),
        "-q:v".into(),
        "2".into(),
        output_jpg.to_string_lossy().into_owned(),
    ];
    let out = run_cmd_with_cancel(ffmpeg_bin, &args, None, Duration::from_secs(60), cancel)
        .await
        .context("Gagal menjalankan ffmpeg untuk konversi gambar")?;
    if !out.status.success() {
        bail!(
            "ffmpeg gagal mengonversi gambar ({:?}): {}",
            out.status.code(),
            last_err(&out.stderr, &out.stdout)
        );
    }
    Ok(())
}

pub async fn find_image_in_dir(dir: &Path) -> Result<Option<PathBuf>> {
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .context("Gagal membaca folder gambar")?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if entry
            .file_type()
            .await
            .map(|t| t.is_file())
            .unwrap_or(false)
            && matches!(
                path.extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("jpg" | "jpeg" | "png" | "webp")
            )
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Probe metadata & direct stream URL for a web video page using `yt-dlp --dump-single-json`.
/// Drains stderr fully (anti-SIGPIPE) and caps stdout at 2 MB while respecting `cancel` and timeout.
pub async fn probe_ytdlp_stream_json(
    ytdlp_bin: &str,
    url: &str,
    max_bytes: u64,
    cancel: &CancellationToken,
) -> Result<serde_json::Value> {
    use tokio::io::AsyncReadExt;

    let clean = validate_url(url)?;
    let fmt_sel = format!(
        "best[ext=mp4][filesize<={max_bytes}]/best[filesize<={max_bytes}]/best[ext=mp4]/best"
    );
    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--dump-single-json",
        "--no-playlist",
        "--no-warnings",
        "-f",
        &fmt_sel,
        &clean,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Gagal menjalankan binary '{ytdlp_bin}'"))?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("Stdout gagal"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("Stderr gagal"))?;

    const MAX_JSON_STDOUT: usize = 2 * 1024 * 1024;
    let out_task = tokio::spawn(async move {
        let mut reader = stdout;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(n) = reader.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if buf.len() < MAX_JSON_STDOUT {
                let take = (MAX_JSON_STDOUT - buf.len()).min(n);
                buf.extend_from_slice(&chunk[..take]);
            }
            // Keep draining to EOF to prevent SIGPIPE on child.
        }
        buf
    });
    let err_task = tokio::spawn(drain_tail(stderr));
    let deadline = Instant::now() + Duration::from_secs(60);

    let status = match wait_or_abort(cancel, deadline, child.wait()).await {
        Ok(s) => s,
        Err(e) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return Err(e);
        }
    };
    let out_bytes = out_task.await.unwrap_or_default();
    let stderr_tail = err_task.await.unwrap_or_default();
    if !status.success() {
        let out_str = String::from_utf8_lossy(&out_bytes);
        bail!(
            "yt-dlp tidak dapat mengekstrak video ({:?}): {}",
            status.code(),
            last_err(&stderr_tail, &out_str)
        );
    }
    let out_str = String::from_utf8_lossy(&out_bytes);
    for line in out_str.lines().rev() {
        let t = line.trim();
        if t.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
                return Ok(v);
            }
        }
    }
    serde_json::from_slice::<serde_json::Value>(&out_bytes)
        .context("Output JSON yt-dlp tidak valid")
}

/// Download a streamable MP4 video via `yt-dlp`, bounded by `max_bytes` and `timeout_secs`.
pub async fn run_ytdlp_stream_download(
    ytdlp_bin: &str,
    ffmpeg_bin: &str,
    url: &str,
    out_dir: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<(PathBuf, u64)> {
    let clean = validate_url(url)?;
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder stream")?;
    let fmt_sel = format!(
        "best[ext=mp4][filesize<={max_bytes}]/best[filesize<={max_bytes}]/bestvideo[ext=mp4][filesize<={max_bytes}]+bestaudio[ext=m4a]/best[ext=mp4]/best"
    );
    let mut args: Vec<String> = vec![
        "--no-playlist".into(),
        "--no-warnings".into(),
        "--max-filesize".into(),
        max_bytes.to_string(),
        "-f".into(),
        fmt_sel,
        "--merge-output-format".into(),
        "mp4".into(),
        "-o".into(),
        "stream.%(ext)s".into(),
    ];
    push_ffmpeg_location(&mut args, ffmpeg_bin);
    args.push(clean);

    let output = run_cmd_with_cancel(
        ytdlp_bin,
        &args,
        Some(out_dir),
        Duration::from_secs(timeout_secs),
        cancel,
    )
    .await
    .context("Gagal menjalankan yt-dlp untuk streaming")?;
    if !output.status.success() {
        bail!(
            "yt-dlp gagal mengunduh video ({:?}): {}",
            output.status.code(),
            last_err(&output.stderr, &output.stdout)
        );
    }

    let mut entries = tokio::fs::read_dir(out_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if entry
            .file_type()
            .await
            .map(|t| t.is_file())
            .unwrap_or(false)
        {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(
                ext.as_deref(),
                Some("mp4" | "mkv" | "webm" | "mov" | "unknown_video")
            ) {
                let final_path = if ext.as_deref() == Some("unknown_video") {
                    let mp4 = path.with_extension("mp4");
                    tokio::fs::rename(&path, &mp4).await?;
                    mp4
                } else {
                    path
                };
                let meta = tokio::fs::metadata(&final_path).await?;
                if meta.len() == 0 {
                    bail!("File video hasil unduhan kosong (0 byte).");
                }
                return Ok((final_path, meta.len()));
            }
        }
    }
    bail!(
        "File video tidak ditemukan setelah ekstraksi selesai (kemungkinan melebihi batas ukuran)."
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatPlaylistVideo {
    pub id: Option<String>,
    pub title: String,
    pub url: String,
    pub duration_secs: Option<u64>,
    pub view_count: Option<u64>,
}

/// Parses JSON-lines output from `yt-dlp --flat-playlist --dump-json` into validated video items.
pub fn parse_ytdlp_flat_playlist_jsonl(
    raw: &str,
    tiktok_username_fallback: Option<&str>,
    max_items: usize,
) -> Vec<FlatPlaylistVideo> {
    let mut out = Vec::new();
    let cap = max_items.min(12);
    if cap == 0 {
        return out;
    }
    for line in raw.lines() {
        if out.len() >= cap {
            break;
        }
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let id = v
            .get("id")
            .and_then(|x| {
                x.as_str()
                    .map(str::to_string)
                    .or_else(|| x.as_u64().map(|n| n.to_string()))
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let raw_url = v
            .get("webpage_url")
            .or_else(|| v.get("url"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                let user = tiktok_username_fallback?;
                let vid = id.as_deref()?;
                if vid
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    Some(format!("https://www.tiktok.com/@{user}/video/{vid}"))
                } else {
                    None
                }
            });

        let Some(candidate_url) = raw_url else {
            continue;
        };
        let Ok(valid_url) = validate_url(&candidate_url) else {
            continue;
        };

        let title = v
            .get("title")
            .or_else(|| v.get("description"))
            .and_then(serde_json::Value::as_str)
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Video #{}", out.len() + 1));

        let duration_secs = v.get("duration").and_then(|d| {
            d.as_u64().or_else(|| {
                d.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
        });
        let view_count = v.get("view_count").and_then(serde_json::Value::as_u64);

        out.push(FlatPlaylistVideo {
            id,
            title,
            url: valid_url,
            duration_secs,
            view_count,
        });
    }
    out
}

/// Lists recent public videos of a TikTok user via `yt-dlp --flat-playlist --dump-json` (no login).
/// Uses a bounded timeout (20s) and drains stderr fully (anti-SIGPIPE).
pub async fn list_tiktok_profile_videos(
    ytdlp_bin: &str,
    username: &str,
    max_items: usize,
    cancel: &CancellationToken,
) -> Result<Vec<FlatPlaylistVideo>> {
    use tokio::io::AsyncReadExt;

    let clean_user = username.trim().trim_start_matches('@');
    if clean_user.is_empty()
        || !clean_user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("Username TikTok tidak valid");
    }
    let profile_url = format!("https://www.tiktok.com/@{clean_user}");
    let limit = max_items.clamp(1, 8);
    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--flat-playlist",
        "--dump-json",
        "--no-warnings",
        "--playlist-end",
        &limit.to_string(),
        &profile_url,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Gagal menjalankan binary '{ytdlp_bin}'"))?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("Stdout gagal"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("Stderr gagal"))?;

    const MAX_JSONL_STDOUT: usize = 512 * 1024;
    let out_task = tokio::spawn(async move {
        let mut reader = stdout;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(n) = reader.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if buf.len() < MAX_JSONL_STDOUT {
                let take = (MAX_JSONL_STDOUT - buf.len()).min(n);
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        buf
    });
    let err_task = tokio::spawn(drain_tail(stderr));
    let deadline = Instant::now() + Duration::from_secs(20);

    let status = match wait_or_abort(cancel, deadline, child.wait()).await {
        Ok(s) => s,
        Err(e) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return Err(e);
        }
    };
    let out_bytes = out_task.await.unwrap_or_default();
    let stderr_tail = err_task.await.unwrap_or_default();
    let out_str = String::from_utf8_lossy(&out_bytes);
    let videos = parse_ytdlp_flat_playlist_jsonl(&out_str, Some(clean_user), limit);
    if !videos.is_empty() {
        return Ok(videos);
    }
    if !status.success() {
        bail!(
            "yt-dlp gagal memuat daftar video ({:?}): {}",
            status.code(),
            last_err(&stderr_tail, &out_str)
        );
    }
    Ok(Vec::new())
}

struct CmdOutput {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

async fn run_cmd_with_cancel(
    bin: &str,
    args: &[String],
    cwd: Option<&Path>,
    max_duration: Duration,
    cancel: &CancellationToken,
) -> Result<CmdOutput> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Gagal menjalankan binary '{bin}'"))?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("Stdout gagal"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("Stderr gagal"))?;
    let out_task = tokio::spawn(drain_tail(stdout));
    let err_task = tokio::spawn(drain_tail(stderr));
    let deadline = Instant::now() + max_duration;

    let status = match wait_or_abort(cancel, deadline, child.wait()).await {
        Ok(s) => s,
        Err(e) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return Err(e);
        }
    };
    let stdout = out_task.await.unwrap_or_default();
    let stderr = err_task.await.unwrap_or_default();
    Ok(CmdOutput {
        status,
        stdout,
        stderr,
    })
}

fn push_ffmpeg_location(args: &mut Vec<String>, ffmpeg_bin: &str) {
    let p = Path::new(ffmpeg_bin);
    if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        args.push("--ffmpeg-location".into());
        args.push(parent.to_string_lossy().into_owned());
    }
}

/// Drains an async reader completely (preventing SIGPIPE in child processes) while keeping
/// only the last `STDERR_TAIL_LINES` non-empty lines in memory.
pub(crate) async fn drain_tail<R: AsyncRead + Unpin>(reader: R) -> String {
    let mut lines = BufReader::new(reader).lines();
    let mut tail = VecDeque::with_capacity(STDERR_TAIL_LINES);
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        let clipped: String = trimmed.chars().take(STDERR_LINE_LIMIT).collect();
        tail.push_back(clipped);
    }
    tail.into_iter().collect::<Vec<_>>().join("\n")
}

async fn wait_or_abort<T>(
    cancel: &CancellationToken,
    deadline: Instant,
    fut: impl Future<Output = std::io::Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(OmnigetError::Cancelled.into()),
        _ = tokio::time::sleep_until(deadline) => Err(OmnigetError::Timeout.into()),
        res = fut => res.map_err(Into::into),
    }
}

fn spawn_cli(bin: &str, args: &[&str]) -> Result<Child> {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Gagal menjalankan binary omniget '{bin}'"))
}

fn last_err(stderr: &str, stdout: &str) -> String {
    let src = if !stderr.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    let line = src
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("tanpa detail");
    if line.chars().count() <= 300 {
        line.into()
    } else {
        format!("{}...", line.chars().take(300).collect::<String>())
    }
}

fn parse_cli_event(line: &str) -> serde_json::Result<CliEvent> {
    match serde_json::from_str::<CliEvent>(line) {
        Ok(ev) => Ok(ev),
        Err(first_err) => {
            if line.contains(":Some(") || line.contains(":None") {
                serde_json::from_str::<CliEvent>(&normalize_progress_json(line))
            } else {
                Err(first_err)
            }
        }
    }
}

/// Normalizes omniget-cli's Debug-formatted Option fields (`:Some(N)` / `:None`) into valid JSON.
fn normalize_progress_json(line: &str) -> Cow<'_, str> {
    if !line.contains(":Some(") && !line.contains(":None") {
        return Cow::Borrowed(line);
    }
    let s = line.replace(":None", ":null");
    let (mut out, mut rest) = (String::with_capacity(s.len()), s.as_str());
    while let Some(i) = rest.find(":Some(") {
        out.push_str(&rest[..i]);
        out.push(':');
        let after = &rest[i + 6..];
        if let Some(end) = after.find(')') {
            out.push_str(&after[..end]);
            rest = &after[end + 1..];
        } else {
            out.push_str("Some(");
            rest = after;
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_url_cases() {
        assert!(validate_url("https://example.com/video").is_ok());
        assert!(validate_url("HTTPS://YouTube.com/watch?v=123").is_ok());
        assert!(validate_url("http://[::1]:8080/test").is_ok());
        assert!(validate_url("ftp://example.com/a").is_err());
        assert!(validate_url("https://user:pass@example.com").is_err());
        assert!(validate_url("https://example.com/a b").is_err());
        assert!(validate_url("http://::1/test").is_err());
        assert!(validate_url("https://example.com:0/test").is_err());
        assert!(validate_url("https://.example.com/test").is_err());
        assert!(looks_like_url("HTTPS://youtu.be/abc"));
        assert!(!looks_like_url("halo dunia"));
    }

    #[test]
    fn test_parse_cli_event_preserves_complete_strings() {
        let complete = r#"{"type":"complete","success":true,"platform":"yt","file_path":"/tmp/Artist:None.mp4","size":1234}"#;
        let ev = parse_cli_event(complete).expect("valid json");
        match ev {
            CliEvent::Complete {
                file_path: Some(p), ..
            } => assert_eq!(p, PathBuf::from("/tmp/Artist:None.mp4")),
            _ => panic!("expected Complete"),
        }

        let prog = r#"{"type":"progress","percent":42.5,"downloaded_bytes":Some(1024),"total_bytes":Some(2048),"speed_bps":None,"eta_seconds":Some(3)}"#;
        let ev = parse_cli_event(prog).expect("normalized progress");
        match ev {
            CliEvent::Progress(p) => {
                assert_eq!(p.percent, 42.5);
                assert_eq!(p.downloaded_bytes, Some(1024));
                assert_eq!(p.total_bytes, Some(2048));
                assert_eq!(p.speed_bps, None);
                assert_eq!(p.eta_seconds, Some(3));
            }
            _ => panic!("expected Progress"),
        }
    }

    #[tokio::test]
    async fn test_drain_tail_keeps_last_lines() {
        let mut input = String::new();
        for i in 1..=100 {
            input.push_str(&format!("line {i}\n"));
        }
        let out = drain_tail(input.as_bytes()).await;
        assert!(!out.contains("line 1\n"));
        assert!(out.contains("line 100"));
        assert_eq!(out.lines().count(), STDERR_TAIL_LINES);
    }

    #[test]
    fn test_parse_ytdlp_flat_playlist_jsonl_tiktok() {
        let raw = r#"WARNING: some warning
{"id":"7401","title":"Video Pertama","webpage_url":"https://www.tiktok.com/@tiktok/video/7401","duration":18.4,"view_count":125000}
{"id":"7402","description":"Tanpa webpage_url","duration":32,"view_count":5400}
{"id":"bad","url":"javascript:alert(1)","title":"Bad URL"}
{"id":"7403","title":"Video Ketiga","url":"https://www.tiktok.com/@tiktok/video/7403"}
"#;
        let items = parse_ytdlp_flat_playlist_jsonl(raw, Some("tiktok"), 2);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Video Pertama");
        assert_eq!(items[0].url, "https://www.tiktok.com/@tiktok/video/7401");
        assert_eq!(items[0].duration_secs, Some(18));
        assert_eq!(items[0].view_count, Some(125_000));
        assert_eq!(items[1].title, "Tanpa webpage_url");
        assert_eq!(items[1].url, "https://www.tiktok.com/@tiktok/video/7402");
        assert_eq!(items[1].duration_secs, Some(32));
    }
}
