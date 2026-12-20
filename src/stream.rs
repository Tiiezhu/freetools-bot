//! Fitur `/stream`: streaming video dari tautan Terabox, tautan video langsung
//! (`.mp4`/`.webm`/`.mov`/`.mkv`), atau halaman video web (YouTube, UC video, dll.)
//! via `yt-dlp` / `omniget`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::Url;
use serde_json::Value;
use teloxide::payloads::{SendDocumentSetters, SendMessageSetters, SendVideoSetters};
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, InputFile};

use crate::errsafe::safe_err;
use crate::i18n::{t, tf, Lang};
use crate::omniget::{self, CancellationToken, OmnigetError};
use crate::ssrf;
use crate::tiiezhu::{self, TeraboxFile, TeraboxInfo, TELEGRAM_MAX_TEXT_CHARS};
use crate::tool_handlers::page_back_kb;
use crate::ucdrive::{self, UcDriveFile, UcDriveShare};
use crate::{begin_job, cleanup, fmt_bytes, fmt_job_err, truncate, unique_temp_dir, AppState};

const TERABOX_DOMAINS: &[&str] = &[
    "terabox.com",
    "1024terabox.com",
    "1024tera.com",
    "teraboxapp.com",
    "terabox.app",
    "teraboxlink.com",
    "terasharelink.com",
    "4funbox.com",
    "mirrobox.com",
    "nephobox.com",
    "momerybox.com",
    "freeterabox.com",
];

const DIRECT_VIDEO_EXTS: &[&str] = &["mp4", "webm", "mov", "mkv"];

const UNSUPPORTED_NON_VIDEO_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "ico", "pdf", "zip", "rar", "7z", "tar",
    "gz", "apk", "exe", "msi", "dmg", "iso", "txt", "csv", "json", "xml", "doc", "docx", "xls",
    "xlsx", "ppt", "pptx", "mp3", "wav", "flac", "aac", "ogg", "opus",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamSourceKind {
    /// Tautan berbagi Terabox publik.
    Terabox,
    /// Tautan berbagi UC Drive publik.
    UcDrive,
    /// Tautan file video langsung (.mp4/.webm/.mov/.mkv).
    DirectVideo,
    /// Halaman video web (YouTube, UC video, TikTok, dll.) yang diekstrak via yt-dlp/omniget.
    WebVideo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDeliveryPlan {
    /// Ukuran <= batas bot (atau belum diketahui -> tetap dibatasi saat unduh).
    DownloadAndSend { browser_url: Option<String> },
    /// Ukuran > batas bot -> JANGAN unduh; kirim tombol browser + penjelasan batas.
    BrowserOnly {
        browser_url: String,
        size_bytes: u64,
        max_mb: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamProbeInfo {
    pub title: String,
    pub direct_url: Option<String>,
    pub filesize: Option<u64>,
    pub ext: String,
}

/// Klasifikasi sinkron (tanpa DNS) untuk URL `/stream`: memvalidasi sintaks,
/// menolak alamat lokal/IP privat literal (SSRF), dan menentukan sumber stream.
pub fn classify_stream_url(lang: Lang, raw: &str) -> Result<(String, StreamSourceKind)> {
    let clean = omniget::validate_url(raw)?;
    let parsed = Url::parse(&clean)
        .ok()
        .context(tf(lang, "tool.stream_bad_url", &[]))?;

    let host = parsed
        .host_str()
        .context(tf(lang, "tool.stream_no_host", &[]))?
        .to_ascii_lowercase();

    if ssrf::is_forbidden_literal_host(&host) {
        bail!("{}", tf(lang, "tool.stream_local_blocked", &[]));
    }

    if TERABOX_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
    {
        let (tb_url, _) = tiiezhu::validate_terabox_url(&clean)?;
        return Ok((tb_url, StreamSourceKind::Terabox));
    }

    if ucdrive::is_ucdrive_host(&host) {
        let target = ucdrive::parse_ucdrive_url(&clean)
            .map_err(|e| anyhow::anyhow!("{}", ucdrive::localize_err(lang, &e)))?;
        return Ok((target.share_url, StreamSourceKind::UcDrive));
    }

    if let Some(ext) = extract_url_extension(&parsed) {
        if DIRECT_VIDEO_EXTS.contains(&ext.as_str()) {
            return Ok((clean, StreamSourceKind::DirectVideo));
        }
        if UNSUPPORTED_NON_VIDEO_EXTS.contains(&ext.as_str()) {
            bail!("{}", tf(lang, "tool.stream_not_video", &[&ext]));
        }
    }

    Ok((clean, StreamSourceKind::WebVideo))
}

/// Validasi lengkap untuk `/stream`: SSRF guard penuh (termasuk resolusi DNS) + klasifikasi sumber.
pub async fn validate_stream_url(lang: Lang, raw: &str) -> Result<(String, StreamSourceKind)> {
    let (clean, kind) = classify_stream_url(lang, raw)?;
    ssrf::validate_public_url(&clean).await?;
    Ok((clean, kind))
}

/// Menentukan apakah video diunduh untuk dikirim ke Telegram atau langsung diarahkan ke browser.
pub fn decide_stream_delivery(
    size_bytes: Option<u64>,
    max_bytes: u64,
    browser_url: Option<&str>,
    fallback_url: &str,
) -> StreamDeliveryPlan {
    let valid_browser = browser_url
        .map(str::trim)
        .filter(|u| is_playable_http_url(u))
        .map(str::to_string);

    if let Some(sz) = size_bytes {
        if sz > max_bytes {
            let target = valid_browser.unwrap_or_else(|| fallback_url.to_string());
            return StreamDeliveryPlan::BrowserOnly {
                browser_url: target,
                size_bytes: sz,
                max_mb: (max_bytes / 1_048_576).max(1),
            };
        }
    }

    StreamDeliveryPlan::DownloadAndSend {
        browser_url: valid_browser,
    }
}

pub fn format_browser_only_text(
    lang: Lang,
    filename: &str,
    size_bytes: u64,
    max_mb: u64,
) -> String {
    tf(
        lang,
        "tool.stream_browser_only",
        &[
            &truncate(filename, 120),
            &fmt_bytes(size_bytes),
            &max_mb.to_string(),
        ],
    )
}

/// Keyboard hasil `/stream`: selalu menyertakan tombol URL `"▶️ Putar di browser"` bila ada tautan valid.
pub fn stream_result_kb(lang: Lang, browser_url: Option<&str>) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    if let Some(u) = browser_url.and_then(|s| parse_http_url(s).ok()) {
        rows.push(vec![InlineKeyboardButton::url(
            t(lang, "tool.play_browser_btn"),
            u,
        )]);
    }
    rows.push(vec![
        InlineKeyboardButton::callback(
            format!("⬅️ {}", t(lang, "menu.group.download")),
            "menu:g:download",
        ),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);
    InlineKeyboardMarkup::new(rows)
}

/// Format daftar multi-file Terabox agar pengguna dapat memilih file untuk di-stream.
pub fn format_terabox_stream_picker(
    lang: Lang,
    cid: &str,
    info: &TeraboxInfo,
    max_bytes: u64,
) -> (String, InlineKeyboardMarkup) {
    let max_mb = (max_bytes / 1_048_576).max(1);
    let mut lines = vec![tf(
        lang,
        "tool.stream_tb_picker",
        &[&info.files.len().to_string(), &max_mb.to_string()],
    )];
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    for (idx, f) in info.files.iter().take(12).enumerate() {
        let icon = if f.is_dir { "📁" } else { "🎬" };
        let sz = if f.is_dir {
            t(lang, "tool.tb_folder").to_string()
        } else {
            fmt_bytes(f.size_bytes)
        };
        let over = if !f.is_dir && f.size_bytes > max_bytes {
            t(lang, "tool.stream_tb_over")
        } else {
            ""
        };
        lines.push(format!("{}. {icon} {} ({sz}){over}", idx + 1, f.filename));

        if !f.is_dir {
            let label = format!(
                "{}. {} ({})",
                idx + 1,
                truncate(&f.filename, 28),
                fmt_bytes(f.size_bytes)
            );
            rows.push(vec![InlineKeyboardButton::callback(
                label,
                format!("sttb:{cid}:{idx}"),
            )]);
        }
    }

    if let Ok(u) = parse_http_url(&info.share_url) {
        rows.push(vec![InlineKeyboardButton::url(
            t(lang, "tool.play_browser_btn"),
            u,
        )]);
    }
    rows.push(vec![
        InlineKeyboardButton::callback(
            format!("⬅️ {}", t(lang, "menu.group.download")),
            "menu:g:download",
        ),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);

    (
        truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16),
        InlineKeyboardMarkup::new(rows),
    )
}

pub fn format_ucdrive_stream_picker(
    lang: Lang,
    cid: &str,
    share: &UcDriveShare,
    videos: &[UcDriveFile],
    max_bytes: u64,
) -> (String, InlineKeyboardMarkup) {
    let max_mb = (max_bytes / 1_048_576).max(1);
    let mut lines = vec![tf(
        lang,
        "ucdrive.stream_picker",
        &[
            &truncate(&share.title, 60),
            &videos.len().to_string(),
            &max_mb.to_string(),
        ],
    )];
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    for (idx, f) in videos.iter().take(12).enumerate() {
        let sz = fmt_bytes(f.size_bytes);
        let over = if f.size_bytes > max_bytes {
            t(lang, "tool.stream_tb_over")
        } else {
            ""
        };
        lines.push(format!("{}. 🎬 {} ({sz}){over}", idx + 1, f.filename));
        let label = format!("{}. {} ({sz})", idx + 1, truncate(&f.filename, 28));
        rows.push(vec![InlineKeyboardButton::callback(
            label,
            format!("ucd:s:{cid}:{idx}"),
        )]);
    }

    if let Ok(u) = parse_http_url(&share.target.share_url) {
        rows.push(vec![InlineKeyboardButton::url(
            t(lang, "tool.play_browser_btn"),
            u,
        )]);
    }
    rows.push(vec![
        InlineKeyboardButton::callback(
            format!("⬅️ {}", t(lang, "menu.group.download")),
            "menu:g:download",
        ),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);

    (
        truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16),
        InlineKeyboardMarkup::new(rows),
    )
}

/// Parsing defensif JSON hasil `yt-dlp --dump-single-json`.
pub fn parse_ytdlp_stream_json(v: &Value) -> Result<StreamProbeInfo> {
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Video")
        .to_string();
    let ext = v
        .get("ext")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4")
        .to_ascii_lowercase();
    let direct_url = v
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| is_playable_http_url(u))
        .map(str::to_string)
        .or_else(|| {
            // Kadang yt-dlp meletakkan URL di requested_formats[0] untuk video-only;
            // hanya ambil bila ada satu format gabungan.
            v.get("requested_formats")
                .and_then(Value::as_array)
                .filter(|arr| arr.len() == 1)
                .and_then(|arr| arr.first())
                .and_then(|f| f.get("url"))
                .and_then(Value::as_str)
                .filter(|u| is_playable_http_url(u))
                .map(str::to_string)
        });
    let filesize = v
        .get("filesize")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .or_else(|| {
            v.get("filesize_approx")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
        });

    Ok(StreamProbeInfo {
        title,
        direct_url,
        filesize,
        ext,
    })
}

fn extract_url_extension(url: &Url) -> Option<String> {
    let seg = url.path_segments()?.rfind(|s| !s.is_empty())?;
    let (_, ext) = seg.rsplit_once('.')?;
    let clean = ext.trim().to_ascii_lowercase();
    (!clean.is_empty() && clean.len() <= 10 && clean.chars().all(|c| c.is_ascii_alphanumeric()))
        .then_some(clean)
}

fn filename_from_url(raw_url: &str) -> String {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.rfind(|seg| !seg.is_empty()).map(str::to_string))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "video.mp4".to_string())
}

fn parse_http_url(raw: &str) -> Result<Url> {
    let u = Url::parse(raw.trim()).context("URL tidak valid")?;
    if !matches!(u.scheme(), "http" | "https") {
        bail!("URL harus http/https");
    }
    Ok(u)
}

fn is_playable_http_url(raw: &str) -> bool {
    parse_http_url(raw).is_ok()
}

fn is_video_ext(path: &Path) -> bool {
    // Satukan dengan tool_handlers::is_video_ext (v36): daftar yang sama
    // + avi (sebelumnya tidak ada di sini).
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| crate::tool_handlers::is_video_ext(&e.to_ascii_lowercase()))
}

async fn send_stream_video(
    bot: &Bot,
    chat: ChatId,
    path: &Path,
    caption: &str,
    browser_url: Option<&str>,
    lang: Lang,
) -> ResponseResult<()> {
    let file = InputFile::file(path);
    let kb = stream_result_kb(lang, browser_url);
    if is_video_ext(path) {
        bot.send_video(chat, file)
            .supports_streaming(true)
            .caption(caption)
            .reply_markup(kb)
            .await?;
    } else {
        bot.send_document(chat, file)
            .caption(caption)
            .reply_markup(kb)
            .await?;
    }
    Ok(())
}

/// Cek ukuran file via HTTP HEAD secara cepat (best-effort) untuk menghindari unduhan sia-sia >50 MB.
async fn head_content_length(
    http: &reqwest::Client,
    url: &str,
    cancel: &CancellationToken,
) -> Option<u64> {
    let req = http.head(url).timeout(Duration::from_secs(12));
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        r = req.send() => r.ok()?,
    };
    if !resp.status().is_success() {
        return None;
    }
    resp.headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .or_else(|| resp.content_length().filter(|&n| n > 0))
}

/// Entry point perintah `/stream <url>` dan input mode `AwaitMode::Stream`.
pub(crate) async fn start_stream(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let (clean_url, kind) = match validate_stream_url(lang, raw_url).await {
        Ok(v) => v,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {}", safe_err(&e)))
                .reply_markup(page_back_kb(3, lang))
                .await?;
            return Ok(());
        }
    };

    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        clean_url.clone(),
        t(lang, "tool.job_stream"),
        state,
    )
    .await?
    else {
        return Ok(());
    };

    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(3, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        let dir = unique_temp_dir(&cfg.download_dir, "stream", id);
        let max_bytes = cfg.max_file_bytes();

        match kind {
            StreamSourceKind::Terabox => {
                ctx.stage(None, t(lang, "stage.check_terabox"));
                ctx.edit(&tf(lang, "tool.stream_tb_checking", &[&id.to_string()]))
                    .await;
                match ctx
                    .state
                    .tiiezhu
                    .fetch_terabox_info(&clean_url, &cancel)
                    .await
                {
                    Ok(info) => {
                        let non_dir_count = info.files.iter().filter(|f| !f.is_dir).count();
                        if info.files.len() > 1 || non_dir_count > 1 {
                            let cid = ctx.state.put_terabox_stream(info.clone());
                            let (text, kb) =
                                format_terabox_stream_picker(lang, &cid, &info, max_bytes);
                            ctx.edit_with_kb(&text, kb).await;
                        } else if let Some(file) = info.files.first().filter(|f| !f.is_dir) {
                            deliver_terabox_single(&ctx, &dir, file, &info.share_url, &cancel)
                                .await;
                        } else {
                            ctx.edit_with_kb(
                                t(lang, "tool.stream_tb_empty"),
                                stream_result_kb(lang, Some(&info.share_url)),
                            )
                            .await;
                        }
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.stream_tb_failed",
                                &[&id.to_string(), &safe_err(&e)],
                            ),
                            stream_result_kb(lang, Some(&clean_url)),
                        )
                        .await;
                    }
                }
            }
            StreamSourceKind::UcDrive => {
                ctx.stage(None, t(lang, "ucdrive.stage_check"));
                ctx.edit(&tf(lang, "ucdrive.stream_checking", &[&id.to_string()]))
                    .await;
                match ucdrive::resolve_share(&clean_url, &cancel).await {
                    Ok(share) => {
                        let videos = ucdrive::select_video_files(&share.files);
                        if videos.is_empty() {
                            ctx.edit_with_kb(
                                t(lang, "ucdrive.err_no_video"),
                                stream_result_kb(lang, Some(&share.target.share_url)),
                            )
                            .await;
                        } else if videos.len() > 1 {
                            let cid = ucdrive::put_cached_share(share.clone(), videos.clone(), uid);
                            let (text, kb) = format_ucdrive_stream_picker(
                                lang, &cid, &share, &videos, max_bytes,
                            );
                            ctx.edit_with_kb(&text, kb).await;
                        } else {
                            deliver_ucdrive_single(&ctx, &dir, &share, &videos[0], &cancel).await;
                        }
                    }
                    Err(e) => {
                        if e.downcast_ref::<OmnigetError>().is_some() {
                            ctx.edit_with_kb(
                                &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                                page_back_kb(3, lang),
                            )
                            .await;
                        } else {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.stream_tb_failed",
                                    &[&id.to_string(), &ucdrive::localize_err(lang, &e)],
                                ),
                                stream_result_kb(lang, Some(&clean_url)),
                            )
                            .await;
                        }
                    }
                }
            }
            StreamSourceKind::DirectVideo => {
                let filename = filename_from_url(&clean_url);
                ctx.stage(Some(filename.clone()), t(lang, "stage.check_video"));
                ctx.edit(&tf(
                    lang,
                    "tool.stream_check_size",
                    &[&id.to_string(), &truncate(&filename, 60)],
                ))
                .await;

                let head_size = head_content_length(&ctx.state.http, &clean_url, &cancel).await;
                match decide_stream_delivery(head_size, max_bytes, Some(&clean_url), &clean_url) {
                    StreamDeliveryPlan::BrowserOnly {
                        browser_url,
                        size_bytes,
                        max_mb,
                    } => {
                        ctx.edit_with_kb(
                            &format_browser_only_text(lang, &filename, size_bytes, max_mb),
                            stream_result_kb(lang, Some(&browser_url)),
                        )
                        .await;
                    }
                    StreamDeliveryPlan::DownloadAndSend { browser_url } => {
                        let ext_hint = filename.rsplit_once('.').map(|(_, e)| e).unwrap_or("mp4");
                        ctx.stage(Some(filename.clone()), t(lang, "stage.dl_video"));
                        ctx.edit(&tf(
                            lang,
                            "tool.dl_plain",
                            &[&id.to_string(), &truncate(&filename, 60)],
                        ))
                        .await;

                        match ctx
                            .state
                            .tiiezhu
                            .download_media_to_dir(
                                &clean_url,
                                &dir,
                                &filename,
                                ext_hint,
                                max_bytes,
                                cfg.job_timeout_secs,
                                &cancel,
                            )
                            .await
                        {
                            Ok((path, actual_size, _)) => {
                                let sz = fmt_bytes(actual_size);
                                ctx.stage(None, t(lang, "stage.send_video"));
                                ctx.edit(&tf(lang, "tool.send_video", &[&id.to_string(), &sz]))
                                    .await;
                                let caption = truncate(
                                    &tf(lang, "tool.stream_caption", &[&filename, &sz]),
                                    1020,
                                );
                                match send_stream_video(
                                    &ctx.bot,
                                    ctx.chat,
                                    &path,
                                    &caption,
                                    browser_url.as_deref(),
                                    lang,
                                )
                                .await
                                {
                                    Ok(()) => {
                                        ctx.edit_with_kb(
                                            &tf(
                                                lang,
                                                "tool.done_sent",
                                                &[&id.to_string(), &truncate(&filename, 60), &sz],
                                            ),
                                            stream_result_kb(lang, browser_url.as_deref()),
                                        )
                                        .await;
                                    }
                                    Err(e) => {
                                        ctx.edit_with_kb(
                                            &tf(
                                                lang,
                                                "tool.send_video_failed",
                                                &[&id.to_string(), &safe_err(&e)],
                                            ),
                                            stream_result_kb(lang, browser_url.as_deref()),
                                        )
                                        .await;
                                    }
                                }
                            }
                            Err(e) => {
                                if e.to_string().contains("melebihi batas") {
                                    ctx.edit_with_kb(
                                        &tf(
                                            lang,
                                            "tool.stream_over_limit",
                                            &[&truncate(&filename, 80), &safe_err(&e)],
                                        ),
                                        stream_result_kb(lang, Some(&clean_url)),
                                    )
                                    .await;
                                } else {
                                    ctx.edit_with_kb(
                                        &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                                        stream_result_kb(lang, Some(&clean_url)),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }
            }
            StreamSourceKind::WebVideo => {
                handle_web_video_stream(&ctx, &dir, &clean_url, &cancel).await;
            }
        }

        cleanup(None, &dir).await;
    });

    Ok(())
}

pub(crate) async fn start_ucdrive_stream_file(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    share: UcDriveShare,
    videos: Vec<UcDriveFile>,
    file_idx: usize,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some(file) = videos.get(file_idx).cloned() else {
        bot.send_message(chat, t(lang, "ucdrive.file_not_found"))
            .reply_markup(page_back_kb(3, lang))
            .await?;
        return Ok(());
    };

    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        file.filename.clone(),
        t(lang, "ucdrive.job_stream"),
        state,
    )
    .await?
    else {
        return Ok(());
    };

    tokio::spawn(async move {
        let _guard = guard;
        let id = ctx.job_id;
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(3, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        let dir = unique_temp_dir(&ctx.state.config.download_dir, "stream_uc", id);
        deliver_ucdrive_single(&ctx, &dir, &share, &file, &cancel).await;
        cleanup(None, &dir).await;
    });

    Ok(())
}

async fn deliver_ucdrive_single(
    ctx: &crate::JobCtx,
    dir: &Path,
    share: &UcDriveShare,
    file: &UcDriveFile,
    cancel: &CancellationToken,
) {
    let lang = ctx.state.lang(ctx.uid);
    let (id, cfg) = (ctx.job_id, &ctx.state.config);
    let max_bytes = cfg.max_file_bytes();
    let share_url = share.target.share_url.as_str();

    ctx.stage(Some(file.filename.clone()), t(lang, "ucdrive.stage_check"));
    let play = match ucdrive::resolve_video_play_url(share, file, cancel).await {
        Ok(p) => p,
        Err(e) => {
            if e.downcast_ref::<OmnigetError>().is_some() {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    page_back_kb(3, lang),
                )
                .await;
            } else {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.stream_tb_failed",
                        &[&id.to_string(), &ucdrive::localize_err(lang, &e)],
                    ),
                    stream_result_kb(lang, Some(share_url)),
                )
                .await;
            }
            return;
        }
    };

    let effective_size = if play.size_bytes > 0 {
        Some(play.size_bytes)
    } else if file.size_bytes > 0 {
        Some(file.size_bytes)
    } else {
        None
    };

    match decide_stream_delivery(effective_size, max_bytes, Some(&play.url), share_url) {
        StreamDeliveryPlan::BrowserOnly {
            browser_url,
            size_bytes,
            max_mb,
        } => {
            ctx.edit_with_kb(
                &format_browser_only_text(lang, &file.filename, size_bytes, max_mb),
                stream_result_kb(lang, Some(&browser_url)),
            )
            .await;
        }
        StreamDeliveryPlan::DownloadAndSend { browser_url } => {
            let play_btn_url = browser_url.as_deref().unwrap_or(share_url);
            ctx.stage(Some(file.filename.clone()), t(lang, "stage.dl_video"));
            ctx.edit(&tf(
                lang,
                "tool.dl_plain",
                &[&id.to_string(), &truncate(&file.filename, 60)],
            ))
            .await;

            match ucdrive::download_resolved_video(
                share,
                file,
                &play,
                dir,
                max_bytes,
                cfg.job_timeout_secs,
                cancel,
            )
            .await
            {
                Ok(dl) => {
                    let actual_sz = fmt_bytes(dl.size);
                    ctx.stage(None, t(lang, "stage.send_video"));
                    ctx.edit(&tf(lang, "tool.send_video", &[&id.to_string(), &actual_sz]))
                        .await;
                    let note =
                        ucdrive::preview_note(lang, dl.duration_secs, dl.is_preview_truncated);
                    let raw_cap = format!(
                        "{}{}",
                        tf(lang, "tool.stream_caption", &[&dl.title, &actual_sz]),
                        note
                    );
                    let caption = truncate(&raw_cap, 1020);
                    match send_stream_video(
                        &ctx.bot,
                        ctx.chat,
                        &dl.file_path,
                        &caption,
                        Some(play_btn_url),
                        lang,
                    )
                    .await
                    {
                        Ok(()) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.done_sent",
                                    &[&id.to_string(), &truncate(&dl.title, 60), &actual_sz],
                                ),
                                stream_result_kb(lang, Some(play_btn_url)),
                            )
                            .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.send_video_failed",
                                    &[&id.to_string(), &safe_err(&e)],
                                ),
                                stream_result_kb(lang, Some(play_btn_url)),
                            )
                            .await;
                        }
                    }
                }
                Err(e) => {
                    if e.downcast_ref::<OmnigetError>().is_some() {
                        ctx.edit_with_kb(
                            &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                            page_back_kb(3, lang),
                        )
                        .await;
                    } else if e.to_string().contains("melebihi batas") {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.stream_over_limit",
                                &[&truncate(&file.filename, 80), &safe_err(&e)],
                            ),
                            stream_result_kb(lang, Some(play_btn_url)),
                        )
                        .await;
                    } else {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.stream_tb_failed",
                                &[&id.to_string(), &ucdrive::localize_err(lang, &e)],
                            ),
                            stream_result_kb(lang, Some(play_btn_url)),
                        )
                        .await;
                    }
                }
            }
        }
    }
}

/// Handler saat pengguna memilih salah satu file dari tautan Terabox multi-file (`sttb:<cid>:<idx>`).
pub(crate) async fn start_terabox_stream_file(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    info: TeraboxInfo,
    file_idx: usize,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some(file) = info.files.get(file_idx).cloned() else {
        bot.send_message(chat, t(lang, "tool.stream_tb_not_found"))
            .reply_markup(page_back_kb(3, lang))
            .await?;
        return Ok(());
    };
    if file.is_dir {
        bot.send_message(chat, t(lang, "tool.stream_tb_is_folder"))
            .reply_markup(stream_result_kb(lang, Some(&info.share_url)))
            .await?;
        return Ok(());
    }

    let max_bytes = state.config.max_file_bytes();
    if let StreamDeliveryPlan::BrowserOnly {
        browser_url,
        size_bytes,
        max_mb,
    } = decide_stream_delivery(
        Some(file.size_bytes),
        max_bytes,
        file.dlink.as_deref(),
        &info.share_url,
    ) {
        bot.send_message(
            chat,
            format_browser_only_text(lang, &file.filename, size_bytes, max_mb),
        )
        .reply_markup(stream_result_kb(lang, Some(&browser_url)))
        .await?;
        return Ok(());
    }

    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        file.filename.clone(),
        t(lang, "tool.job_terabox_stream"),
        state,
    )
    .await?
    else {
        return Ok(());
    };

    tokio::spawn(async move {
        let _guard = guard;
        let id = ctx.job_id;
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(3, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        let dir = unique_temp_dir(&ctx.state.config.download_dir, "stream_tb", id);
        deliver_terabox_single(&ctx, &dir, &file, &info.share_url, &cancel).await;
        cleanup(None, &dir).await;
    });

    Ok(())
}

async fn deliver_terabox_single(
    ctx: &crate::JobCtx,
    dir: &Path,
    file: &TeraboxFile,
    share_url: &str,
    cancel: &CancellationToken,
) {
    let lang = ctx.state.lang(ctx.uid);
    let (id, cfg) = (ctx.job_id, &ctx.state.config);
    let max_bytes = cfg.max_file_bytes();
    let plan = decide_stream_delivery(
        (file.size_bytes > 0).then_some(file.size_bytes),
        max_bytes,
        file.dlink.as_deref(),
        share_url,
    );

    match plan {
        StreamDeliveryPlan::BrowserOnly {
            browser_url,
            size_bytes,
            max_mb,
        } => {
            ctx.edit_with_kb(
                &format_browser_only_text(lang, &file.filename, size_bytes, max_mb),
                stream_result_kb(lang, Some(&browser_url)),
            )
            .await;
        }
        StreamDeliveryPlan::DownloadAndSend { browser_url } => {
            let Some(ref dlink) = file.dlink else {
                let sz_label = fmt_bytes(file.size_bytes);
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.stream_tb_no_dlink",
                        &[&truncate(&file.filename, 100), &sz_label],
                    ),
                    stream_result_kb(lang, Some(share_url)),
                )
                .await;
                return;
            };
            let play_btn_url = browser_url.as_deref().unwrap_or(share_url);
            let sz_label = fmt_bytes(file.size_bytes);
            ctx.stage(Some(file.filename.clone()), t(lang, "stage.dl_terabox"));
            ctx.edit(&tf(
                lang,
                "tool.tb_downloading",
                &[&id.to_string(), &truncate(&file.filename, 60), &sz_label],
            ))
            .await;

            let ext_hint = file
                .filename
                .rsplit_once('.')
                .map(|(_, e)| e)
                .unwrap_or("mp4");
            match ctx
                .state
                .tiiezhu
                .download_media_to_dir(
                    dlink,
                    dir,
                    &file.filename,
                    ext_hint,
                    max_bytes,
                    cfg.job_timeout_secs,
                    cancel,
                )
                .await
            {
                Ok((path, actual_size, _)) => {
                    let actual_sz = fmt_bytes(actual_size);
                    ctx.stage(None, t(lang, "stage.send_video"));
                    ctx.edit(&tf(lang, "tool.send_video", &[&id.to_string(), &actual_sz]))
                        .await;
                    let caption = truncate(
                        &tf(lang, "tool.stream_caption", &[&file.filename, &actual_sz]),
                        1020,
                    );
                    match send_stream_video(
                        &ctx.bot,
                        ctx.chat,
                        &path,
                        &caption,
                        Some(play_btn_url),
                        lang,
                    )
                    .await
                    {
                        Ok(()) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.done_sent",
                                    &[&id.to_string(), &truncate(&file.filename, 60), &actual_sz],
                                ),
                                stream_result_kb(lang, Some(play_btn_url)),
                            )
                            .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.send_video_failed",
                                    &[&id.to_string(), &safe_err(&e)],
                                ),
                                stream_result_kb(lang, Some(play_btn_url)),
                            )
                            .await;
                        }
                    }
                }
                Err(e) => {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "tool.stream_tb_dl_failed",
                            &[&truncate(&file.filename, 80), &sz_label, &safe_err(&e)],
                        ),
                        stream_result_kb(lang, Some(play_btn_url)),
                    )
                    .await;
                }
            }
        }
    }
}

async fn handle_web_video_stream(
    ctx: &crate::JobCtx,
    dir: &Path,
    url: &str,
    cancel: &CancellationToken,
) {
    let lang = ctx.state.lang(ctx.uid);
    let (id, cfg) = (ctx.job_id, &ctx.state.config);
    let max_bytes = cfg.max_file_bytes();

    ctx.stage(None, t(lang, "stage.analyze_video"));
    ctx.edit(&tf(lang, "tool.stream_analyzing", &[&id.to_string()]))
        .await;

    // 1. Coba probe via yt-dlp terlebih dahulu (mendukung YouTube, halaman video web/UC, dll.)
    match omniget::probe_ytdlp_stream_json(&cfg.ytdlp_bin, url, max_bytes, cancel).await {
        Ok(json) => {
            if let Ok(probe) = parse_ytdlp_stream_json(&json) {
                let plan = decide_stream_delivery(
                    probe.filesize,
                    max_bytes,
                    probe.direct_url.as_deref(),
                    url,
                );
                match plan {
                    StreamDeliveryPlan::BrowserOnly {
                        browser_url,
                        size_bytes,
                        max_mb,
                    } => {
                        ctx.edit_with_kb(
                            &format_browser_only_text(lang, &probe.title, size_bytes, max_mb),
                            stream_result_kb(lang, Some(&browser_url)),
                        )
                        .await;
                        return;
                    }
                    StreamDeliveryPlan::DownloadAndSend { browser_url } => {
                        let play_btn_url = browser_url.as_deref().unwrap_or(url);
                        ctx.stage(Some(probe.title.clone()), t(lang, "stage.dl_video"));
                        ctx.edit(&tf(
                            lang,
                            "tool.dl_plain",
                            &[&id.to_string(), &truncate(&probe.title, 70)],
                        ))
                        .await;

                        match omniget::run_ytdlp_stream_download(
                            &cfg.ytdlp_bin,
                            &cfg.ffmpeg_bin,
                            url,
                            dir,
                            max_bytes,
                            cfg.job_timeout_secs,
                            cancel,
                        )
                        .await
                        {
                            Ok((path, size)) => {
                                if size > max_bytes {
                                    ctx.edit_with_kb(
                                        &format_browser_only_text(
                                            lang,
                                            &probe.title,
                                            size,
                                            cfg.max_file_mb,
                                        ),
                                        stream_result_kb(lang, Some(play_btn_url)),
                                    )
                                    .await;
                                    return;
                                }
                                let sz = fmt_bytes(size);
                                ctx.stage(None, t(lang, "stage.send_video"));
                                ctx.edit(&tf(lang, "tool.send_video", &[&id.to_string(), &sz]))
                                    .await;
                                let caption = truncate(
                                    &tf(lang, "tool.stream_caption", &[&probe.title, &sz]),
                                    1020,
                                );
                                match send_stream_video(
                                    &ctx.bot,
                                    ctx.chat,
                                    &path,
                                    &caption,
                                    Some(play_btn_url),
                                    lang,
                                )
                                .await
                                {
                                    Ok(()) => {
                                        ctx.edit_with_kb(
                                            &tf(
                                                lang,
                                                "tool.done_sent",
                                                &[
                                                    &id.to_string(),
                                                    &truncate(&probe.title, 60),
                                                    &sz,
                                                ],
                                            ),
                                            stream_result_kb(lang, Some(play_btn_url)),
                                        )
                                        .await;
                                    }
                                    Err(e) => {
                                        ctx.edit_with_kb(
                                            &tf(
                                                lang,
                                                "tool.send_video_failed",
                                                &[&id.to_string(), &safe_err(&e)],
                                            ),
                                            stream_result_kb(lang, Some(play_btn_url)),
                                        )
                                        .await;
                                    }
                                }
                                return;
                            }
                            Err(e) => {
                                if e.downcast_ref::<OmnigetError>().is_some() {
                                    ctx.edit_with_kb(
                                        &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                                        page_back_kb(3, lang),
                                    )
                                    .await;
                                    return;
                                }
                                if e.to_string().contains("melebihi batas") {
                                    ctx.edit_with_kb(
                                        &tf(
                                            lang,
                                            "tool.stream_over_limit",
                                            &[
                                                &truncate(&probe.title, 80),
                                                &tf(
                                                    lang,
                                                    "tool.stream_too_big",
                                                    &[&cfg.max_file_mb.to_string()],
                                                ),
                                            ],
                                        ),
                                        stream_result_kb(lang, Some(play_btn_url)),
                                    )
                                    .await;
                                    return;
                                }
                                tracing::warn!(
                                    job_id = id,
                                    error = %crate::errsafe::safe_err(&e),
                                    "yt-dlp stream download gagal, fallback ke omniget"
                                );
                            }
                        }
                    }
                }
            }
        }
        Err(e) => {
            if e.downcast_ref::<OmnigetError>().is_some() {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    page_back_kb(3, lang),
                )
                .await;
                return;
            }
            tracing::warn!(job_id = id, error = %crate::errsafe::safe_err(&e), "probe yt-dlp stream gagal, mencoba omniget");
        }
    }

    // 2. Fallback ke omniget info + download.
    let info = match tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(3, lang)).await;
            return;
        }
        r = omniget::run_info(&cfg.omniget_bin, url) => r,
    } {
        Ok(i) => i,
        Err(e) => {
            if try_generic_stream_fallback(ctx, dir, url, cancel).await {
                return;
            }
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.stream_no_extract",
                    &[&id.to_string(), &safe_err(&e)],
                ),
                page_back_kb(3, lang),
            )
            .await;
            return;
        }
    };

    let title = if info.title.trim().is_empty() {
        "Video".to_string()
    } else {
        info.title.trim().to_string()
    };

    if let Some(est) = info
        .file_size_bytes
        .filter(|&b| b > max_bytes && info.format_count <= 1)
    {
        ctx.edit_with_kb(
            &format_browser_only_text(lang, &title, est, cfg.max_file_mb),
            stream_result_kb(lang, Some(url)),
        )
        .await;
        return;
    }

    ctx.stage(Some(title.clone()), t(lang, "stage.dl_video"));
    ctx.edit(&tf(
        lang,
        "tool.dl_plain",
        &[&id.to_string(), &truncate(&title, 70)],
    ))
    .await;

    let dl = omniget::run_download(
        &cfg.omniget_bin,
        url,
        Some(480),
        false,
        dir,
        cfg.job_timeout_secs,
        |_| async {},
        cancel.clone(),
    )
    .await;

    match dl {
        Ok(res) => {
            if res.size > max_bytes {
                ctx.edit_with_kb(
                    &format_browser_only_text(lang, &title, res.size, cfg.max_file_mb),
                    stream_result_kb(lang, Some(url)),
                )
                .await;
            } else {
                let sz = fmt_bytes(res.size);
                ctx.stage(None, t(lang, "stage.send_video"));
                ctx.edit(&tf(lang, "tool.send_video", &[&id.to_string(), &sz]))
                    .await;
                let caption = truncate(&tf(lang, "tool.stream_caption", &[&title, &sz]), 1020);
                match send_stream_video(
                    &ctx.bot,
                    ctx.chat,
                    &res.file_path,
                    &caption,
                    Some(url),
                    lang,
                )
                .await
                {
                    Ok(()) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.done_sent",
                                &[&id.to_string(), &truncate(&title, 60), &sz],
                            ),
                            stream_result_kb(lang, Some(url)),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.send_video_failed",
                                &[&id.to_string(), &safe_err(&e)],
                            ),
                            stream_result_kb(lang, Some(url)),
                        )
                        .await;
                    }
                }
            }
        }
        Err(e) => {
            if e.downcast_ref::<OmnigetError>().is_some() {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    page_back_kb(3, lang),
                )
                .await;
            } else if !try_generic_stream_fallback(ctx, dir, url, cancel).await {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.stream_no_extract_short",
                        &[&id.to_string(), &safe_err(&e)],
                    ),
                    stream_result_kb(lang, Some(url)),
                )
                .await;
            }
        }
    }
}

async fn try_generic_stream_fallback(
    ctx: &crate::JobCtx,
    dir: &Path,
    url: &str,
    cancel: &CancellationToken,
) -> bool {
    let lang = ctx.state.lang(ctx.uid);
    let (id, cfg) = (ctx.job_id, &ctx.state.config);
    let max_bytes = cfg.max_file_bytes();

    match crate::generic_video::download_generic_video(
        &cfg.ffmpeg_bin,
        url,
        dir,
        max_bytes,
        cfg.job_timeout_secs,
        cancel,
    )
    .await
    {
        Ok(res) => {
            let play_btn_url = if res.is_direct_browser_url {
                res.media_url.as_str()
            } else {
                url
            };
            if res.size > max_bytes {
                ctx.edit_with_kb(
                    &format_browser_only_text(lang, &res.title, res.size, cfg.max_file_mb),
                    stream_result_kb(lang, Some(play_btn_url)),
                )
                .await;
                return true;
            }
            let sz = fmt_bytes(res.size);
            ctx.stage(None, t(lang, "stage.send_video"));
            ctx.edit(&tf(lang, "tool.send_video", &[&id.to_string(), &sz]))
                .await;
            let caption = truncate(&tf(lang, "tool.stream_caption", &[&res.title, &sz]), 1020);
            match send_stream_video(
                &ctx.bot,
                ctx.chat,
                &res.file_path,
                &caption,
                Some(play_btn_url),
                lang,
            )
            .await
            {
                Ok(()) => {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "tool.done_sent",
                            &[&id.to_string(), &truncate(&res.title, 60), &sz],
                        ),
                        stream_result_kb(lang, Some(play_btn_url)),
                    )
                    .await;
                }
                Err(e) => {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "tool.send_video_failed",
                            &[&id.to_string(), &safe_err(&e)],
                        ),
                        stream_result_kb(lang, Some(play_btn_url)),
                    )
                    .await;
                }
            }
            true
        }
        Err(ge) if ge.downcast_ref::<OmnigetError>().is_some() => {
            ctx.edit_with_kb(
                &fmt_job_err(id, &ge, cfg.job_timeout_secs, lang),
                page_back_kb(3, lang),
            )
            .await;
            true
        }
        Err(ge) if ge.to_string().contains("melebihi batas") => {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.stream_over_limit",
                    &[&truncate(url, 80), &safe_err(&ge)],
                ),
                stream_result_kb(lang, Some(url)),
            )
            .await;
            true
        }
        Err(ge) => {
            tracing::warn!(
                job_id = id,
                error = %safe_err(&ge),
                "fallback ekstraktor generik stream gagal"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validate_stream_url_blocks_ssrf_targets() {
        for bad in [
            "http://127.0.0.1/video.mp4",
            "http://localhost:8080/video.mp4",
            "http://10.0.0.1/clip.webm",
            "http://192.168.1.1/movie.mkv",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/a.mp4",
        ] {
            assert!(
                validate_stream_url(Lang::Id, bad).await.is_err(),
                "SSRF target harus ditolak: {bad}"
            );
        }
    }

    #[test]
    fn classify_stream_url_detects_ucdrive_and_builds_picker() {
        for url in [
            "https://uc-share.com/s/b0377b080e864?la=id",
            "https://drive.ucweb.com/s/b0377b080e864",
            "https://drive.uc.cn/s/AbCd1234EfGh",
        ] {
            let (_, kind) = classify_stream_url(Lang::Id, url).unwrap();
            assert_eq!(kind, StreamSourceKind::UcDrive);
        }
        assert!(classify_stream_url(Lang::Id, "https://uc-share.com/home").is_err());

        let target = ucdrive::parse_ucdrive_url("https://uc-share.com/s/b0377b080e864").unwrap();
        let share = UcDriveShare {
            target,
            title: "Folder Contoh".into(),
            stoken: "tok".into(),
            files: vec![],
        };
        let videos = vec![
            UcDriveFile {
                fid: "f1".into(),
                share_fid_token: "t1".into(),
                filename: "4.mp4".into(),
                size_bytes: 12_612_042,
                duration_secs: 88,
                format_type: "video/mp4".into(),
                obj_category: "video".into(),
                thumbnail_url: None,
                is_dir: false,
            },
            UcDriveFile {
                fid: "f2".into(),
                share_fid_token: "t2".into(),
                filename: "10.mp4".into(),
                size_bytes: 41_960_557,
                duration_secs: 87,
                format_type: "video/mp4".into(),
                obj_category: "video".into(),
                thumbnail_url: None,
                is_dir: false,
            },
        ];
        let (text, kb) =
            format_ucdrive_stream_picker(Lang::Id, "abcd1234", &share, &videos, 50 * 1024 * 1024);
        assert!(text.contains("4.mp4"));
        assert!(text.contains("10.mp4"));
        let has_cb = kb.inline_keyboard.iter().flatten().any(|b| {
            matches!(
                &b.kind,
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d)
                    if d == "ucd:s:abcd1234:0"
            )
        });
        assert!(has_cb, "tombol callback ucd:s:abcd1234:0 wajib ada");
    }
}
