use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION, REFERER, USER_AGENT};
use reqwest::{Client, Response, Url};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::Instant;

use crate::omniget::{drain_tail, CancellationToken, OmnigetError};
use crate::ssrf;
use crate::tiiezhu::html_unescape;

const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_CANDIDATES_TO_TRY: usize = 6;
const HTML_FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

const NON_VIDEO_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "ico", "avif", "tif", "tiff", "html", "htm",
    "xhtml", "php", "asp", "aspx", "jsp", "js", "mjs", "css", "json", "xml", "vtt", "srt", "ass",
    "txt", "pdf", "zip", "rar", "7z", "swf", "woff", "woff2", "ttf",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CandidateKind {
    DirectMp4Webm,
    DirectMov,
    DirectOther,
    HlsM3u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoCandidate {
    pub url: String,
    pub kind: CandidateKind,
}

#[derive(Debug, Clone)]
pub struct GenericProbe {
    pub title: String,
    pub page_url: String,
    pub candidates: Vec<VideoCandidate>,
}

#[derive(Debug, Clone)]
pub struct GenericVideoResult {
    pub title: String,
    pub file_path: PathBuf,
    pub size: u64,
    pub media_url: String,
    pub is_direct_browser_url: bool,
}

fn no_redirect_client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let built = Client::builder()
        .user_agent(BROWSER_UA)
        .connect_timeout(CONNECT_TIMEOUT)
        // Redirects are followed manually so every hop goes through DNS SSRF checks.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("Gagal menginisialisasi HTTP client ekstraktor generik")?;
    Ok(CLIENT.get_or_init(|| built))
}

async fn fetch_public_with_redirects(
    raw_url: &str,
    referer: Option<&str>,
    accept: &str,
    req_timeout: Duration,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<(Response, String)> {
    let client = no_redirect_client()?;
    let mut current = ssrf::validate_public_url(raw_url).await?;

    for hop in 0..=MAX_REDIRECTS {
        let mut req = client
            .get(&current)
            .header(USER_AGENT, BROWSER_UA)
            .header("Accept", accept)
            .timeout(req_timeout);
        if let Some(r) = referer {
            req = req.header(REFERER, r);
        }

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            _ = tokio::time::sleep_until(deadline) => return Err(OmnigetError::Timeout.into()),
            res = req.send() => res.map_err(|e| anyhow!("Gagal menghubungi server: {}", e.without_url()))?,
        };

        if resp.status().is_redirection() {
            if hop == MAX_REDIRECTS {
                bail!("Terlalu banyak redirect");
            }
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("Redirect tanpa header Location")?;
            let next = Url::parse(&current)
                .ok()
                .and_then(|base| base.join(loc).ok())
                .context("URL redirect tidak valid")?;
            current = ssrf::validate_public_url(next.as_str()).await?;
            continue;
        }

        return Ok((resp, current));
    }

    bail!("Terlalu banyak redirect")
}

async fn read_bounded_html(
    resp: Response,
    max_bytes: usize,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<String> {
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            _ = tokio::time::sleep_until(deadline) => return Err(OmnigetError::Timeout.into()),
            item = stream.next() => item,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.context("Gagal membaca halaman HTML")?;
        if buf.len() + chunk.len() > max_bytes {
            let take = max_bytes.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..take]);
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub async fn probe_page(raw_url: &str, cancel: &CancellationToken) -> Result<GenericProbe> {
    let deadline = Instant::now() + HTML_FETCH_TIMEOUT;
    let (resp, final_url) = fetch_public_with_redirects(
        raw_url,
        None,
        "text/html,application/xhtml+xml,video/*;q=0.9,*/*;q=0.8",
        HTML_FETCH_TIMEOUT,
        cancel,
        deadline,
    )
    .await?;

    if !resp.status().is_success() {
        bail!("Halaman mengembalikan HTTP {}", resp.status().as_u16());
    }

    let ctype = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if ctype.starts_with("video/") {
        let kind = if ctype.contains("mp4") || ctype.contains("webm") {
            CandidateKind::DirectMp4Webm
        } else {
            CandidateKind::DirectOther
        };
        return Ok(GenericProbe {
            title: title_from_url(&final_url),
            page_url: final_url.clone(),
            candidates: vec![VideoCandidate {
                url: final_url,
                kind,
            }],
        });
    }

    if ctype.contains("mpegurl") {
        return Ok(GenericProbe {
            title: title_from_url(&final_url),
            page_url: final_url.clone(),
            candidates: vec![VideoCandidate {
                url: final_url,
                kind: CandidateKind::HlsM3u8,
            }],
        });
    }

    let html = read_bounded_html(resp, MAX_HTML_BYTES, cancel, deadline).await?;
    let title = extract_page_title(&html).unwrap_or_else(|| title_from_url(&final_url));
    let candidates = extract_video_candidates(&html, &final_url);
    if candidates.is_empty() {
        bail!("Tidak ditemukan tautan video pada halaman");
    }

    Ok(GenericProbe {
        title,
        page_url: final_url,
        candidates,
    })
}

pub async fn download_generic_video(
    ffmpeg_bin: &str,
    raw_url: &str,
    out_dir: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<GenericVideoResult> {
    let probe = probe_page(raw_url, cancel).await?;
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder unduhan")?;

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(30));
    let mut last_err: Option<anyhow::Error> = None;
    let mut over_limit_err: Option<anyhow::Error> = None;

    for (idx, candidate) in probe
        .candidates
        .iter()
        .take(MAX_CANDIDATES_TO_TRY)
        .enumerate()
    {
        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }
        let validated = match ssrf::validate_public_url(&candidate.url).await {
            Ok(u) => u,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };

        let attempt = match candidate.kind {
            CandidateKind::HlsM3u8 => {
                let dest = out_dir.join(format!("generic_{idx}.mp4"));
                download_hls_ffmpeg(
                    ffmpeg_bin,
                    &validated,
                    &probe.page_url,
                    &dest,
                    max_bytes,
                    deadline,
                    cancel,
                )
                .await
                .map(|size| (dest, size, false))
            }
            CandidateKind::DirectMp4Webm
            | CandidateKind::DirectMov
            | CandidateKind::DirectOther => {
                match download_direct_candidate(
                    &validated,
                    &probe.page_url,
                    out_dir,
                    idx,
                    max_bytes,
                    deadline,
                    cancel,
                )
                .await
                {
                    Ok(DirectOutcome::Saved { path, size }) => Ok((path, size, true)),
                    Ok(DirectOutcome::HlsPlaylist(hls_url)) => {
                        let dest = out_dir.join(format!("generic_{idx}.mp4"));
                        download_hls_ffmpeg(
                            ffmpeg_bin,
                            &hls_url,
                            &probe.page_url,
                            &dest,
                            max_bytes,
                            deadline,
                            cancel,
                        )
                        .await
                        .map(|size| (dest, size, false))
                    }
                    Err(e) => Err(e),
                }
            }
        };

        match attempt {
            Ok((file_path, size, is_direct)) => {
                return Ok(GenericVideoResult {
                    title: probe.title,
                    file_path,
                    size,
                    media_url: validated,
                    is_direct_browser_url: is_direct,
                });
            }
            Err(e) if e.downcast_ref::<OmnigetError>().is_some() => return Err(e),
            Err(e) => {
                if e.to_string().contains("melebihi batas") && over_limit_err.is_none() {
                    over_limit_err = Some(e);
                } else {
                    last_err = Some(e);
                }
            }
        }
    }

    if let Some(e) = over_limit_err {
        return Err(e);
    }
    Err(last_err.unwrap_or_else(|| anyhow!("Tidak ada kandidat video yang dapat diunduh")))
}

enum DirectOutcome {
    Saved { path: PathBuf, size: u64 },
    HlsPlaylist(String),
}

async fn download_direct_candidate(
    url: &str,
    referer: &str,
    out_dir: &Path,
    idx: usize,
    max_bytes: u64,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<DirectOutcome> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(OmnigetError::Timeout.into());
    }

    let (resp, final_url) = fetch_public_with_redirects(
        url,
        Some(referer),
        "video/*,application/octet-stream;q=0.9,*/*;q=0.5",
        remaining,
        cancel,
        deadline,
    )
    .await?;

    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status().as_u16());
    }

    let ctype = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if ctype.contains("mpegurl") {
        return Ok(DirectOutcome::HlsPlaylist(final_url));
    }
    if ctype.contains("text/html") || ctype.starts_with("image/") || ctype.contains("text/plain") {
        bail!("Respon bukan video ({ctype})");
    }

    let content_len = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| resp.content_length());
    if let Some(len) = content_len {
        if len > max_bytes {
            bail!(
                "Ukuran video ({:.1} MB) melebihi batas {} MB",
                len as f64 / 1_048_576.0,
                (max_bytes / 1_048_576).max(1)
            );
        }
    }

    let ext = ext_from_video_meta(&ctype, &final_url);
    let dest = out_dir.join(format!("generic_{idx}.{ext}"));
    let mut file = tokio::fs::File::create(&dest).await?;
    let mut written = 0u64;
    let mut stream = resp.bytes_stream();

    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                drop(file);
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(OmnigetError::Cancelled.into());
            }
            _ = tokio::time::sleep_until(deadline) => {
                drop(file);
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(OmnigetError::Timeout.into());
            }
            item = stream.next() => item,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.context("Koneksi terputus saat mengunduh video")?;
        if written == 0 && chunk.starts_with(b"#EXTM3U") {
            drop(file);
            let _ = tokio::fs::remove_file(&dest).await;
            return Ok(DirectOutcome::HlsPlaylist(final_url));
        }
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            drop(file);
            let _ = tokio::fs::remove_file(&dest).await;
            bail!(
                "Ukuran video melebihi batas {} MB",
                (max_bytes / 1_048_576).max(1)
            );
        }
        file.write_all(&chunk).await?;
    }

    file.flush().await?;
    if written == 0 {
        let _ = tokio::fs::remove_file(&dest).await;
        bail!("File video kosong (0 byte)");
    }
    Ok(DirectOutcome::Saved {
        path: dest,
        size: written,
    })
}

async fn download_hls_ffmpeg(
    ffmpeg_bin: &str,
    m3u8_url: &str,
    referer: &str,
    dest: &Path,
    max_bytes: u64,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<u64> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(OmnigetError::Timeout.into());
    }
    let (resp, clean_m3u8) = fetch_public_with_redirects(
        m3u8_url,
        Some(referer),
        "application/vnd.apple.mpegurl,application/x-mpegURL,*/*;q=0.8",
        remaining.min(HTML_FETCH_TIMEOUT),
        cancel,
        deadline,
    )
    .await?;
    if !resp.status().is_success() {
        bail!("Playlist HLS mengembalikan HTTP {}", resp.status().as_u16());
    }
    let playlist = read_bounded_html(resp, 512 * 1024, cancel, deadline).await?;
    validate_hls_playlist(&playlist, &clean_m3u8)?;

    // Stop ffmpeg shortly past max_bytes so oversized streams cannot fill disk,
    // while still letting us detect the overshoot after exit.
    let hard_cap = max_bytes.saturating_add(1_048_576);

    let mut args = vec![
        "-y".to_string(),
        // Restrict input protocols so a hostile playlist cannot read local files.
        "-protocol_whitelist".to_string(),
        "http,https,tcp,tls,crypto".to_string(),
        "-user_agent".to_string(),
        BROWSER_UA.to_string(),
    ];
    if !referer.contains(['\r', '\n']) {
        args.push("-headers".to_string());
        args.push(format!("Referer: {referer}\r\n"));
    }
    args.extend([
        "-i".to_string(),
        clean_m3u8,
        "-c".to_string(),
        "copy".to_string(),
        "-fs".to_string(),
        hard_cap.to_string(),
        dest.to_string_lossy().into_owned(),
    ]);

    let mut child = Command::new(ffmpeg_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Gagal menjalankan ffmpeg '{ffmpeg_bin}'"))?;

    let stdout = child.stdout.take().ok_or_else(|| anyhow!("Stdout gagal"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("Stderr gagal"))?;
    let out_task = tokio::spawn(drain_tail(stdout));
    let err_task = tokio::spawn(drain_tail(stderr));

    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            let _ = tokio::fs::remove_file(dest).await;
            return Err(OmnigetError::Cancelled.into());
        }
        _ = tokio::time::sleep_until(deadline) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            let _ = tokio::fs::remove_file(dest).await;
            return Err(OmnigetError::Timeout.into());
        }
        res = child.wait() => res.context("Gagal menunggu ffmpeg")?,
    };
    let _ = out_task.await;
    let err_tail = err_task.await.unwrap_or_default();

    if !status.success() {
        let _ = tokio::fs::remove_file(dest).await;
        bail!(
            "ffmpeg gagal mengunduh stream ({:?}): {}",
            status.code(),
            err_tail.lines().last().unwrap_or("tanpa detail")
        );
    }

    let meta = tokio::fs::metadata(dest).await?;
    if meta.len() == 0 {
        let _ = tokio::fs::remove_file(dest).await;
        bail!("Hasil unduhan stream kosong (0 byte)");
    }
    if meta.len() > max_bytes {
        let _ = tokio::fs::remove_file(dest).await;
        bail!(
            "Ukuran video ({:.1} MB) melebihi batas {} MB",
            meta.len() as f64 / 1_048_576.0,
            (max_bytes / 1_048_576).max(1)
        );
    }
    Ok(meta.len())
}

fn validate_hls_playlist(body: &str, base_url: &str) -> Result<()> {
    if !body.trim_start().starts_with("#EXTM3U") {
        bail!("Bukan playlist HLS yang valid");
    }
    let base = Url::parse(base_url).ok();
    for line in body.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        let uri_candidate = if line.starts_with('#') {
            extract_hls_tag_uri(line)
        } else {
            Some(line)
        };
        if let Some(raw_uri) = uri_candidate {
            let resolved = Url::parse(raw_uri)
                .ok()
                .or_else(|| base.as_ref().and_then(|b| b.join(raw_uri).ok()));
            if let Some(u) = resolved {
                if !matches!(u.scheme(), "http" | "https")
                    || u.host_str().is_none_or(ssrf::is_forbidden_literal_host)
                {
                    bail!("Playlist HLS berisi tautan terlarang");
                }
            }
        }
    }
    Ok(())
}

fn extract_hls_tag_uri(line: &str) -> Option<&str> {
    let idx = line.find("URI=\"")?;
    let rest = &line[idx + 5..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

pub fn extract_page_title(html: &str) -> Option<String> {
    for key in ["og:title", "twitter:title"] {
        if let Some(t) = extract_meta_values(html, key).into_iter().next() {
            let clean = collapse_whitespace(&t);
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let gt = html[start..].find('>')? + start + 1;
    let end = lower[gt..].find("</title>")? + gt;
    let clean = collapse_whitespace(&decode_escapes(html[gt..end].trim()));
    (!clean.is_empty()).then_some(clean)
}

pub fn extract_video_candidates(html: &str, base_url: &str) -> Vec<VideoCandidate> {
    let base = Url::parse(base_url).ok();
    let mut ranked: Vec<(u8, VideoCandidate)> = Vec::new();

    for key in [
        "og:video:secure_url",
        "og:video:url",
        "og:video",
        "twitter:player:stream",
    ] {
        for raw in extract_meta_values(html, key) {
            push_candidate(&mut ranked, base.as_ref(), &raw, true, None, 0);
        }
    }

    for (src, mime) in extract_media_tag_sources(html) {
        push_candidate(&mut ranked, base.as_ref(), &src, true, mime.as_deref(), 1);
    }

    for raw in extract_script_video_urls(html) {
        push_candidate(&mut ranked, base.as_ref(), &raw, false, None, 2);
    }

    ranked.sort_by_key(|(source_rank, c)| (c.kind, *source_rank));

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (_, cand) in ranked {
        if seen.insert(cand.url.clone()) {
            out.push(cand);
        }
    }
    out
}

fn push_candidate(
    out: &mut Vec<(u8, VideoCandidate)>,
    base: Option<&Url>,
    raw: &str,
    from_tag_or_meta: bool,
    type_hint: Option<&str>,
    source_rank: u8,
) {
    let decoded = decode_escapes(raw.trim());
    let cleaned = decoded.trim();
    if cleaned.is_empty() {
        return;
    }
    let parsed = match Url::parse(cleaned) {
        Ok(u) => u,
        Err(_) => match base.and_then(|b| b.join(cleaned).ok()) {
            Some(u) => u,
            None => return,
        },
    };
    if let Some(kind) = classify_candidate(&parsed, from_tag_or_meta, type_hint) {
        out.push((
            source_rank,
            VideoCandidate {
                url: parsed.to_string(),
                kind,
            },
        ));
    }
}

fn classify_candidate(
    url: &Url,
    from_tag_or_meta: bool,
    type_hint: Option<&str>,
) -> Option<CandidateKind> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    if ssrf::is_forbidden_literal_host(host) {
        return None;
    }

    let mime = type_hint.unwrap_or("").to_ascii_lowercase();
    if mime.starts_with("image/") || mime.starts_with("text/") {
        return None;
    }

    let ext = url_path_ext(url);
    if let Some(ref e) = ext {
        if NON_VIDEO_EXTS.contains(&e.as_str()) {
            return None;
        }
        return match e.as_str() {
            "mp4" | "webm" => Some(CandidateKind::DirectMp4Webm),
            "mov" => Some(CandidateKind::DirectMov),
            "m3u8" => Some(CandidateKind::HlsM3u8),
            _ if from_tag_or_meta => classify_by_mime(&mime).or(Some(CandidateKind::DirectOther)),
            _ => None,
        };
    }

    if !from_tag_or_meta {
        return None;
    }
    if looks_like_thumbnail_path(url.path()) {
        return None;
    }
    classify_by_mime(&mime).or(Some(CandidateKind::DirectOther))
}

fn classify_by_mime(mime: &str) -> Option<CandidateKind> {
    if mime.contains("mpegurl") {
        Some(CandidateKind::HlsM3u8)
    } else if mime.contains("mp4") || mime.contains("webm") {
        Some(CandidateKind::DirectMp4Webm)
    } else if mime.contains("quicktime") {
        Some(CandidateKind::DirectMov)
    } else {
        None
    }
}

fn looks_like_thumbnail_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/thumb/")
        || lower.contains("/thumbs/")
        || lower.contains("/thumbnail")
        || lower.contains("/poster")
}

fn url_path_ext(url: &Url) -> Option<String> {
    let seg = url.path_segments()?.rfind(|s| !s.is_empty())?;
    let (_, ext) = seg.rsplit_once('.')?;
    let clean = ext.trim().to_ascii_lowercase();
    (!clean.is_empty() && clean.len() <= 8 && clean.chars().all(|c| c.is_ascii_alphanumeric()))
        .then_some(clean)
}

fn extract_meta_values(html: &str, target_key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut offset = 0;

    while let Some(rel) = lower[offset..].find("<meta") {
        let start = offset + rel;
        let next_byte = lower.as_bytes().get(start + 5).copied();
        if !matches!(next_byte, Some(b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            offset = start + 5;
            continue;
        }
        let Some(end_rel) = html[start..].find('>') else {
            break;
        };
        let tag = &html[start..=start + end_rel];
        let prop = attr_value(tag, "property").or_else(|| attr_value(tag, "name"));
        if prop.is_some_and(|p| p.trim().eq_ignore_ascii_case(target_key)) {
            if let Some(content) = attr_value(tag, "content") {
                let val = decode_escapes(content.trim());
                if !val.is_empty() {
                    out.push(val);
                }
            }
        }
        offset = start + end_rel + 1;
    }
    out
}

fn extract_media_tag_sources(html: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();

    for needle in ["<video", "<source"] {
        let mut offset = 0;
        while let Some(rel) = lower[offset..].find(needle) {
            let start = offset + rel;
            let next_byte = lower.as_bytes().get(start + needle.len()).copied();
            if !matches!(next_byte, Some(b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>')) {
                offset = start + needle.len();
                continue;
            }
            let Some(end_rel) = html[start..].find('>') else {
                break;
            };
            let tag = &html[start..=start + end_rel];
            if let Some(src) = attr_value(tag, "src") {
                let mime = attr_value(tag, "type").map(|s| s.trim().to_string());
                out.push((src.to_string(), mime));
            }
            offset = start + end_rel + 1;
        }
    }
    out
}

fn extract_script_video_urls(html: &str) -> Vec<String> {
    let normalized = html
        .replace("\\/", "/")
        .replace("\\u002F", "/")
        .replace("\\u002f", "/")
        .replace("\\u0026", "&");
    let lower = normalized.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut offset = 0;

    while let Some(rel) = lower[offset..].find("http") {
        let start = offset + rel;
        let tail = &lower[start..];
        let scheme_len = if tail.starts_with("https://") {
            8
        } else if tail.starts_with("http://") {
            7
        } else {
            offset = start + 4;
            continue;
        };

        let end_rel = normalized[start + scheme_len..]
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\\' | ')' | '}' | ']')
            })
            .unwrap_or(normalized.len() - (start + scheme_len));
        let raw = normalized[start..start + scheme_len + end_rel].trim_end_matches(['.', ',', ';']);
        let decoded = decode_escapes(raw);

        if let Ok(parsed) = Url::parse(&decoded) {
            if matches!(
                url_path_ext(&parsed).as_deref(),
                Some("mp4" | "webm" | "mov" | "m3u8")
            ) {
                out.push(decoded);
            }
        }
        offset = start + scheme_len + end_rel.max(1);
    }
    out
}

fn attr_value<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = name.to_ascii_lowercase();
    let mut pos = 0;

    while let Some(rel) = lower[pos..].find(&needle) {
        let idx = pos + rel;
        // Require leading whitespace so `src` does not match `data-src` or `poster-src`.
        let boundary_ok = idx > 0 && bytes[idx - 1].is_ascii_whitespace();
        let after_name = idx + needle.len();
        if boundary_ok {
            let mut i = after_name;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
                    let quote = bytes[i] as char;
                    let val_start = i + 1;
                    if let Some(val_end) = tag[val_start..].find(quote) {
                        return Some(&tag[val_start..val_start + val_end]);
                    }
                }
            }
        }
        pos = after_name;
    }
    None
}

fn decode_escapes(s: &str) -> String {
    html_unescape(&s.replace("\\u002f", "/"))
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn title_from_url(raw_url: &str) -> String {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.rfind(|seg| !seg.is_empty()).map(str::to_string))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Video".to_string())
}

fn ext_from_video_meta(ctype: &str, url: &str) -> &'static str {
    if ctype.contains("webm") {
        return "webm";
    }
    if ctype.contains("quicktime") {
        return "mov";
    }
    if let Ok(u) = Url::parse(url) {
        match url_path_ext(&u).as_deref() {
            Some("webm") => return "webm",
            Some("mov") => return "mov",
            _ => {}
        }
    }
    "mp4"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_og_video_and_twitter_stream_and_title() {
        let html = r#"
        <html>
          <head>
            <title>Fallback Title</title>
            <meta property="og:title" content="Judul &amp; Contoh Video" />
            <meta property="og:image" content="https://cdn.example.com/thumb.jpg" />
            <meta property="og:video:secure_url" content="https://cdn.example.com/clip.mp4?a=1&amp;b=2" />
            <meta name="twitter:player:stream" content="https://cdn.example.com/alt.webm" />
          </head>
        </html>
        "#;

        assert_eq!(
            extract_page_title(html).as_deref(),
            Some("Judul & Contoh Video")
        );
        let cands = extract_video_candidates(html, "https://example.com/watch/1");
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].url, "https://cdn.example.com/clip.mp4?a=1&b=2");
        assert_eq!(cands[0].kind, CandidateKind::DirectMp4Webm);
        assert_eq!(cands[1].url, "https://cdn.example.com/alt.webm");
        assert_eq!(cands[1].kind, CandidateKind::DirectMp4Webm);
    }

    #[test]
    fn extracts_video_and_source_tags_ignoring_poster_and_images() {
        let html = r#"
        <html>
          <head><title>Clip Halaman</title></head>
          <body>
            <video poster="https://cdn.example.com/poster.jpg" src="/media/direct.mp4">
              <source src="https://cdn.example.com/thumb.webp" type="image/webp" />
              <source src="//cdn.example.com/stream.m3u8" type="application/x-mpegURL" />
            </video>
          </body>
        </html>
        "#;

        assert_eq!(extract_page_title(html).as_deref(), Some("Clip Halaman"));
        let cands = extract_video_candidates(html, "https://example.com/post/42");
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].url, "https://example.com/media/direct.mp4");
        assert_eq!(cands[0].kind, CandidateKind::DirectMp4Webm);
        assert_eq!(cands[1].url, "https://cdn.example.com/stream.m3u8");
        assert_eq!(cands[1].kind, CandidateKind::HlsM3u8);
    }

    #[test]
    fn extracts_escaped_m3u8_and_mp4_from_script_and_prioritizes_direct_first() {
        let html = r#"
        <script>
          window.__DATA__ = {
            "poster": "https:\/\/cdn.example.com\/cover.jpg",
            "hls": "https:\/\/cdn.example.com\/hls\/master.m3u8?token=abc\u0026exp=999",
            "mov": "https:\/\/cdn.example.com\/video\/clip.mov",
            "mp4": "https:\u002f\u002fcdn.example.com\u002fvideo\u002fmain.mp4?a=1&amp;b=2"
          };
        </script>
        "#;

        let cands = extract_video_candidates(html, "https://example.com/p/1");
        assert_eq!(cands.len(), 3);
        assert_eq!(
            cands[0].url,
            "https://cdn.example.com/video/main.mp4?a=1&b=2"
        );
        assert_eq!(cands[0].kind, CandidateKind::DirectMp4Webm);
        assert_eq!(cands[1].url, "https://cdn.example.com/video/clip.mov");
        assert_eq!(cands[1].kind, CandidateKind::DirectMov);
        assert_eq!(
            cands[2].url,
            "https://cdn.example.com/hls/master.m3u8?token=abc&exp=999"
        );
        assert_eq!(cands[2].kind, CandidateKind::HlsM3u8);
    }

    #[test]
    fn rejects_private_and_local_ssrf_candidates() {
        let html = r#"
        <meta property="og:video" content="http://127.0.0.1/secret.mp4" />
        <meta property="og:video:url" content="http://169.254.169.254/latest/meta-data/v.mp4" />
        <video src="http://localhost:8080/internal.mp4"></video>
        <source src="http://10.0.0.5/lan.webm" />
        <source src="http://[::1]/loopback.m3u8" />
        <script>
          var bad = "http:\/\/192.168.1.10\/cam.m3u8";
          var good = "https:\/\/cdn.example.com\/public.mp4";
        </script>
        "#;

        let cands = extract_video_candidates(html, "https://example.com/view");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].url, "https://cdn.example.com/public.mp4");
    }

    #[tokio::test]
    async fn probe_and_download_reject_private_urls() {
        let cancel = CancellationToken::new();
        for bad in [
            "http://127.0.0.1/page",
            "http://localhost/page",
            "http://10.0.0.1/page",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/page",
        ] {
            assert!(
                probe_page(bad, &cancel).await.is_err(),
                "SSRF URL harus ditolak: {bad}"
            );
        }
    }

    #[test]
    fn hls_playlist_validation_blocks_private_and_file_uris() {
        let ok =
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:6.0,\nseg01.ts\nhttps://cdn.example.com/seg02.ts\n";
        assert!(validate_hls_playlist(ok, "https://cdn.example.com/master.m3u8").is_ok());

        let bad_local = "#EXTM3U\n#EXTINF:6.0,\nhttp://127.0.0.1:8080/secret.ts\n";
        assert!(validate_hls_playlist(bad_local, "https://cdn.example.com/master.m3u8").is_err());

        let bad_file = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"file:///etc/passwd\"\nseg01.ts\n";
        assert!(validate_hls_playlist(bad_file, "https://cdn.example.com/master.m3u8").is_err());

        assert!(
            validate_hls_playlist("<html>not m3u8</html>", "https://cdn.example.com/a.m3u8")
                .is_err()
        );
    }

    #[test]
    fn deduplicates_candidates_and_skips_data_src_collision() {
        let html = r#"
        <meta property="og:video" content="https://cdn.example.com/v.mp4" />
        <video data-src="https://cdn.example.com/wrong.mp4" src="https://cdn.example.com/v.mp4"></video>
        <source src="https://cdn.example.com/thumb/poster" />
        "#;
        let cands = extract_video_candidates(html, "https://example.com/");
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].url, "https://cdn.example.com/v.mp4");
        assert_eq!(cands[1].url, "https://cdn.example.com/wrong.mp4");
    }
}
