use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use futures_util::StreamExt;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, USER_AGENT};
use reqwest::Client;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;

use crate::omniget::{self, CancellationToken, DownloadProgress, OmnigetError};
use crate::tiiezhu::{extract_attr, extract_meta_content, html_unescape};

const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const MAX_SLIDE_PHOTOS: usize = 10;
const TELEGRAM_PHOTO_MAX_BYTES: u64 = 10 * 1024 * 1024;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HTTP_META_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct MediaFireInfo {
    pub quick_key: String,
    pub filename: String,
    pub size_bytes: Option<u64>,
    pub size_text: String,
    pub file_type: String,
    pub direct_url: String,
}

#[derive(Debug, Clone)]
pub struct MusicTrackInfo {
    pub platform: &'static str,
    pub title: String,
    pub artist: String,
}

#[derive(Debug, Clone)]
pub struct PhotoBatch {
    pub title: String,
    pub files: Vec<PathBuf>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct CapCutResult {
    pub title: String,
    pub file_path: PathBuf,
    pub size: u64,
    /// v44: hasil API `/v1/download/capcut` adalah video PREVIEW template
    /// (bukan proyek yang bisa diedit) — tampilkan penandanya di caption.
    /// Jalur lokal selalu false.
    pub preview_only: bool,
}

pub fn build_http_client() -> Result<Client> {
    Client::builder()
        .user_agent(BROWSER_UA)
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .redirect(crate::ssrf::redirect_policy())
        .build()
        .context("Gagal menginisialisasi HTTP client")
}

/// Extracts and downloads photo(s) from direct image URLs, Pinterest, TikTok photo slides,
/// Instagram posts, or generic OpenGraph image pages.
#[allow(clippy::too_many_arguments)]
pub async fn download_photos(
    client: &Client,
    omniget_bin: &str,
    ytdlp_bin: &str,
    ffmpeg_bin: &str,
    raw_url: &str,
    out_dir: &Path,
    max_file_bytes: u64,
    cancel: &CancellationToken,
) -> Result<PhotoBatch> {
    let url = crate::ssrf::validate_public_url(raw_url).await?;
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder foto")?;

    let per_photo_cap = max_file_bytes.min(TELEGRAM_PHOTO_MAX_BYTES);
    let deadline = Instant::now() + Duration::from_secs(120);

    // First, try direct HTTP fetch to inspect Content-Type or HTML.
    let resp = fetch_with_cancel(
        client
            .get(&url)
            .header(USER_AGENT, BROWSER_UA)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,image/*;q=0.9,*/*;q=0.8",
            )
            .timeout(HTTP_META_TIMEOUT),
        cancel,
        deadline,
    )
    .await;

    let mut image_urls: Vec<String> = Vec::new();
    let mut title = String::from("Foto");
    let mut referer: Option<String> = None;

    if let Ok(resp) = resp {
        let final_url = resp.url().to_string();
        let host = extract_host_lower(&final_url);
        let ctype = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ctype.starts_with("image/") {
            // Direct image link — stream straight to disk.
            let ext = ext_from_content_type(&ctype, &final_url);
            let raw_path = out_dir.join(format!("photo_01.{ext}"));
            let mut file = tokio::fs::File::create(&raw_path).await?;
            let mut written = 0u64;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = next_chunk_or_abort(&mut stream, cancel, deadline).await? {
                written = written.saturating_add(chunk.len() as u64);
                if written > max_file_bytes {
                    bail!(
                        "Ukuran gambar melebihi batas {} MB",
                        max_file_bytes / 1_048_576
                    );
                }
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            drop(file);
            let ready = normalize_photo_for_telegram(ffmpeg_bin, &raw_path, cancel).await?;
            return Ok(PhotoBatch {
                title: "Gambar".into(),
                files: vec![ready],
                truncated: false,
            });
        }

        if resp.status().is_success() {
            let html = read_text_with_cancel(resp, cancel, deadline, 4 * 1024 * 1024).await?;
            referer = Some(final_url.clone());
            if let Some(t) =
                extract_meta_content(&html, "og:title").or_else(|| extract_html_title(&html))
            {
                if !t.is_empty() {
                    title = t;
                }
            }

            if host.contains("tiktok.com") {
                image_urls = extract_tiktok_slide_images(&html);
            } else if host.contains("pinterest.") || host.contains("pin.it") {
                image_urls = extract_pinterest_images(&html);
            } else if host.contains("instagram.com") {
                image_urls = extract_instagram_images(&html);
                if image_urls.is_empty() {
                    if let Some(sc) = extract_instagram_shortcode(&final_url) {
                        let embed_url =
                            format!("https://www.instagram.com/p/{sc}/embed/captioned/");
                        if let Ok(er) = fetch_with_cancel(
                            client
                                .get(&embed_url)
                                .header(USER_AGENT, BROWSER_UA)
                                .timeout(HTTP_META_TIMEOUT),
                            cancel,
                            deadline,
                        )
                        .await
                        {
                            if er.status().is_success() {
                                if let Ok(ehtml) =
                                    read_text_with_cancel(er, cancel, deadline, 2 * 1024 * 1024)
                                        .await
                                {
                                    image_urls = extract_instagram_images(&ehtml);
                                }
                            }
                        }
                    }
                }
            }

            if image_urls.is_empty() {
                if let Some(og) = extract_meta_content(&html, "og:image")
                    .or_else(|| extract_meta_content(&html, "twitter:image"))
                {
                    if omniget::validate_url(&og).is_ok() {
                        image_urls.push(og);
                    }
                }
            }
        }
    }

    // Download discovered image URLs (up to MAX_SLIDE_PHOTOS).
    let truncated = image_urls.len() > MAX_SLIDE_PHOTOS;
    let mut files = Vec::new();
    for (idx, img_url) in image_urls.iter().take(MAX_SLIDE_PHOTOS).enumerate() {
        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }
        let path = out_dir.join(format!("slide_{:02}.img", idx + 1));
        if let Ok(saved) = download_single_photo(
            client,
            ffmpeg_bin,
            img_url,
            referer.as_deref(),
            &path,
            per_photo_cap,
            cancel,
            deadline,
        )
        .await
        {
            files.push(saved);
        }
    }

    // Fallback 1: try `omniget` download in case native extractor (e.g. Instagram/Pinterest in panel) fetches an image.
    if files.is_empty() && !cancel.is_cancelled() {
        let og_dir = out_dir.join("omniget_fb");
        if let Ok(res) = omniget::run_download(
            omniget_bin,
            &url,
            None,
            false,
            &og_dir,
            90,
            |_| async {},
            cancel.clone(),
        )
        .await
        {
            let ext = res
                .file_path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(
                ext.as_deref(),
                Some("jpg" | "jpeg" | "png" | "webp" | "avif")
            ) {
                if let Ok(ready) =
                    normalize_photo_for_telegram(ffmpeg_bin, &res.file_path, cancel).await
                {
                    files.push(ready);
                }
            }
        }
    }

    // Fallback 2: try `yt-dlp --write-thumbnail --convert-thumbnails jpg`.
    if files.is_empty() && !cancel.is_cancelled() {
        let yt_dir = out_dir.join("yt_fb");
        if let Ok(p) =
            omniget::run_thumbnail(ytdlp_bin, ffmpeg_bin, &url, &yt_dir, cancel.clone()).await
        {
            if let Ok(ready) = normalize_photo_for_telegram(ffmpeg_bin, &p, cancel).await {
                files.push(ready);
            }
        }
    }

    if files.is_empty() {
        bail!("Tidak ditemukan foto/gambar yang dapat diunduh dari link tersebut. Pastikan postingan bersifat publik.");
    }

    Ok(PhotoBatch {
        title,
        files,
        truncated,
    })
}

/// Downloads a CapCut template video (no watermark) or extracts its audio as MP3.
#[allow(clippy::too_many_arguments)]
pub async fn download_capcut<F, Fut>(
    client: &Client,
    ytdlp_bin: &str,
    ffmpeg_bin: &str,
    raw_url: &str,
    audio_only: bool,
    out_dir: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    cancel: &CancellationToken,
    mut on_progress: F,
) -> Result<CapCutResult>
where
    F: FnMut(DownloadProgress) -> Fut,
    Fut: Future<Output = ()>,
{
    let url = crate::ssrf::validate_public_url(raw_url).await?;
    let host = extract_host_lower(&url);
    if !(host == "capcut.com" || host.ends_with(".capcut.com")) {
        bail!("URL harus berasal dari capcut.com (contoh: https://www.capcut.com/t/... atau /template-detail/...)");
    }
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder CapCut")?;

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut title = String::from("CapCut Video");
    let video_path = out_dir.join("capcut.mp4");
    let mut downloaded_ok = false;

    // Strategy 1: direct HTML parse (follows capcut.com/t/... -> template-detail/...).
    if let Ok(resp) = fetch_with_cancel(
        client
            .get(&url)
            .header(USER_AGENT, BROWSER_UA)
            .timeout(HTTP_META_TIMEOUT),
        cancel,
        deadline,
    )
    .await
    {
        if resp.status().is_success() {
            let final_url = resp.url().to_string();
            if let Ok(html) = read_text_with_cancel(resp, cancel, deadline, 3 * 1024 * 1024).await {
                if let Some(t) =
                    extract_meta_content(&html, "og:title").or_else(|| extract_html_title(&html))
                {
                    if !t.is_empty() {
                        title = t;
                    }
                }
                if let Some(vurl) = extract_capcut_video_url(&html) {
                    let cap = if audio_only {
                        max_bytes.saturating_mul(3)
                    } else {
                        max_bytes
                    };
                    match stream_download_file(
                        client,
                        &vurl,
                        Some(&final_url),
                        &video_path,
                        cap,
                        timeout_secs,
                        false,
                        cancel,
                        &mut on_progress,
                    )
                    .await
                    {
                        Ok(_) => downloaded_ok = true,
                        Err(e) if e.downcast_ref::<OmnigetError>().is_some() => return Err(e),
                        Err(e) if !audio_only && e.to_string().contains("melebihi batas") => {
                            return Err(e);
                        }
                        Err(e) => {
                            tracing::warn!(error = %crate::errsafe::safe_err(&e), "Unduh langsung CapCut gagal, coba fallback yt-dlp");
                        }
                    }
                }
            }
        }
    }

    // Strategy 2: yt-dlp fallback (verified working on CapCut HTML5MediaEmbed).
    let actual_video = if downloaded_ok {
        video_path
    } else {
        omniget::run_ytdlp_capcut(ytdlp_bin, ffmpeg_bin, &url, out_dir, timeout_secs, cancel)
            .await?
    };

    if audio_only {
        let mp3_path = out_dir.join("capcut_audio.mp3");
        omniget::extract_audio_mp3(ffmpeg_bin, &actual_video, &mp3_path, timeout_secs, cancel)
            .await?;
        let meta = tokio::fs::metadata(&mp3_path).await?;
        return Ok(CapCutResult {
            title,
            file_path: mp3_path,
            size: meta.len(),
            preview_only: false,
        });
    }

    let meta = tokio::fs::metadata(&actual_video).await?;
    Ok(CapCutResult {
        title,
        file_path: actual_video,
        size: meta.len(),
        preview_only: false,
    })
}

/// Fetches MediaFire file metadata (filename, size, type) and direct download URL.
pub async fn fetch_mediafire_info(
    client: &Client,
    raw_url: &str,
    cancel: &CancellationToken,
) -> Result<MediaFireInfo> {
    let url = crate::ssrf::validate_public_url(raw_url).await?;
    let host = extract_host_lower(&url);
    if !(host == "mediafire.com" || host.ends_with(".mediafire.com")) {
        bail!("URL harus berasal dari mediafire.com (contoh: https://www.mediafire.com/file/.../file)");
    }
    let quick_key = extract_mediafire_quick_key(&url)
        .ok_or_else(|| anyhow!("Tidak dapat membaca ID file MediaFire dari link ini."))?;

    let deadline = Instant::now() + Duration::from_secs(60);

    // 1. Fetch MediaFire HTML page (required to get direct download URL from #downloadButton).
    let resp = fetch_with_cancel(
        client
            .get(&url)
            .header(USER_AGENT, BROWSER_UA)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .timeout(HTTP_META_TIMEOUT),
        cancel,
        deadline,
    )
    .await
    .context("Gagal mengakses halaman MediaFire")?;

    if !resp.status().is_success() {
        bail!("MediaFire mengembalikan status HTTP {}", resp.status());
    }
    let html = read_text_with_cancel(resp, cancel, deadline, 3 * 1024 * 1024).await?;

    if html.contains("Invalid or Deleted File")
        || html.contains("The key you provided for file access was invalid")
    {
        bail!("File MediaFire tidak ditemukan atau sudah dihapus.");
    }
    if html.contains("cf-browser-verification") || html.contains("Just a moment...") {
        bail!("MediaFire memunculkan proteksi anti-bot (Cloudflare) untuk link ini.");
    }

    let direct_url = extract_mediafire_direct_url(&html).ok_or_else(|| {
        anyhow!("Link unduhan langsung MediaFire tidak ditemukan (mungkin butuh CAPTCHA atau file privat).")
    })?;

    let mut filename = extract_mediafire_filename(&html).unwrap_or_default();
    let mut size_bytes: Option<u64> = None;
    let mut file_type = String::new();

    // 2. Enrich metadata via MediaFire public 1.5 API (filename, exact byte size, mimetype/filetype).
    let api_url = format!(
        "https://www.mediafire.com/api/1.5/file/get_info.php?quick_key={quick_key}&response_format=json"
    );
    if let Ok(api_resp) = fetch_with_cancel(
        client
            .get(&api_url)
            .header(USER_AGENT, BROWSER_UA)
            .timeout(HTTP_META_TIMEOUT),
        cancel,
        deadline,
    )
    .await
    {
        if api_resp.status().is_success() {
            if let Ok(v) = api_resp.json::<Value>().await {
                if let Some(fi) = v.pointer("/response/file_info") {
                    if let Some(n) = fi.get("filename").and_then(Value::as_str) {
                        if !n.trim().is_empty() {
                            filename = n.trim().to_string();
                        }
                    }
                    if let Some(sz) = fi
                        .get("size")
                        .and_then(|s| s.as_u64().or_else(|| s.as_str()?.parse().ok()))
                    {
                        size_bytes = Some(sz);
                    }
                    let mime = fi.get("mimetype").and_then(Value::as_str).unwrap_or("");
                    let ftype = fi.get("filetype").and_then(Value::as_str).unwrap_or("");
                    if !mime.is_empty() {
                        file_type = mime.to_string();
                    } else if !ftype.is_empty() {
                        file_type = ftype.to_string();
                    }
                }
            }
        }
    }

    if filename.is_empty() {
        filename = direct_url
            .rsplit('/')
            .next()
            .and_then(|s| s.split('?').next())
            .filter(|s| !s.is_empty())
            .unwrap_or("mediafire_file")
            .to_string();
    }
    if file_type.is_empty() {
        file_type = Path::new(&filename)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_uppercase())
            .unwrap_or_else(|| "Tidak diketahui".into());
    }
    let size_text = size_bytes
        .map(crate::fmt_bytes)
        .unwrap_or_else(|| "Tidak diketahui".into());

    Ok(MediaFireInfo {
        quick_key,
        filename,
        size_bytes,
        size_text,
        file_type,
        direct_url,
    })
}

/// Downloads a MediaFire file from a resolved `MediaFireInfo`.
#[allow(clippy::too_many_arguments)]
pub async fn download_mediafire<F, Fut>(
    client: &Client,
    info: &MediaFireInfo,
    out_dir: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    cancel: &CancellationToken,
    mut on_progress: F,
) -> Result<(PathBuf, u64)>
where
    F: FnMut(DownloadProgress) -> Fut,
    Fut: Future<Output = ()>,
{
    if let Some(sz) = info.size_bytes {
        if sz > max_bytes {
            bail!(
                "Ukuran file {:.1} MB melebihi batas {} MB Telegram Bot API.",
                sz as f64 / 1_048_576.0,
                max_bytes / 1_048_576
            );
        }
    }
    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder MediaFire")?;
    let safe_name = sanitize_filename(&info.filename);
    let dest = out_dir.join(safe_name);
    let size = stream_download_file(
        client,
        &info.direct_url,
        Some("https://www.mediafire.com/"),
        &dest,
        max_bytes,
        timeout_secs,
        true,
        cancel,
        &mut on_progress,
    )
    .await?;
    Ok((dest, size))
}

/// Resolves Spotify track metadata (title + artist) without API keys via embed JSON / oEmbed.
pub async fn resolve_spotify_track(
    client: &Client,
    raw_url: &str,
    cancel: &CancellationToken,
) -> Result<MusicTrackInfo> {
    let url = crate::ssrf::validate_public_url(raw_url).await?;
    let host = extract_host_lower(&url);
    if !(host == "open.spotify.com"
        || host == "spotify.link"
        || host == "spotify.app.link"
        || host.ends_with(".spotify.com"))
    {
        bail!("URL harus berasal dari Spotify (contoh: https://open.spotify.com/track/...)");
    }

    let deadline = Instant::now() + Duration::from_secs(45);
    // Resolve short links (spotify.link) if needed.
    let resolved_url = if host == "spotify.link" || host == "spotify.app.link" {
        let resp = fetch_with_cancel(
            client
                .get(&url)
                .header(USER_AGENT, BROWSER_UA)
                .timeout(HTTP_META_TIMEOUT),
            cancel,
            deadline,
        )
        .await
        .context("Gagal membuka tautan pendek Spotify")?;
        resp.url().to_string()
    } else {
        url.clone()
    };

    let track_id = extract_spotify_track_id(&resolved_url).ok_or_else(|| {
        anyhow!("Hanya link lagu tunggal Spotify (`open.spotify.com/track/...`) yang didukung (bukan playlist/album).")
    })?;

    // Primary: embed page __NEXT_DATA__ contains exact track title + artist list.
    let embed_url = format!("https://open.spotify.com/embed/track/{track_id}");
    if let Ok(resp) = fetch_with_cancel(
        client
            .get(&embed_url)
            .header(USER_AGENT, BROWSER_UA)
            .timeout(HTTP_META_TIMEOUT),
        cancel,
        deadline,
    )
    .await
    {
        if resp.status().is_success() {
            if let Ok(html) = read_text_with_cancel(resp, cancel, deadline, 2 * 1024 * 1024).await {
                if let Some((title, artist)) = parse_spotify_embed_next_data(&html) {
                    return Ok(MusicTrackInfo {
                        platform: "Spotify",
                        title,
                        artist,
                    });
                }
            }
        }
    }

    // Fallback: Spotify oEmbed endpoint.
    let oembed_url =
        format!("https://open.spotify.com/oembed?url=https://open.spotify.com/track/{track_id}");
    let resp = fetch_with_cancel(
        client.get(&oembed_url).timeout(HTTP_META_TIMEOUT),
        cancel,
        deadline,
    )
    .await
    .context("Gagal mengambil metadata Spotify")?;
    if !resp.status().is_success() {
        bail!("Gagal mengambil info lagu Spotify (HTTP {})", resp.status());
    }
    let v: Value = resp.json().await.context("Metadata Spotify tidak valid")?;
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Judul lagu Spotify tidak ditemukan"))?
        .to_string();

    Ok(MusicTrackInfo {
        platform: "Spotify",
        title,
        artist: String::new(),
    })
}

/// Resolves Apple Music song metadata via official iTunes Lookup API (fallback HTML title).
pub async fn resolve_apple_music_track(
    client: &Client,
    raw_url: &str,
    cancel: &CancellationToken,
) -> Result<MusicTrackInfo> {
    let url = crate::ssrf::validate_public_url(raw_url).await?;
    let host = extract_host_lower(&url);
    if !(host == "music.apple.com" || host.ends_with(".music.apple.com")) {
        bail!("URL harus berasal dari music.apple.com (contoh: https://music.apple.com/.../album/...?i=...)");
    }

    let deadline = Instant::now() + Duration::from_secs(45);
    let track_id = extract_apple_music_track_id(&url).ok_or_else(|| {
        anyhow!("Link ini bukan lagu tunggal Apple Music. Pastikan link menyertakan `?i=<id>` atau `/song/.../<id>`.")
    })?;

    let lookup_url = format!("https://itunes.apple.com/lookup?id={track_id}");
    if let Ok(resp) = fetch_with_cancel(
        client
            .get(&lookup_url)
            .header(USER_AGENT, BROWSER_UA)
            .timeout(HTTP_META_TIMEOUT),
        cancel,
        deadline,
    )
    .await
    {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some((title, artist)) = parse_itunes_lookup(&v)? {
                    return Ok(MusicTrackInfo {
                        platform: "Apple Music",
                        title,
                        artist,
                    });
                }
            }
        }
    }

    // Fallback: parse Apple Music HTML page <title>.
    let resp = fetch_with_cancel(
        client
            .get(&url)
            .header(USER_AGENT, BROWSER_UA)
            .timeout(HTTP_META_TIMEOUT),
        cancel,
        deadline,
    )
    .await
    .context("Gagal mengambil halaman Apple Music")?;
    let html = read_text_with_cancel(resp, cancel, deadline, 2 * 1024 * 1024).await?;
    let raw_title = extract_meta_content(&html, "og:title")
        .or_else(|| extract_html_title(&html))
        .ok_or_else(|| anyhow!("Judul lagu Apple Music tidak ditemukan"))?;
    let cleaned = raw_title
        .trim_start_matches('\u{200e}')
        .trim_end_matches("- Apple\u{00a0}Music")
        .trim_end_matches("- Apple Music")
        .trim()
        .to_string();

    Ok(MusicTrackInfo {
        platform: "Apple Music",
        title: cleaned,
        artist: String::new(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn stream_download_file<F, Fut>(
    client: &Client,
    url: &str,
    referer: Option<&str>,
    dest: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    reject_html: bool,
    cancel: &CancellationToken,
    on_progress: &mut F,
) -> Result<u64>
where
    F: FnMut(DownloadProgress) -> Fut,
    Fut: Future<Output = ()>,
{
    let clean_url = crate::ssrf::validate_public_url(url).await?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut req = client.get(&clean_url).header(USER_AGENT, BROWSER_UA);
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    let resp = fetch_with_cancel(req, cancel, deadline)
        .await
        .context("Gagal terhubung ke server unduhan")?;
    if !resp.status().is_success() {
        bail!("Server mengembalikan status HTTP {}", resp.status());
    }
    if reject_html {
        let ctype = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ctype.contains("text/html") {
            bail!("Server mengembalikan halaman HTML, bukan file (kemungkinan link kedaluwarsa atau proteksi anti-bot).");
        }
    }
    let total = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| resp.content_length());
    if let Some(len) = total {
        if len > max_bytes {
            bail!(
                "Ukuran file {:.1} MB melebihi batas {} MB Telegram Bot API.",
                len as f64 / 1_048_576.0,
                max_bytes / 1_048_576
            );
        }
    }

    let mut file = tokio::fs::File::create(dest)
        .await
        .context("Gagal membuat file tujuan")?;
    let mut downloaded = 0u64;
    let started = Instant::now();
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = next_chunk_or_abort(&mut stream, cancel, deadline).await? {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > max_bytes {
            drop(file);
            let _ = tokio::fs::remove_file(dest).await;
            bail!(
                "Ukuran file melebihi batas {} MB Telegram Bot API.",
                max_bytes / 1_048_576
            );
        }
        file.write_all(&chunk).await?;
        let elapsed = started.elapsed().as_secs_f64();
        let speed = (elapsed > 0.2).then(|| downloaded as f64 / elapsed);
        let percent = total
            .filter(|&t| t > 0)
            .map_or(0.0, |t| (downloaded as f64 / t as f64) * 100.0);
        let eta = match (total, speed) {
            (Some(t), Some(s)) if t > downloaded && s > 1.0 => {
                Some(((t - downloaded) as f64 / s) as u64)
            }
            _ => None,
        };
        on_progress(DownloadProgress {
            percent,
            downloaded_bytes: Some(downloaded),
            total_bytes: total,
            speed_bps: speed,
            eta_seconds: eta,
        })
        .await;
    }
    file.flush().await?;
    if downloaded == 0 {
        let _ = tokio::fs::remove_file(dest).await;
        bail!("File yang diunduh kosong (0 byte)");
    }
    Ok(downloaded)
}

#[allow(clippy::too_many_arguments)]
async fn download_single_photo(
    client: &Client,
    ffmpeg_bin: &str,
    img_url: &str,
    referer: Option<&str>,
    dest: &Path,
    max_bytes: u64,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<PathBuf> {
    let clean_url = crate::ssrf::validate_public_url(img_url).await?;
    let mut req = client
        .get(&clean_url)
        .header(USER_AGENT, BROWSER_UA)
        .header(
            "Accept",
            "image/jpeg,image/png,image/webp,image/*,*/*;q=0.8",
        );
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    let resp = fetch_with_cancel(req, cancel, deadline).await?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    let ctype = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ctype.is_empty() && !ctype.starts_with("image/") && !ctype.contains("octet-stream") {
        bail!("Bukan gambar ({ctype})");
    }
    let ext = ext_from_content_type(&ctype, img_url);
    let actual_dest = dest.with_extension(ext);
    let mut file = tokio::fs::File::create(&actual_dest).await?;
    let mut written = 0u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = next_chunk_or_abort(&mut stream, cancel, deadline).await? {
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            drop(file);
            let _ = tokio::fs::remove_file(&actual_dest).await;
            bail!("Foto melebihi batas ukuran Telegram (10 MB)");
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    if written == 0 {
        let _ = tokio::fs::remove_file(&actual_dest).await;
        bail!("File gambar kosong");
    }
    normalize_photo_for_telegram(ffmpeg_bin, &actual_dest, cancel).await
}

async fn normalize_photo_for_telegram(
    ffmpeg_bin: &str,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if matches!(ext.as_deref(), Some("jpg" | "jpeg" | "png")) {
        // Double-check magic bytes to make sure it's not WebP mislabeled as .jpg.
        if let Ok(head) = read_magic(path).await {
            let is_jpg = head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF;
            let is_png = head.len() >= 4 && &head[..4] == b"\x89PNG";
            if is_jpg || is_png {
                return Ok(path.to_path_buf());
            }
        }
    }
    let jpg_path = path.with_extension("converted.jpg");
    omniget::convert_image_to_jpg(ffmpeg_bin, path, &jpg_path, cancel).await?;
    let _ = tokio::fs::remove_file(path).await;
    Ok(jpg_path)
}

async fn read_magic(path: &Path) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; 12];
    let n = f.read(&mut buf).await?;
    buf.truncate(n);
    Ok(buf)
}

async fn fetch_with_cancel(
    req: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<reqwest::Response> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(OmnigetError::Cancelled.into()),
        _ = tokio::time::sleep_until(deadline) => Err(OmnigetError::Timeout.into()),
        res = req.send() => res.map_err(Into::into),
    }
}

async fn next_chunk_or_abort<S, B>(
    stream: &mut S,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Option<B>>
where
    S: futures_util::Stream<Item = std::result::Result<B, reqwest::Error>> + Unpin,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(OmnigetError::Cancelled.into()),
        _ = tokio::time::sleep_until(deadline) => Err(OmnigetError::Timeout.into()),
        item = stream.next() => match item {
            Some(Ok(b)) => Ok(Some(b)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }
}

async fn read_text_with_cancel(
    resp: reqwest::Response,
    cancel: &CancellationToken,
    deadline: Instant,
    max_bytes: usize,
) -> Result<String> {
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = next_chunk_or_abort(&mut stream, cancel, deadline).await? {
        if buf.len() + chunk.len() > max_bytes {
            let take = max_bytes.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..take]);
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

// ---------- HTML & Platform Parsers ----------

fn extract_host_lower(url: &str) -> String {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .or_else(|| {
            let l = url.trim().to_ascii_lowercase();
            if l.starts_with("https://") {
                Some(&url.trim()[8..])
            } else if l.starts_with("http://") {
                Some(&url.trim()[7..])
            } else {
                None
            }
        })
        .unwrap_or("");
    let auth = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let host = auth.split(':').next().unwrap_or(auth);
    host.to_ascii_lowercase()
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let gt = html[start..].find('>')? + start + 1;
    let end = lower[gt..].find("</title>")? + gt;
    let t = html_unescape(html[gt..end].trim());
    (!t.is_empty()).then_some(t)
}

fn extract_capcut_video_url(html: &str) -> Option<String> {
    for key in ["og:video:secure_url", "og:video:url", "og:video"] {
        if let Some(u) = extract_meta_content(html, key) {
            if omniget::validate_url(&u).is_ok() {
                return Some(u);
            }
        }
    }
    // Fallback: <video ... src="...">
    let lower = html.to_ascii_lowercase();
    if let Some(vpos) = lower.find("<video") {
        if let Some(vend) = html[vpos..].find('>') {
            let tag = &html[vpos..=vpos + vend];
            if let Some(src) = extract_attr(tag, "src") {
                let u = html_unescape(src.trim());
                if omniget::validate_url(&u).is_ok() {
                    return Some(u);
                }
            }
        }
    }
    None
}

fn extract_pinterest_images(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    // 1. Prefer og:image upgraded to /originals/, keeping og:image as backup.
    if let Some(og) = extract_meta_content(html, "og:image") {
        if let Some(orig) = upgrade_pinimg_original(&og) {
            if orig != og {
                // Check if exact /originals/ URL appears in HTML; prefer it!
                if html.contains(&orig) {
                    out.push(orig);
                } else {
                    out.push(orig);
                    out.push(og);
                }
            } else {
                out.push(og);
            }
        } else if omniget::validate_url(&og).is_ok() {
            out.push(og);
        }
    }
    // Keep only the best candidate for a single pin (deduplicated).
    out.truncate(1);
    out
}

fn upgrade_pinimg_original(url: &str) -> Option<String> {
    if !url.contains("i.pinimg.com/") {
        return None;
    }
    for seg in ["/236x/", "/474x/", "/564x/", "/736x/", "/1200x/"] {
        if url.contains(seg) {
            return Some(url.replacen(seg, "/originals/", 1));
        }
    }
    Some(url.to_string())
}

fn extract_tiktok_slide_images(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let marker = "__UNIVERSAL_DATA_FOR_REHYDRATION__";
    let Some(pos) = html.find(marker) else {
        return out;
    };
    let after = &html[pos..];
    let Some(gt) = after.find('>') else {
        return out;
    };
    let json_start = &after[gt + 1..];
    let Some(end) = json_start.find("</script>") else {
        return out;
    };
    let Ok(root) = serde_json::from_str::<Value>(json_start[..end].trim()) else {
        return out;
    };
    collect_tiktok_image_post(&root, &mut out);
    dedup_preserve_order(out)
}

fn collect_tiktok_image_post(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            if let Some(ip) = map.get("imagePost") {
                if let Some(images) = ip.get("images").and_then(Value::as_array) {
                    for item in images {
                        if let Some(list) =
                            item.pointer("/imageURL/urlList").and_then(Value::as_array)
                        {
                            // Prefer JPEG/non-heic URL if available.
                            let chosen = list
                                .iter()
                                .filter_map(Value::as_str)
                                .find(|u| u.contains(".jpeg") || u.contains(".jpg"))
                                .or_else(|| list.iter().filter_map(Value::as_str).next());
                            if let Some(u) = chosen {
                                if omniget::validate_url(u).is_ok() {
                                    out.push(u.to_string());
                                }
                            }
                        }
                    }
                }
            }
            for val in map.values() {
                collect_tiktok_image_post(val, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_tiktok_image_post(item, out);
            }
        }
        _ => {}
    }
}

fn extract_instagram_shortcode(url: &str) -> Option<String> {
    for prefix in ["/p/", "/reel/", "/tv/"] {
        if let Some(idx) = url.find(prefix) {
            let rest = &url[idx + prefix.len()..];
            let code = rest.split(['/', '?', '#']).next()?;
            if !code.is_empty()
                && code
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Some(code.to_string());
            }
        }
    }
    None
}

fn extract_instagram_images(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    // Look for "display_url":"https://..." in embedded JSON.
    let mut rest = html;
    while let Some(idx) = rest.find("\"display_url\":\"") {
        let after = &rest[idx + "\"display_url\":\"".len()..];
        let Some(end) = after.find('"') else {
            break;
        };
        let u = html_unescape(&after[..end]);
        if omniget::validate_url(&u).is_ok() {
            out.push(u);
        }
        rest = &after[end + 1..];
        if out.len() >= MAX_SLIDE_PHOTOS {
            break;
        }
    }
    if out.is_empty() {
        if let Some(og) = extract_meta_content(html, "og:image") {
            if omniget::validate_url(&og).is_ok() {
                out.push(og);
            }
        }
    }
    dedup_preserve_order(out)
}

fn extract_mediafire_quick_key(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let path_and_query = rest.split_once('/')?.1;
    let (path, query) = path_and_query
        .split_once('?')
        .map_or((path_and_query, ""), |(p, q)| (p, q));
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if let Some(first) = segs.first().copied() {
        if matches!(first, "file" | "file_premium" | "download" | "view") {
            if let Some(key) = segs.get(1).copied() {
                if is_valid_mf_key(key) {
                    return Some(key.to_string());
                }
            }
        }
    }
    let q_first = query.split('&').next().unwrap_or("");
    if is_valid_mf_key(q_first) {
        return Some(q_first.to_string());
    }
    None
}

fn is_valid_mf_key(s: &str) -> bool {
    (10..=20).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric())
}

fn extract_mediafire_direct_url(html: &str) -> Option<String> {
    // Locate <a ... id="downloadButton" ...> (attribute order may vary).
    let mut rest = html;
    while let Some(pos) = rest.to_ascii_lowercase().find("<a ") {
        let after = &rest[pos..];
        let Some(end) = after.find('>') else {
            break;
        };
        let tag = &after[..=end];
        if tag.contains("id=\"downloadButton\"") || tag.contains("id='downloadButton'") {
            if let Some(scrambled) = extract_attr(tag, "data-scrambled-url") {
                if let Ok(bytes) =
                    base64::engine::general_purpose::STANDARD.decode(scrambled.trim())
                {
                    if let Ok(decoded) = String::from_utf8(bytes) {
                        if omniget::validate_url(&decoded).is_ok() {
                            return Some(decoded);
                        }
                    }
                }
            }
            if let Some(href) = extract_attr(tag, "href") {
                let decoded = html_unescape(href.trim());
                if omniget::validate_url(&decoded).is_ok() && decoded.contains("mediafire.com") {
                    return Some(decoded);
                }
            }
        }
        rest = &after[end + 1..];
    }
    None
}

fn extract_mediafire_filename(html: &str) -> Option<String> {
    if let Some(og) = extract_meta_content(html, "og:title") {
        let trimmed = og.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("mediafire") {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn extract_spotify_track_id(url: &str) -> Option<String> {
    let idx = url.find("/track/")?;
    let rest = &url[idx + "/track/".len()..];
    let id = rest.split(['/', '?', '#']).next()?;
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()) {
        Some(id.to_string())
    } else {
        None
    }
}

fn parse_spotify_embed_next_data(html: &str) -> Option<(String, String)> {
    let marker = "id=\"__NEXT_DATA__\"";
    let pos = html.find(marker)?;
    let after = &html[pos..];
    let gt = after.find('>')?;
    let json_str = &after[gt + 1..];
    let end = json_str.find("</script>")?;
    let v: Value = serde_json::from_str(json_str[..end].trim()).ok()?;
    let ent = v.pointer("/props/pageProps/state/data/entity")?;
    let title = ent.get("name")?.as_str()?.trim().to_string();
    if title.is_empty() {
        return None;
    }
    let artists: Vec<&str> = ent
        .get("artists")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    Some((title, artists.join(", ")))
}

fn extract_apple_music_track_id(url: &str) -> Option<String> {
    // Pattern 1: ?i=1559523359 (song inside album URL)
    if let Some((_, query)) = url.split_once('?') {
        let query = query.split('#').next().unwrap_or(query);
        for pair in query.split('&') {
            if let Some(val) = pair.strip_prefix("i=") {
                if !val.is_empty() && val.chars().all(|c| c.is_ascii_digit()) {
                    return Some(val.to_string());
                }
            }
        }
    }
    // Pattern 2: /song/<slug>/<numeric-id>
    if url.contains("/song/") {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        if let Some(last) = path.rsplit('/').find(|s| !s.is_empty()) {
            if last.chars().all(|c| c.is_ascii_digit()) {
                return Some(last.to_string());
            }
        }
    }
    None
}

fn parse_itunes_lookup(v: &Value) -> Result<Option<(String, String)>> {
    let Some(first) = v
        .get("results")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return Ok(None);
    };
    if first.get("wrapperType").and_then(Value::as_str) == Some("collection")
        && first.get("trackName").is_none()
    {
        bail!("Link ini mengarah ke album, bukan lagu tunggal. Salin link lagu spesifik di Apple Music.");
    }
    let Some(title) = first.get("trackName").and_then(Value::as_str) else {
        return Ok(None);
    };
    let artist = first
        .get("artistName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(Some((title.to_string(), artist)))
}

fn ext_from_content_type(ctype: &str, url: &str) -> &'static str {
    if ctype.contains("jpeg") || ctype.contains("jpg") {
        "jpg"
    } else if ctype.contains("png") {
        "png"
    } else if ctype.contains("webp") {
        "webp"
    } else if ctype.contains("avif") {
        "avif"
    } else {
        let clean = url.split(['?', '#']).next().unwrap_or(url);
        let lower = clean.to_ascii_lowercase();
        if lower.ends_with(".png") {
            "png"
        } else if lower.ends_with(".webp") {
            "webp"
        } else {
            "jpg"
        }
    }
}

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|x| seen.insert(x.clone()))
        .collect()
}

pub(crate) fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "file.bin".into()
    } else {
        trimmed.chars().take(120).collect()
    }
}

/// Deteksi dimensi gambar (JPG+EXIF, PNG, WebP) untuk sizing grid vektorisasi.
pub fn detect_image_dims_for_vector(bytes: &[u8]) -> Option<(u32, u32)> {
    detect_image_format_and_dims(bytes)
        .ok()
        .map(|(_, _, w, h)| (w, h))
}

fn detect_image_format_and_dims(bytes: &[u8]) -> Result<(&'static str, &'static str, u32, u32)> {
    // PNG: 8-byte signature + IHDR chunk (width @ 16..20, height @ 20..24)
    if bytes.len() >= 24 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        if &bytes[12..16] != b"IHDR" {
            bail!("Header PNG tidak valid (IHDR tidak ditemukan).");
        }
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w == 0 || h == 0 {
            bail!("Dimensi gambar PNG tidak valid (0x0).");
        }
        return Ok(("image/png", "png", w, h));
    }
    // JPEG: SOI (FF D8) + scan SOF & EXIF Orientation
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let (raw_w, raw_h) = parse_jpeg_dimensions(bytes).unwrap_or((1080, 1080));
        let (w, h) = match parse_jpeg_exif_orientation(bytes) {
            Some(5..=8) => (raw_h, raw_w),
            _ => (raw_w, raw_h),
        };
        return Ok(("image/jpeg", "jpg", w, h));
    }
    // WebP: RIFF....WEBP (VP8 / VP8L / VP8X)
    if bytes.len() >= 24 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        if let Some((w, h)) = parse_webp_dimensions(bytes) {
            return Ok(("image/webp", "webp", w, h));
        }
        bail!("Header gambar WebP tidak valid atau rusak.");
    }
    bail!("Format gambar tidak didukung. Kirim foto berformat JPG, PNG, atau WebP.");
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8 " => {
            if bytes.len() < 30 {
                return None;
            }
            if bytes[23] != 0x9D || bytes[24] != 0x01 || bytes[25] != 0x2A {
                return None;
            }
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8L" => {
            if bytes.len() < 25 || bytes[20] != 0x2F {
                return None;
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8X" => {
            if bytes.len() < 30 {
                return None;
            }
            let w = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1;
            let h = u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1;
            (w > 0 && h > 0).then_some((w, h))
        }
        _ => None,
    }
}

fn parse_jpeg_exif_orientation(bytes: &[u8]) -> Option<u16> {
    let mut i = 2usize;
    while i + 3 < bytes.len() {
        if bytes[i] != 0xFF {
            break;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if marker == 0xE1 && seg_len >= 16 {
            let payload = &bytes[i + 2..i + seg_len];
            if payload.starts_with(b"Exif\0\0") {
                let tiff = &payload[6..];
                if tiff.len() >= 8 {
                    let le = match &tiff[0..2] {
                        b"II" => true,
                        b"MM" => false,
                        _ => return None,
                    };
                    let read_u16 = |off: usize| -> Option<u16> {
                        let s = tiff.get(off..off + 2)?;
                        Some(if le {
                            u16::from_le_bytes([s[0], s[1]])
                        } else {
                            u16::from_be_bytes([s[0], s[1]])
                        })
                    };
                    let read_u32 = |off: usize| -> Option<u32> {
                        let s = tiff.get(off..off + 4)?;
                        Some(if le {
                            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
                        } else {
                            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
                        })
                    };
                    if read_u16(2) == Some(42) {
                        let ifd0 = read_u32(4)? as usize;
                        let count = read_u16(ifd0)? as usize;
                        for idx in 0..count.min(64) {
                            let entry = ifd0 + 2 + idx * 12;
                            if entry + 12 > tiff.len() {
                                break;
                            }
                            if read_u16(entry) == Some(0x0112) {
                                return read_u16(entry + 8);
                            }
                        }
                    }
                }
            }
        }
        i += seg_len;
    }
    None
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        // Standalone markers without length
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            if marker == 0xD9 {
                break; // EOI
            }
            continue;
        }
        if marker == 0xDA {
            break; // Start of Scan
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
        i += seg_len;
    }
    None
}

// ============================================================================
// v11-2. AM Preset Finder (/findpreset & /amfind)
// Sumber publik non-gated (tanpa bypass anti-bot):
//   1. https://amfinder.web.id/api/explore?limit=60 (public, s-maxage=300)
//      + https://amfinder.web.id/api/suggest?q=... (public keyword suggestions)
//   2. SakanaaDesuKa/AlightMotionPreset-Metadata (MIT License)
//   3. Lenwyy/AM-Preset (MIT License)
// ============================================================================

pub const AMFINDER_EXPLORE_URL: &str = "https://amfinder.web.id/api/explore?limit=60";
pub const AMFINDER_SUGGEST_URL: &str = "https://amfinder.web.id/api/suggest";
pub const SAKANAA_PRESET_JSON_URL: &str =
    "https://raw.githubusercontent.com/SakanaaDesuKa/AlightMotionPreset-Metadata/main/preset.json";
pub const LENWY_PRESET_JSON_URL: &str =
    "https://raw.githubusercontent.com/Lenwyy/AM-Preset/main/preset.json";
const MAX_PRESET_JSON_BYTES: usize = 3 * 1024 * 1024;
const PRESET_HTTP_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmPresetCatalogItem {
    pub title: String,
    pub author: String,
    pub preset_type: String,
    pub preset_count: Option<u64>,
    pub views: Option<u64>,
    pub likes: Option<u64>,
    pub preset_link: Option<String>,
    pub xml_link: Option<String>,
    pub source_url: Option<String>,
    pub preview_url: Option<String>,
    pub amfinder_page: Option<String>,
    pub catalog_source: &'static str,
}

fn clean_opt_url(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let validated = omniget::validate_url(s).ok()?;
    // Filter out placeholder broken links like "https://drive.com" without a path
    let lower = validated.to_ascii_lowercase();
    if lower == "https://drive.com" || lower == "http://drive.com" {
        return None;
    }
    Some(validated)
}

pub fn parse_amfinder_explore_json(v: &Value) -> Vec<AmPresetCatalogItem> {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    let Some(items) = v.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(url) = clean_opt_url(item.get("url").and_then(Value::as_str)) else {
            continue;
        };
        let id = item
            .get("id")
            .and_then(|x| {
                x.as_str()
                    .map(str::to_string)
                    .or_else(|| x.as_u64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Alight Motion Preset")
            .to_string();
        let author = item
            .get("author")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Tidak diketahui")
            .to_string();
        let preset_type = match item
            .get("presetType")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("5mb") => "5MB".into(),
            Some("xml") => "XML".into(),
            Some(other) if !other.is_empty() => other.to_ascii_uppercase(),
            _ => "Preset".into(),
        };
        let platform = item
            .get("platform")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "tiktok".into());
        let amfinder_page = if !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            let plat = if platform == "youtube" {
                "youtube"
            } else {
                "tiktok"
            };
            Some(format!("https://amfinder.web.id/preset/{plat}/{id}"))
        } else {
            None
        };
        out.push(AmPresetCatalogItem {
            title,
            author,
            preset_type,
            preset_count: item.get("presetCount").and_then(Value::as_u64),
            views: item.get("views").and_then(Value::as_u64),
            likes: item.get("likes").and_then(Value::as_u64),
            preset_link: None,
            xml_link: None,
            source_url: Some(url),
            preview_url: None,
            amfinder_page,
            catalog_source: "amfinder.web.id",
        });
    }
    out
}

pub fn parse_amfinder_suggest_json(v: &Value) -> Vec<String> {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    v.get("items")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(8)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_github_preset_json(
    v: &Value,
    catalog_source: &'static str,
) -> Vec<AmPresetCatalogItem> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let preset_link = clean_opt_url(
            item.get("preset_link")
                .or_else(|| item.get("project_url"))
                .and_then(Value::as_str),
        );
        let xml_link = clean_opt_url(item.get("xml_link").and_then(Value::as_str));
        let source_url = clean_opt_url(item.get("source").and_then(Value::as_str));
        let preview_url = clean_opt_url(
            item.get("mp4")
                .or_else(|| item.get("video_url"))
                .and_then(Value::as_str),
        );
        if preset_link.is_none() && xml_link.is_none() && source_url.is_none() {
            continue;
        }
        let author = item
            .get("editby")
            .or_else(|| item.get("creator"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Komunitas AM")
            .to_string();
        let num = item
            .get("id")
            .and_then(Value::as_u64)
            .unwrap_or((idx + 1) as u64);
        let title = item
            .get("title")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Preset AM #{num} — {author}"));
        let preset_type = match (preset_link.is_some(), xml_link.is_some()) {
            (true, true) => "5MB / XML".into(),
            (true, false) => "5MB".into(),
            (false, true) => "XML".into(),
            (false, false) => "Preset".into(),
        };
        out.push(AmPresetCatalogItem {
            title,
            author,
            preset_type,
            preset_count: Some(u64::from(preset_link.is_some()) + u64::from(xml_link.is_some()))
                .filter(|&c| c > 0),
            views: None,
            likes: None,
            preset_link,
            xml_link,
            source_url,
            preview_url,
            amfinder_page: None,
            catalog_source,
        });
    }
    out
}

/// Folds common Unicode small-caps / mathematical alphanumeric / fullwidth letters to lowercase ASCII
/// so searches match stylized TikTok preset titles (e.g. `ᴢᴀɪɴ ʙʀᴏᴏᴋʟʏɴ` -> `zain brooklyn`).
fn fold_preset_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            'A'..='Z' => ch.to_ascii_lowercase(),
            'a'..='z' | '0'..='9' => ch,
            // Latin small capitals used heavily in TikTok preset titles
            'ᴀ' => 'a',
            'ʙ' => 'b',
            'ᴄ' => 'c',
            'ᴅ' => 'd',
            'ᴇ' => 'e',
            'ꜰ' => 'f',
            'ɢ' => 'g',
            'ʜ' => 'h',
            'ɪ' => 'i',
            'ᴊ' => 'j',
            'ᴋ' => 'k',
            'ʟ' => 'l',
            'ᴍ' => 'm',
            'ɴ' => 'n',
            'ᴏ' => 'o',
            'ᴘ' => 'p',
            'ǫ' => 'q',
            'ʀ' => 'r',
            'ꜱ' => 's',
            'ᴛ' => 't',
            'ᴜ' => 'u',
            'ᴠ' => 'v',
            'ᴡ' => 'w',
            'ʏ' => 'y',
            'ᴢ' => 'z',
            // Fullwidth ASCII letters & digits
            '\u{FF21}'..='\u{FF3A}' => {
                char::from_u32((ch as u32) - 0xFF21 + ('a' as u32)).unwrap_or(' ')
            }
            '\u{FF41}'..='\u{FF5A}' => {
                char::from_u32((ch as u32) - 0xFF41 + ('a' as u32)).unwrap_or(' ')
            }
            '\u{FF10}'..='\u{FF19}' => {
                char::from_u32((ch as u32) - 0xFF10 + ('0' as u32)).unwrap_or(' ')
            }
            // Mathematical Bold / Sans-Serif / Italic / Monospace Latin & digits
            c => fold_math_alnum(c).unwrap_or(' '),
        };
        out.push(mapped);
    }
    out
}

fn fold_math_alnum(c: char) -> Option<char> {
    let cp = c as u32;
    let letter_ranges: &[(u32, u32)] = &[
        (0x1D400, 0x1D419),
        (0x1D41A, 0x1D433), // Bold
        (0x1D434, 0x1D44D),
        (0x1D44E, 0x1D467), // Italic
        (0x1D468, 0x1D481),
        (0x1D482, 0x1D49B), // Bold Italic
        (0x1D5A0, 0x1D5B9),
        (0x1D5BA, 0x1D5D3), // Sans-serif
        (0x1D5D4, 0x1D5ED),
        (0x1D5EE, 0x1D607), // Sans-serif Bold
        (0x1D608, 0x1D621),
        (0x1D622, 0x1D63B), // Sans-serif Italic
        (0x1D63C, 0x1D655),
        (0x1D656, 0x1D66F), // Sans-serif Bold Italic
        (0x1D670, 0x1D689),
        (0x1D68A, 0x1D6A3), // Monospace
    ];
    for &(lo, hi) in letter_ranges {
        if (lo..=hi).contains(&cp) {
            return char::from_u32((cp - lo) + ('a' as u32));
        }
    }
    let digit_ranges: &[(u32, u32)] = &[
        (0x1D7CE, 0x1D7D7),
        (0x1D7D8, 0x1D7E1),
        (0x1D7E2, 0x1D7EB),
        (0x1D7EC, 0x1D7F5),
        (0x1D7F6, 0x1D7FF),
    ];
    for &(lo, hi) in digit_ranges {
        if (lo..=hi).contains(&cp) {
            return char::from_u32((cp - lo) + ('0' as u32));
        }
    }
    None
}

pub fn search_presets_in_catalog(
    catalog: &[AmPresetCatalogItem],
    raw_query: &str,
) -> Vec<AmPresetCatalogItem> {
    let folded_q = fold_preset_text(raw_query);
    let q_clean = folded_q.split_whitespace().collect::<Vec<_>>().join(" ");
    if q_clean.is_empty() {
        return Vec::new();
    }

    let browse_all = matches!(
        q_clean.as_str(),
        "populer" | "popular" | "trending" | "all" | "semua" | "list" | "explore"
    );

    if browse_all {
        let mut items = catalog.to_vec();
        items.sort_by(|a, b| {
            b.views
                .unwrap_or(0)
                .cmp(&a.views.unwrap_or(0))
                .then_with(|| b.likes.unwrap_or(0).cmp(&a.likes.unwrap_or(0)))
                .then_with(|| b.preset_link.is_some().cmp(&a.preset_link.is_some()))
        });
        items.truncate(50);
        return items;
    }

    let tokens: Vec<&str> = q_clean
        .split_whitespace()
        .filter(|t| t.len() >= 2)
        .collect();
    let effective_tokens: Vec<&str> = if tokens.is_empty() {
        vec![q_clean.as_str()]
    } else {
        tokens
    };

    let mut scored: Vec<(i64, usize)> = Vec::new();
    for (idx, item) in catalog.iter().enumerate() {
        let hay = fold_preset_text(&format!(
            "{} {} {} {}",
            item.title, item.author, item.preset_type, item.catalog_source
        ));
        let mut score: i64 = 0;
        if hay.contains(&q_clean) {
            score += 100;
        }
        let mut matched_tokens = 0usize;
        for tok in &effective_tokens {
            if hay.contains(tok) {
                matched_tokens += 1;
                score += 25;
            }
        }
        if matched_tokens == 0 {
            continue;
        }
        if matched_tokens == effective_tokens.len() {
            score += 40;
        }
        if item.preset_link.is_some() || item.xml_link.is_some() {
            score += 10;
        }
        if let Some(v) = item.views {
            score += (v / 500_000).min(15) as i64;
        }
        scored.push((score, idx));
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            catalog[b.1]
                .views
                .unwrap_or(0)
                .cmp(&catalog[a.1].views.unwrap_or(0))
        })
    });
    scored
        .into_iter()
        .take(50)
        .map(|(_, idx)| catalog[idx].clone())
        .collect()
}

async fn fetch_json_polite(
    client: &Client,
    url: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    let req = client
        .get(url)
        .header(USER_AGENT, BROWSER_UA)
        .header("Accept", "application/json, text/plain;q=0.8, */*;q=0.5")
        .timeout(PRESET_HTTP_TIMEOUT);
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
        r = req.send() => r.with_context(|| format!("Gagal menghubungi {url}"))?,
    };
    let status = resp.status();
    if !status.is_success() {
        bail!("HTTP {status} dari {url}");
    }
    let ctype = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    // raw.githubusercontent.com sends text/plain; amfinder sends application/json.
    if ctype.contains("text/html") {
        bail!("Server mengembalikan HTML (bukan JSON) dari {url}");
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
        c = stream.next() => c,
    } {
        let chunk = chunk?;
        if buf.len().saturating_add(chunk.len()) > MAX_PRESET_JSON_BYTES {
            bail!("Respons JSON melebihi batas ukuran aman");
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).with_context(|| format!("JSON tidak valid dari {url}"))
}

/// Fetches the combined public AM preset catalog from non-gated public sources:
/// 1) `amfinder.web.id/api/explore?limit=60` (public cacheable catalog)
/// 2) `SakanaaDesuKa/AlightMotionPreset-Metadata` (MIT, direct 5MB/XML links)
/// 3) `Lenwyy/AM-Preset` (MIT, direct 5MB links)
///
/// Fails gracefully if 1–2 sources are down; only errors if ALL sources fail.
pub async fn fetch_am_preset_catalog(
    client: &Client,
    cancel: &CancellationToken,
) -> Result<(Vec<AmPresetCatalogItem>, Vec<&'static str>)> {
    let (r_amf, r_sak, r_len) = tokio::join!(
        fetch_json_polite(client, AMFINDER_EXPLORE_URL, cancel),
        fetch_json_polite(client, SAKANAA_PRESET_JSON_URL, cancel),
        fetch_json_polite(client, LENWY_PRESET_JSON_URL, cancel),
    );

    let mut items = Vec::new();
    let mut active_sources = Vec::new();
    let mut errors = Vec::new();

    match r_amf {
        Ok(v) => {
            let parsed = parse_amfinder_explore_json(&v);
            if !parsed.is_empty() {
                active_sources.push("amfinder.web.id");
                items.extend(parsed);
            }
        }
        Err(e) => {
            tracing::warn!(error = %crate::errsafe::safe_err(&e), "amfinder.web.id/api/explore gagal diambil");
            errors.push(format!(
                "amfinder.web.id: {e}",
                e = crate::errsafe::safe_err(&e)
            ));
        }
    }
    match r_sak {
        Ok(v) => {
            let parsed = parse_github_preset_json(&v, "GitHub/SakanaaDesuKa");
            if !parsed.is_empty() {
                active_sources.push("GitHub/SakanaaDesuKa");
                items.extend(parsed);
            }
        }
        Err(e) => {
            tracing::warn!(error = %crate::errsafe::safe_err(&e), "GitHub SakanaaDesuKa preset.json gagal diambil");
            errors.push(format!(
                "SakanaaDesuKa: {e}",
                e = crate::errsafe::safe_err(&e)
            ));
        }
    }
    match r_len {
        Ok(v) => {
            let parsed = parse_github_preset_json(&v, "GitHub/Lenwyy");
            if !parsed.is_empty() {
                active_sources.push("GitHub/Lenwyy");
                items.extend(parsed);
            }
        }
        Err(e) => {
            tracing::warn!(error = %crate::errsafe::safe_err(&e), "GitHub Lenwyy preset.json gagal diambil");
            errors.push(format!("Lenwyy: {e}", e = crate::errsafe::safe_err(&e)));
        }
    }

    if items.is_empty() {
        bail!(
            "Sumber katalog preset AM publik sedang tidak dapat diakses ({}). Coba lagi beberapa saat atau gunakan /ampreset <link TikTok>.",
            errors.join("; ")
        );
    }
    Ok((items, active_sources))
}

pub async fn fetch_amfinder_suggestions(
    client: &Client,
    query: &str,
    cancel: &CancellationToken,
) -> Vec<String> {
    let Ok(mut url) = reqwest::Url::parse(AMFINDER_SUGGEST_URL) else {
        return Vec::new();
    };
    url.query_pairs_mut().append_pair("q", query.trim());
    match fetch_json_polite(client, url.as_str(), cancel).await {
        Ok(v) => parse_amfinder_suggest_json(&v),
        Err(_) => Vec::new(),
    }
}

// ============================================================================
// AM Generator v34 — validasi + sanitasi murni (tanpa I/O, tanpa key/link mentah
// yang keluar dari fungsi ini kecuali yang memang dikembalikan sebagai hasil
// sanitasi). Dipakai handler /amgen & /amverif di tool_handlers.rs.
// ============================================================================

/// Validasi email minimal: satu `@`, lokal + domain tidak kosong, ada titik
/// setelah `@` (bukan di awal/akhir domain), tanpa spasi.
pub fn is_valid_email(email: &str) -> bool {
    if email.is_empty() || email.contains(char::is_whitespace) {
        return false;
    }
    let mut parts = email.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if local.is_empty() || domain.is_empty() {
        return false;
    }
    if domain.starts_with('.') || domain.ends_with('.') || !domain.contains('.') {
        return false;
    }
    if domain.split('.').any(str::is_empty) {
        return false;
    }
    true
}

/// Tautan verifikasi Alight Motion (Firebase auth link): URL mengandung
/// `alight-creative.firebaseapp.com/__/auth/links` atau
/// `alightcreative.com/auth_action`.
pub fn is_firebase_auth_link(text: &str) -> bool {
    // Parse URL lalu periksa host + path persis (bukan contains): tautan
    // palsu seperti evil.com/?x=alight-creative.firebaseapp.com/... harus
    // ditolak. Query (apiKey/oobCode) diabaikan — itu isi tautannya.
    let Ok(u) = url::Url::parse(text.trim()) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    // Tautan asli memakai garis miring akhir di varian alightcreative
    // (/auth_action/?apiKey=...), jadi terima dengan/tanpa trailing slash.
    let path = u.path().strip_suffix('/').unwrap_or(u.path());
    (host == "alight-creative.firebaseapp.com" && path == "/__/auth/links")
        || (host == "alightcreative.com" && path == "/auth_action")
}

/// Fragmen kunci yang menandakan nilai sensitif (token/kode/rahasia) — bila
/// nama field mengandung salah satunya, field itu TIDAK PERNAH ditampilkan.
const AM_SENSITIVE_KEY_FRAGMENTS: &[&str] = &[
    "token", "code", "secret", "password", "key", "auth", "session",
];

/// Field object yang diizinkan tampil dari `result` upstream (string/bool
/// pendek saja); semua field lain dibuang.
const AM_SAFE_RESULT_FIELDS: &[&str] = &["email", "status", "premium", "message"];

/// Sanitasi `result` upstream AM menjadi teks aman untuk chat:
/// - string → potong 500 karakter; bila mengandung pola token
///   (idToken/oobCode/refreshToken/eyJ/ya29.) → disembunyikan;
/// - object → hanya field aman (`email`/`status`/`premium`/`message`) yang
///   bernilai string/bool dan ≤200 karakter, format `kunci: nilai` per baris;
///   field sensitif (`idToken`, `oobCode`, `refreshToken`, atau kunci apa pun
///   yang mengandung token/code/secret/password/key/auth/session,
///   case-insensitive) selalu dibuang;
/// - bila tidak ada field aman → string kosong; tipe lain → string kosong.
///
/// Pola yang menandakan string mungkin berisi token/rahasia (v36).
fn looks_like_token(s: &str) -> bool {
    s.contains("idToken")
        || s.contains("oobCode")
        || s.contains("refreshToken")
        || s.contains("eyJ")
        || s.contains("ya29.")
}

pub fn sanitize_am_result(result: &Value) -> String {
    match result {
        Value::String(s) => {
            if looks_like_token(s) {
                return "[disembunyikan: kemungkinan token]".to_string();
            }
            s.chars().take(500).collect()
        }
        Value::Object(map) => {
            let mut lines = Vec::new();
            for (key, value) in map {
                let lower = key.to_ascii_lowercase();
                if AM_SENSITIVE_KEY_FRAGMENTS
                    .iter()
                    .any(|frag| lower.contains(frag))
                {
                    continue;
                }
                if !AM_SAFE_RESULT_FIELDS.contains(&key.as_str()) {
                    continue;
                }
                match value {
                    Value::String(s) if s.chars().count() <= 200 && !looks_like_token(s) => {
                        lines.push(format!("{key}: {s}"));
                    }
                    Value::Bool(b) => lines.push(format!("{key}: {b}")),
                    _ => {}
                }
            }
            lines.join("\n")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mediafire_parsers() {
        assert_eq!(
            extract_mediafire_quick_key(
                "https://www.mediafire.com/file/abcd1234ef56/demo.zip/file"
            )
            .as_deref(),
            Some("abcd1234ef56")
        );
        assert_eq!(
            extract_mediafire_quick_key("https://www.mediafire.com/?abcd1234ef56").as_deref(),
            Some("abcd1234ef56")
        );
        let b64 = base64::engine::general_purpose::STANDARD
            .encode("https://download1234.mediafire.com/tok/abcd1234ef56/demo.zip");
        let html = format!(
            r#"<a class="input" id="downloadButton" data-scrambled-url="{b64}" href="\#">Download</a>"#
        );
        assert_eq!(
            extract_mediafire_direct_url(&html).as_deref(),
            Some("https://download1234.mediafire.com/tok/abcd1234ef56/demo.zip")
        );
    }

    #[test]
    fn test_capcut_and_pinterest_and_tiktok_parsers() {
        let cc_html = r#"<meta property="og:video:url" content="https://v16-capcut.capcutcdn-us.com/video/?a=1&amp;b=2"/>"#;
        assert_eq!(
            extract_capcut_video_url(cc_html).as_deref(),
            Some("https://v16-capcut.capcutcdn-us.com/video/?a=1&b=2")
        );

        let pin_html =
            r#"<meta content="https://i.pinimg.com/736x/aa/bb/cc/x.jpg" property="og:image"/>"#;
        assert_eq!(
            extract_pinterest_images(pin_html),
            vec!["https://i.pinimg.com/originals/aa/bb/cc/x.jpg"]
        );

        let tt_html = r#"<script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{"item":{"imagePost":{"images":[{"imageURL":{"urlList":["https://p16.tiktokcdn.com/a.jpeg"]}},{"imageURL":{"urlList":["https://p16.tiktokcdn.com/b.jpg"]}}]}}}</script>"#;
        assert_eq!(
            extract_tiktok_slide_images(tt_html),
            vec![
                "https://p16.tiktokcdn.com/a.jpeg",
                "https://p16.tiktokcdn.com/b.jpg"
            ]
        );
    }

    #[test]
    fn test_spotify_and_apple_parsers() {
        assert_eq!(
            extract_spotify_track_id(
                "https://open.spotify.com/intl-id/track/4cOdK2wGLETKBW3PvgPWqT?si=abc"
            )
            .as_deref(),
            Some("4cOdK2wGLETKBW3PvgPWqT")
        );
        let sp_html = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"Song","artists":[{"name":"Artist A"},{"name":"Artist B"}]}}}}}}</script>"#;
        assert_eq!(
            parse_spotify_embed_next_data(sp_html),
            Some(("Song".into(), "Artist A, Artist B".into()))
        );

        assert_eq!(
            extract_apple_music_track_id(
                "https://music.apple.com/us/album/never-gonna-give-you-up/1559523357?i=1559523359"
            )
            .as_deref(),
            Some("1559523359")
        );
        assert_eq!(
            extract_apple_music_track_id("https://music.apple.com/id/song/hello/123456789")
                .as_deref(),
            Some("123456789")
        );
        assert!(extract_apple_music_track_id(
            "https://music.apple.com/us/album/only-album/1559523357"
        )
        .is_none());
    }

    #[test]
    fn test_am_preset_parsers_and_search_ranking() {
        let explore_val: Value = serde_json::json!({
            "ok": true,
            "items": [
                {
                    "id": "7356653246099885318",
                    "url": "https://www.tiktok.com/@rafzn_bcr/video/7356653246099885318",
                    "title": "@RAFZN #22 PRESET",
                    "author": "@rafzn_bcr",
                    "platform": "TikTok",
                    "presetType": "5mb",
                    "presetCount": 3,
                    "views": 5230491,
                    "likes": 397223
                },
                {
                    "id": "7483451882925542674",
                    "url": "https://www.tiktok.com/@zn_3661/video/7483451882925542674",
                    "title": "ᴢᴀɪɴ`ᴘʀᴇsᴇᴛ ʙʀᴏᴏᴋʟʏɴ ʙᴀʙʏ",
                    "author": "@zn_3661",
                    "platform": "TikTok",
                    "presetType": "xml",
                    "presetCount": 1,
                    "views": 1201107,
                    "likes": 102539
                },
                {
                    "id": "bad",
                    "url": "javascript:alert(1)",
                    "title": "XSS"
                }
            ]
        });
        let explore_items = parse_amfinder_explore_json(&explore_val);
        assert_eq!(explore_items.len(), 2);
        assert_eq!(explore_items[0].author, "@rafzn_bcr");
        assert_eq!(explore_items[0].preset_type, "5MB");
        assert_eq!(explore_items[0].views, Some(5230491));
        assert_eq!(explore_items[1].preset_type, "XML");

        let sakanaa_val: Value = serde_json::json!([
            { "creator": "SakanaaDesu.", "description": "Header metadata" },
            {
                "id": 2,
                "editby": "@an_preset",
                "mp4": "https://files.catbox.moe/demo.mp4",
                "preset_link": "https://alightcreative.com/am/share/u/abc/p/def",
                "xml_link": "https://drive.google.com/file/d/15g2z/view",
                "source": "https://vt.tiktok.com/ZSuW5r6c8/"
            }
        ]);
        let gh_items = parse_github_preset_json(&sakanaa_val, "GitHub/SakanaaDesuKa");
        assert_eq!(gh_items.len(), 1);
        assert_eq!(
            gh_items[0].preset_link.as_deref(),
            Some("https://alightcreative.com/am/share/u/abc/p/def")
        );
        assert_eq!(
            gh_items[0].xml_link.as_deref(),
            Some("https://drive.google.com/file/d/15g2z/view")
        );

        let lenwy_val: Value = serde_json::json!([
            {
                "creator": "lenwy",
                "editby": "Sakanaa",
                "video_url": "https://drive.google.com/file/d/1UWj32/view",
                "project_url": "https://alightcreative.com/am/share/u/bTX5/p/O5lm"
            }
        ]);
        let lenwy_items = parse_github_preset_json(&lenwy_val, "GitHub/Lenwyy");
        assert_eq!(lenwy_items.len(), 1);
        assert!(lenwy_items[0].preset_link.is_some());

        let mut all = explore_items;
        all.extend(gh_items);
        all.extend(lenwy_items);

        // Unicode small-caps folding matches ASCII query "brooklyn".
        let found_brooklyn = search_presets_in_catalog(&all, "brooklyn");
        assert_eq!(found_brooklyn.len(), 1);
        assert_eq!(found_brooklyn[0].author, "@zn_3661");

        // "xml" matches both explore XML item and Sakanaa item with xml_link.
        let found_xml = search_presets_in_catalog(&all, "xml");
        assert_eq!(found_xml.len(), 2);

        // "populer" returns sorted catalog.
        let popular = search_presets_in_catalog(&all, "populer");
        assert_eq!(popular.len(), 4);
        assert_eq!(popular[0].author, "@rafzn_bcr");

        // Unmatched keyword returns empty — never fabricates results.
        assert!(search_presets_in_catalog(&all, "zzzz_tidak_ada_9999").is_empty());

        let suggest_val: Value = serde_json::json!({
            "ok": true,
            "items": ["jedag jedug", "jedag jedug tipis"]
        });
        assert_eq!(
            parse_amfinder_suggest_json(&suggest_val),
            vec!["jedag jedug".to_string(), "jedag jedug tipis".to_string()]
        );
    }

    #[tokio::test]
    async fn stream_download_file_rejects_ssrf_internal_url() {
        let client = build_http_client().unwrap();
        let cancel = CancellationToken::new();
        let dest =
            std::env::temp_dir().join(format!("omniget_ssrf_test_{}.bin", std::process::id()));
        for bad in [
            "http://127.0.0.1:1/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
        ] {
            let err = stream_download_file(
                &client,
                bad,
                None,
                &dest,
                1024 * 1024,
                5,
                false,
                &cancel,
                &mut |_| async {},
            )
            .await
            .unwrap_err();
            let msg = err.to_string().to_ascii_lowercase();
            assert!(
                msg.contains("tidak diizinkan") || msg.contains("tautan publik"),
                "stream_download_file harus menolak SSRF {bad} sebelum koneksi, dapat: {err}"
            );
        }
        let _ = std::fs::remove_file(&dest);
    }

    #[test]
    fn test_am_email_and_firebase_link_validation() {
        assert!(is_valid_email("kamu@email.com"));
        assert!(is_valid_email("a.b+tag@sub.domain.co.id"));
        for bad in [
            "",
            "plainaddress",
            "tanpa-at.com",
            "dua@@at.com",
            "@nodomain.com",
            "nolocal@",
            "nodot@domain",
            "dotawal@.domain.com",
            "dotakhir@domain.com.",
            "spasi @email.com",
            "spasi@email .com",
        ] {
            assert!(!is_valid_email(bad), "{bad} harus ditolak");
        }

        assert!(is_firebase_auth_link(
            "https://alight-creative.firebaseapp.com/__/auth/links?link=https://alightcreative.com/auth_action/?apiKey=x"
        ));
        assert!(is_firebase_auth_link(
            "https://alightcreative.com/auth_action/?apiKey=x&mode=verifyEmail"
        ));
        for bad in [
            "https://example.com/__/auth/links",
            "https://alightcreative.com/preset/123",
            "https://alight.link/abc",
            "https://alight-creative.firebaseapp.com/",
            "https://alightcreative.com.evil.com/auth_action",
            "https://evil.com/?x=https://alightcreative.com/auth_action",
            "bukan tautan",
        ] {
            assert!(!is_firebase_auth_link(bad), "{bad} harus ditolak");
        }
    }

    #[test]
    fn test_sanitize_am_result_never_leaks_tokens() {
        // String panjang dipotong 500 karakter.
        let long = "x".repeat(600);
        let out = sanitize_am_result(&Value::String(long));
        assert_eq!(out.chars().count(), 500);

        // Object: token/kode/rahasia dibuang, field aman dipertahankan.
        let v = serde_json::json!({
            "email": "kamu@email.com",
            "status": true,
            "premium": false,
            "message": "Magic link terkirim",
            "idToken": "SECRET_ID_TOKEN",
            "oobCode": "SECRET_OOB",
            "refreshToken": "SECRET_REFRESH",
            "apiKey": "SECRET_KEY",
            "sessionId": "SECRET_SESSION",
            "password": "SECRET_PASS",
            "authToken": "SECRET_AUTH",
            "other": "tidak ditampilkan"
        });
        let out = sanitize_am_result(&v);
        for leaked in [
            "SECRET_ID_TOKEN",
            "SECRET_OOB",
            "SECRET_REFRESH",
            "SECRET_KEY",
            "SECRET_SESSION",
            "SECRET_PASS",
            "SECRET_AUTH",
        ] {
            assert!(!out.contains(leaked), "token bocor di output: {out}");
        }
        assert!(!out.contains("idToken"), "{out}");
        assert!(!out.contains("oobCode"), "{out}");
        assert!(!out.contains("refreshToken"), "{out}");
        assert!(!out.contains("other"), "{out}");
        assert!(out.contains("email: kamu@email.com"), "{out}");
        assert!(out.contains("status: true"), "{out}");
        assert!(out.contains("premium: false"), "{out}");
        assert!(out.contains("message: Magic link terkirim"), "{out}");

        // Nilai string field aman >200 karakter dibuang; tanpa field aman → kosong.
        let long_val = "y".repeat(201);
        let v = serde_json::json!({"message": long_val, "idToken": "SECRET"});
        assert_eq!(sanitize_am_result(&v), "");
        let v = serde_json::json!({"idToken": "SECRET"});
        assert_eq!(sanitize_am_result(&v), "");
        assert_eq!(sanitize_am_result(&serde_json::json!(123)), "");
        assert_eq!(sanitize_am_result(&serde_json::json!(null)), "");
    }
    #[test]
    fn test_v36_sanitize_filename_blocks_traversal() {
        // "../" -> '_' per karakter; '.' di awal dipangkas, '.' tengah tetap.
        assert_eq!(sanitize_filename("../../etc/passwd"), "_.._etc_passwd");
        assert!(!sanitize_filename("../../etc/passwd").contains('/'));
        assert_eq!(sanitize_filename("..\\..\\win"), "_.._win");
        assert_eq!(sanitize_filename("a/b/c.jpg"), "a_b_c.jpg");
        assert_eq!(sanitize_filename(""), "file.bin");
        assert_eq!(sanitize_filename("..."), "file.bin");
        assert_eq!(sanitize_filename("lagu favorit!.mp3"), "lagu_favorit_.mp3");
        // Jalur hasil selalu di dalam direktori kerja (anti traversal).
        let dir = std::path::Path::new("/tmp/work");
        for raw in ["../../etc/passwd", "/abs/path.mp3", "a/../../b.mp3"] {
            let out = dir.join(sanitize_filename(raw));
            assert!(out.starts_with(dir), "{raw} -> {out:?}");
        }
    }

    #[test]
    fn test_v36_sanitize_am_result_string_token_redacted() {
        // Cabang String: pola token disembunyikan, teks biasa lolos.
        let out = sanitize_am_result(&Value::String(
            "hasil idToken=eyJhbGciOiJIUzI1NiJ9 rahasia".into(),
        ));
        assert!(out.contains("disembunyikan"), "{out}");
        assert!(!out.contains("eyJhbGciOiJIUzI1NiJ9"), "{out}");
        let out = sanitize_am_result(&Value::String("ya29.a0AfH6SMBxx".into()));
        assert!(out.contains("disembunyikan"), "{out}");
        let out = sanitize_am_result(&Value::String("Magic link terkirim ke email".into()));
        assert_eq!(out, "Magic link terkirim ke email");
        // Nilai string field aman yang mengandung token juga dibuang.
        let v = serde_json::json!({"message": "token refreshToken=SECRET", "email": "a@b.co"});
        let out = sanitize_am_result(&v);
        assert!(!out.contains("refreshToken"), "{out}");
        assert!(out.contains("email: a@b.co"), "{out}");
    }
}
