//! Handler fitur tambahan bot Free Tools (migrasi penuh ke Tiiezhu API + helper
//! lokal `yt-dlp`/publik dengan SSRF guard, tanpa ketergantungan Nexa).

use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use teloxide::net::Download;
use teloxide::payloads::{
    EditMessageTextSetters, SendAnimationSetters, SendAudioSetters, SendDocumentSetters,
    SendMessageSetters, SendPhotoSetters, SendVideoSetters,
};
use teloxide::prelude::*;
use teloxide::types::{
    ChatFullInfo, ChatFullInfoKind, ChatFullInfoPublicKind, ChatMemberKind, FileId,
    InlineKeyboardButton, InlineKeyboardMarkup, InputFile, InputMedia, InputMediaPhoto, MessageId,
    Recipient, UserId,
};

use crate::canvas;
use crate::channel::ChannelDest;
use crate::i18n::{t, tf, Lang};
use crate::omniget::{self, CancellationToken};
use crate::tempmail::{
    is_valid_tempmail_restore_address, TempMailbox, TEMPMAIL_DEFAULT_DOMAIN, TEMPMAIL_DOMAINS,
    TEMPMAIL_MAX_PER_USER,
};
use crate::tiiezhu::{
    self, CanvasKind, GamePlatform, InstagramStory, PlaylistInfo, PlaylistTrack, ProfileMediaItem,
    PublicProfile, SearchResult, SocialPlatform, SsDevice, TELEGRAM_MAX_TEXT_CHARS,
};
use crate::tiiezhu_v14::{
    self, AudioStickerOutput, CekAiSlopResult, GoogleSearchResult, MlbbProfileResponse,
    ObfuscateLuaOutput, RemoveBgOutcome, RemoveBgSource, RobloxPresence, RobloxProfileResponse,
    TempMailInboxResponse, UtilCodecResponse, UtilColorResponse, UtilHashResponse,
    UtilJsonResponse, UtilPasswordResponse, UtilTextResponse, UtilTimestampResponse,
    UtilUuidResponse, V131ImageOutput,
};
use crate::tools::{self, AmPresetCatalogItem};
use crate::{
    begin_job, cleanup, fmt_bytes, fmt_job_err, send_media, start_dl, truncate, unique_temp_dir,
    AppState, DlReq, TELEGRAM_PHOTO_MAX_BYTES,
};

const PLAYLIST_PAGE_SIZE: usize = 5;
const PRESET_PAGE_SIZE: usize = 5;
const TELEGRAM_GETFILE_MAX_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageToolKind {
    RemoveBg,
    Hd(Option<u8>),
    /// v70: Cepat 2x tanpa AI (detik-semenit), kualitas standar.
    HdFast,
}

impl ImageToolKind {
    pub(crate) fn label(self, lang: Lang) -> String {
        match self {
            Self::RemoveBg => t(lang, "tool.label_removebg").into(),
            Self::Hd(Some(r)) => tf(lang, "tool.label_hd_x", &[&r.to_string()]),
            Self::Hd(None) => t(lang, "tool.label_hd").into(),
            Self::HdFast => t(lang, "tool.label_hd_fast").into(),
        }
    }
}

/// Tombol kembali ke Menu Utama (v51: menu kini satu halaman grup, jadi
/// tombol "⬅️ Halaman N" dihapus — semua call site kembali ke 🏠 Menu Utama.
/// Parameter `page` dipertahankan supaya ~200 call site tidak perlu diubah;
/// nilainya tidak lagi dipakai).
pub(crate) fn page_back_kb(_page: u8, lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.home"),
        "menu:p1",
    )]])
}

pub(crate) fn findpreset_prompt_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            t(lang, "tool.findpreset_popular"),
            "fp:pop",
        )],
        vec![
            InlineKeyboardButton::callback(
                format!("⬅️ {}", t(lang, "menu.group.foto")),
                "menu:g:foto",
            ),
            InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
        ],
    ])
}

/// Extracts `(FileId, size, filename, ext)` from any media message supported by `/upload`
/// (photo, video, audio, or document).
pub(crate) fn extract_upload_file(msg: &Message) -> Option<(FileId, Option<u64>, String, String)> {
    if let Some(photos) = msg.photo() {
        if let Some(best) = photos.iter().max_by_key(|p| p.file.size) {
            return Some((
                best.file.id.clone(),
                Some(u64::from(best.file.size)),
                "photo.jpg".into(),
                "jpg".into(),
            ));
        }
    }
    if let Some(vid) = msg.video() {
        let name = vid.file_name.clone().unwrap_or_else(|| "video.mp4".into());
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_else(|| "mp4".into());
        return Some((
            vid.file.id.clone(),
            Some(u64::from(vid.file.size)),
            name,
            ext,
        ));
    }
    if let Some(aud) = msg.audio() {
        let name = aud.file_name.clone().unwrap_or_else(|| "audio.mp3".into());
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_else(|| "mp3".into());
        return Some((
            aud.file.id.clone(),
            Some(u64::from(aud.file.size)),
            name,
            ext,
        ));
    }
    if let Some(doc) = msg.document() {
        let name = doc.file_name.clone().unwrap_or_else(|| "file".into());
        let ext = doc
            .file_name
            .as_deref()
            .and_then(|n| n.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()))
            .unwrap_or_else(|| {
                match doc
                    .mime_type
                    .as_ref()
                    .map(|m| (m.type_().as_str(), m.subtype().as_str()))
                {
                    Some(("image", "png")) => "png".into(),
                    Some(("image", "webp")) => "webp".into(),
                    Some(("image", "jpeg" | "jpg")) => "jpg".into(),
                    Some(("video", "mp4")) => "mp4".into(),
                    Some(("audio", "mpeg" | "mp3")) => "mp3".into(),
                    Some((_, sub)) => sub.to_ascii_lowercase(),
                    None => String::new(),
                }
            });
        return Some((
            doc.file.id.clone(),
            Some(u64::from(doc.file.size)),
            name,
            ext,
        ));
    }
    None
}

/// Detects image extension from optional MIME type and filename, supporting image documents
/// sent by Telegram clients with missing or `application/octet-stream` MIME types.
pub(crate) fn detect_image_doc_ext(
    mime_type: Option<&str>,
    file_name: Option<&str>,
) -> Option<String> {
    let ext_from_name = file_name
        .and_then(|n| {
            n.rsplit_once('.')
                .map(|(_, e)| e.trim().to_ascii_lowercase())
        })
        .filter(|e| {
            matches!(
                e.as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif" | "tif" | "tiff" | "avif" | "heic"
            )
        });
    let is_image_mime = mime_type.is_some_and(|m| m.to_ascii_lowercase().starts_with("image/"));
    if !is_image_mime && ext_from_name.is_none() {
        return None;
    }
    if let Some(ext) = ext_from_name {
        return Some(if ext == "jpeg" { "jpg".into() } else { ext });
    }
    let sub = mime_type
        .and_then(|m| m.split_once('/'))
        .map(|(_, s)| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase());
    Some(match sub.as_deref() {
        Some("png") => "png".into(),
        Some("webp") => "webp".into(),
        Some("gif") => "gif".into(),
        Some("bmp") => "bmp".into(),
        Some("avif") => "avif".into(),
        _ => "jpg".into(),
    })
}

/// Extracts the best image `FileId`, file size (if reported), and extension from a message
/// containing a photo, an image document (by MIME or filename extension), or a static WebP sticker.
pub(crate) fn extract_image_file(msg: &Message) -> Option<(FileId, Option<u64>, String)> {
    if let Some(photos) = msg.photo() {
        if let Some(best) = photos
            .iter()
            .max_by_key(|p| (u64::from(p.width) * u64::from(p.height), p.file.size))
        {
            return Some((
                best.file.id.clone(),
                Some(u64::from(best.file.size)),
                "jpg".into(),
            ));
        }
    }
    if let Some(doc) = msg.document() {
        let mime_str = doc.mime_type.as_ref().map(|m| m.essence_str());
        if let Some(ext) = detect_image_doc_ext(mime_str, doc.file_name.as_deref()) {
            return Some((doc.file.id.clone(), Some(u64::from(doc.file.size)), ext));
        }
    }
    if let Some(sticker) = msg.sticker() {
        if !sticker.is_animated() && !sticker.is_video() {
            return Some((
                sticker.file.id.clone(),
                Some(u64::from(sticker.file.size)),
                "webp".into(),
            ));
        }
    }
    None
}

/// Efek perubahan suara /voicefx (v36, no. 100).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceFxEffect {
    /// 0.5x - lebih lambat & rendah.
    Half,
    /// 1.5x - lebih cepat & tinggi.
    OneHalf,
    /// 2x - dua kali cepat.
    Double,
    /// Chipmunk - pitch naik tanpa ubah durasi banyak.
    Chipmunk,
}

impl VoiceFxEffect {
    /// Dari argumen perintah (`0.5x`, `1.5x`, `2x`, `chipmunk`, + alias).
    pub fn from_arg(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0.5x" | "0.5" | "half" | "slow" | "lambat" => Some(Self::Half),
            "1.5x" | "1.5" | "onehalf" | "fast" | "cepat" => Some(Self::OneHalf),
            "2x" | "2" | "double" => Some(Self::Double),
            "chipmunk" | "chip" => Some(Self::Chipmunk),
            _ => None,
        }
    }

    /// Dari callback `vfx:<id>:<kode>` (kode pendek, stabil).
    pub fn from_callback(code: &str) -> Option<Self> {
        match code {
            "half" => Some(Self::Half),
            "onehalf" => Some(Self::OneHalf),
            "double" => Some(Self::Double),
            "chipmunk" => Some(Self::Chipmunk),
            _ => None,
        }
    }

    /// Kode pendek untuk callback.
    pub fn code(self) -> &'static str {
        match self {
            Self::Half => "half",
            Self::OneHalf => "onehalf",
            Self::Double => "double",
            Self::Chipmunk => "chipmunk",
        }
    }

    /// Label tampil (dipakai caption hasil).
    pub fn label(self) -> &'static str {
        match self {
            Self::Half => "0.5x",
            Self::OneHalf => "1.5x",
            Self::Double => "2x",
            Self::Chipmunk => "chipmunk",
        }
    }
}

/// Parse argumen /voicefx: `Some(efek)` bila valid, `None` bila kosong
/// atau tidak dikenal (pemanggil menampilkan pemilih efek).
pub fn parse_voicefx_effect(arg: Option<&str>) -> Option<VoiceFxEffect> {
    arg.and_then(VoiceFxEffect::from_arg)
}

/// Keyboard pemilih efek suara untuk rekaman tertunda (v36).
pub(crate) fn voicefx_picker_kb(lang: Lang, id: &str) -> InlineKeyboardMarkup {
    let btn = |label: &str, effect: VoiceFxEffect| {
        InlineKeyboardButton::callback(label, format!("vfx:{id}:{}", effect.code()))
    };
    InlineKeyboardMarkup::new(vec![
        vec![
            btn("0.5x", VoiceFxEffect::Half),
            btn("1.5x", VoiceFxEffect::OneHalf),
        ],
        vec![
            btn("2x", VoiceFxEffect::Double),
            btn("Chipmunk", VoiceFxEffect::Chipmunk),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "menu.btn.home"),
            "menu:main",
        )],
    ])
}

/// Ekstrak `(FileId, size, nama, ext)` dari rekaman suara (voice) atau
/// audio biasa (v36, /voicefx). `extract_upload_file` tidak menangani
/// voice (ogg/opus), jadi ada ekstraktor sendiri.
pub(crate) fn extract_voice_file(msg: &Message) -> Option<(FileId, Option<u64>, String, String)> {
    if let Some(voice) = msg.voice() {
        return Some((
            voice.file.id.clone(),
            Some(u64::from(voice.file.size)),
            "voice.ogg".into(),
            "ogg".into(),
        ));
    }
    if let Some(aud) = msg.audio() {
        let name = aud.file_name.clone().unwrap_or_else(|| "audio.mp3".into());
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_else(|| "mp3".into());
        return Some((
            aud.file.id.clone(),
            Some(u64::from(aud.file.size)),
            name,
            ext,
        ));
    }
    None
}

// ============================================================================
// 1. /play <judul> & /cari <judul> (langsung via yt-dlp / OmniGet)
// ============================================================================

pub(crate) async fn start_play(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_query: &str,
    fallback_url: Option<String>,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let query = match tiiezhu::validate_query(raw_query) {
        Ok(q) => q,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                .reply_markup(page_back_kb(1, lang))
                .await?;
            return Ok(());
        }
    };

    // Jika dipanggil dengan URL YouTube langsung (dari /cari atau /playlist), unduh audio langsung.
    if let Some(ref url) = fallback_url {
        let lower = url.to_ascii_lowercase();
        if lower.contains("youtube.com/") || lower.contains("youtu.be/") {
            return start_dl(
                bot,
                chat,
                uid,
                url,
                DlReq {
                    quality: None,
                    audio_only: true,
                },
                state,
            )
            .await;
        }
    }

    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        query.clone(),
        t(lang, "tool.job_play"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(1, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.search_mp3"));
        ctx.edit(&tf(
            lang,
            "tool.play_searching",
            &[&id.to_string(), &format!("\"{}\"", truncate(&query, 70))],
        ))
        .await;

        // Ambil metadata cepat dari hasil pertama YouTube bila tersedia.
        let meta = ctx
            .state
            .tiiezhu
            .search_youtube(&query, 1, &cancel)
            .await
            .ok()
            .and_then(|mut v| v.drain(..).next());

        if cancel.is_cancelled() {
            ctx.edit_with_kb(
                &tf(lang, "job.cancelled", &[&id.to_string()]),
                page_back_kb(1, lang),
            )
            .await;
            return;
        }

        let dir = unique_temp_dir(&cfg.download_dir, "play", id);
        let search_expr = format!("{query} official audio");
        match omniget::run_ytdlp_audio_search(
            &cfg.ytdlp_bin,
            &cfg.ffmpeg_bin,
            &search_expr,
            &dir,
            cfg.job_timeout_secs,
            &cancel,
        )
        .await
        {
            Ok(path) => {
                let size = tokio::fs::metadata(&path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                if size == 0 {
                    ctx.edit_with_kb(
                        &tf(lang, "job.music_audio_empty", &[&id.to_string()]),
                        page_back_kb(1, lang),
                    )
                    .await;
                } else if size > cfg.max_file_bytes() {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.file_too_big",
                            &[
                                &id.to_string(),
                                &format!("{:.1}", size as f64 / 1_048_576.0),
                                &cfg.max_file_mb.to_string(),
                            ],
                        ),
                        page_back_kb(1, lang),
                    )
                    .await;
                } else {
                    let sz = fmt_bytes(size);
                    let title = meta
                        .as_ref()
                        .map(|m| m.title.clone())
                        .unwrap_or_else(|| query.clone());
                    let performer = meta.as_ref().map(|m| m.channel.clone()).unwrap_or_default();
                    let dur_line = meta
                        .as_ref()
                        .filter(|m| m.duration != "?")
                        .map(|m| tf(lang, "tool.duration_line", &[&m.duration]))
                        .unwrap_or_default();
                    let display = if performer.is_empty() {
                        title.clone()
                    } else {
                        format!("{performer} - {title}")
                    };
                    ctx.stage(Some(display.clone()), t(lang, "stage.send_audio"));
                    ctx.edit(&tf(lang, "tool.send_audio_msg", &[&id.to_string(), &sz]))
                        .await;

                    let caption = truncate(
                        &tf(lang, "tool.play_caption", &[&display, &dur_line, &sz]),
                        1020,
                    );
                    let mut req = ctx
                        .bot
                        .send_audio(ctx.chat, InputFile::file(&path))
                        .title(title)
                        .caption(caption);
                    if !performer.is_empty() {
                        req = req.performer(performer);
                    }
                    match req.await {
                        Ok(_) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.music_done",
                                    &[&id.to_string(), &truncate(&display, 65), &sz],
                                ),
                                page_back_kb(1, lang),
                            )
                            .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.send_audio_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                ),
                                page_back_kb(1, lang),
                            )
                            .await;
                        }
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    page_back_kb(1, lang),
                )
                .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

pub(crate) async fn start_cari(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_query: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let query = match tiiezhu::validate_query(raw_query) {
        Ok(q) => q,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                .reply_markup(page_back_kb(1, lang))
                .await?;
            return Ok(());
        }
    };
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(
            chat,
            tf(lang, "tool.searching_yt", &[&truncate(&query, 70)]),
        )
        .await?;

    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.search_youtube(&query, 5, &cancel).await {
            Ok(mut items) => {
                items.truncate(5);
                let cache_id = state.put_search(items.clone());
                let (text, kb) = format_search_results(lang, &query, &cache_id, &items);
                let _ = bot
                    .edit_message_text(chat, status.id, text)
                    .reply_markup(kb)
                    .await;
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        tf(lang, "tool.search_failed", &[&crate::errsafe::safe_err(&e)]),
                    )
                    .reply_markup(page_back_kb(1, lang))
                    .await;
            }
        }
    });
    Ok(())
}

fn format_search_results(
    lang: Lang,
    query: &str,
    cache_id: &str,
    items: &[SearchResult],
) -> (String, InlineKeyboardMarkup) {
    let mut lines = vec![tf(lang, "tool.search_title", &[&truncate(query, 60)])];
    let mut rows = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let n = i + 1;
        let ch = if item.channel.is_empty() {
            String::new()
        } else {
            format!(" — {}", truncate(&item.channel, 30))
        };
        lines.push(format!(
            "{n}. {}{ch} ({})",
            truncate(&item.title, 70),
            item.duration
        ));
        rows.push(vec![
            InlineKeyboardButton::callback(
                tf(lang, "tool.search_mp3_btn", &[&n.to_string()]),
                format!("cari:a:{cache_id}:{i}"),
            ),
            InlineKeyboardButton::callback(
                tf(lang, "tool.search_video_btn", &[&n.to_string()]),
                format!("cari:v:{cache_id}:{i}"),
            ),
        ]);
    }
    rows.push(vec![
        InlineKeyboardButton::callback(
            format!("⬅️ {}", t(lang, "menu.group.musik")),
            "menu:g:musik",
        ),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);
    lines.push(t(lang, "tool.search_pick").into());
    (lines.join("\n"), InlineKeyboardMarkup::new(rows))
}

pub(crate) async fn start_cari_video(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    item: SearchResult,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    start_dl(
        bot,
        chat,
        uid,
        &item.url,
        DlReq {
            quality: Some(720),
            audio_only: false,
        },
        state,
    )
    .await
}

// ============================================================================
// 2. /playlist <url>
// ============================================================================

pub(crate) async fn start_playlist(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if let Err(e) = tiiezhu::detect_playlist_source(raw_url) {
        bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
            .reply_markup(page_back_kb(1, lang))
            .await?;
        return Ok(());
    }
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let url = raw_url.trim().to_string();
    let status = bot
        .send_message(chat, t(lang, "tool.playlist_loading"))
        .await?;

    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.fetch_playlist(&url, &cancel).await {
            Ok(info) => {
                let cache_id = state.put_playlist(info.clone());
                let (text, kb) = format_playlist_page(lang, &cache_id, &info, 0);
                let _ = bot
                    .edit_message_text(chat, status.id, text)
                    .reply_markup(kb)
                    .await;
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        tf(
                            lang,
                            "tool.playlist_failed",
                            &[&crate::errsafe::safe_err(&e)],
                        ),
                    )
                    .reply_markup(page_back_kb(1, lang))
                    .await;
            }
        }
    });
    Ok(())
}

pub(crate) fn format_playlist_page(
    lang: Lang,
    cache_id: &str,
    info: &PlaylistInfo,
    page: usize,
) -> (String, InlineKeyboardMarkup) {
    let total = info.tracks.len();
    let total_pages = total.div_ceil(PLAYLIST_PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * PLAYLIST_PAGE_SIZE;
    let end = (start + PLAYLIST_PAGE_SIZE).min(total);

    let mut lines = vec![tf(
        lang,
        "tool.playlist_title",
        &[
            info.source.label(),
            &truncate(&info.title, 70),
            &total.to_string(),
            &(page + 1).to_string(),
            &total_pages.to_string(),
        ],
    )];
    let mut rows = Vec::new();
    for (offset, track) in info.tracks[start..end].iter().enumerate() {
        let idx = start + offset;
        let label = format_track_label(track);
        let dur = track
            .duration
            .as_deref()
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        lines.push(format!("{}. {}{dur}", idx + 1, truncate(&label, 70)));
        rows.push(vec![InlineKeyboardButton::callback(
            tf(
                lang,
                "tool.playlist_track_btn",
                &[&(idx + 1).to_string(), &truncate(&label, 38)],
            ),
            format!("pl:dl:{cache_id}:{idx}"),
        )]);
    }

    if total_pages > 1 {
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(InlineKeyboardButton::callback(
                t(lang, "tool.prev"),
                format!("pl:pg:{cache_id}:{}", page - 1),
            ));
        }
        if page + 1 < total_pages {
            nav.push(InlineKeyboardButton::callback(
                t(lang, "tool.next"),
                format!("pl:pg:{cache_id}:{}", page + 1),
            ));
        }
        if !nav.is_empty() {
            rows.push(nav);
        }
    }
    rows.push(vec![
        InlineKeyboardButton::callback(
            format!("⬅️ {}", t(lang, "menu.group.musik")),
            "menu:g:musik",
        ),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);
    lines.push(t(lang, "tool.playlist_pick").into());
    (lines.join("\n"), InlineKeyboardMarkup::new(rows))
}

pub(crate) fn format_track_label(t: &PlaylistTrack) -> String {
    if t.artist.is_empty() {
        t.title.clone()
    } else {
        format!("{} - {}", t.artist, t.title)
    }
}

// ============================================================================
// 3. /pin <url|kata> — Tiiezhu API /v1/pinterest untuk URL pin langsung
// ============================================================================

pub(crate) async fn start_pin_search(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_input: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        bot.send_message(chat, t(lang, "tool.pin_invalid"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }

    if !omniget::looks_like_url(trimmed) {
        let query = match tiiezhu::validate_query(trimmed) {
            Ok(q) => q,
            Err(e) => {
                bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                    .reply_markup(page_back_kb(2, lang))
                    .await?;
                return Ok(());
            }
        };
        let Some((ctx, cancel, guard)) = begin_job(
            bot,
            chat,
            uid,
            query.clone(),
            t(lang, "tool.job_pin_search"),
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
                    ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                    return;
                }
                p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
            };
            ctx.stage(None, t(lang, "stage.search_pin"));
            ctx.edit(&tf(
                lang,
                "tool.pin_searching",
                &[&id.to_string(), &format!("\"{}\"", truncate(&query, 60))],
            ))
            .await;

            let items = match ctx.state.tiiezhu.search_pinterest(&query, &cancel).await {
                Ok(it) => it,
                Err(e) => {
                    ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), page_back_kb(2, lang))
                        .await;
                    return;
                }
            };

            let cap = cfg.max_file_bytes().min(TELEGRAM_PHOTO_MAX_BYTES);
            let mut downloaded = Vec::new();
            for item in items.iter().take(8) {
                if cancel.is_cancelled() || downloaded.len() >= 5 {
                    break;
                }
                if let Ok(img) = ctx
                    .state
                    .tiiezhu
                    .download_image_bytes(&item.image_url, cap, &cancel)
                    .await
                {
                    if matches!(img.ext.as_str(), "jpg" | "png") {
                        downloaded.push(img);
                    }
                }
            }
            if downloaded.is_empty() {
                ctx.edit_with_kb(
                    &tf(lang, "tool.pin_found_not_dl", &[&id.to_string()]),
                    page_back_kb(2, lang),
                )
                .await;
                return;
            }
            let count = downloaded.len();
            if count == 1 {
                let img = downloaded.remove(0);
                let fname = format!("pin_{id}.{}", img.ext);
                let _ = ctx
                    .bot
                    .send_photo(ctx.chat, InputFile::memory(img.bytes).file_name(fname))
                    .caption(truncate(
                        &tf(lang, "tool.pin_caption", &[&format!("Pinterest: {query}")]),
                        1020,
                    ))
                    .await;
            } else {
                let mut group = Vec::with_capacity(count);
                for (i, img) in downloaded.into_iter().enumerate() {
                    let fname = format!("pin_{id}_{i}.{}", img.ext);
                    let mut p = InputMediaPhoto::new(InputFile::memory(img.bytes).file_name(fname));
                    if i == 0 {
                        p = p.caption(truncate(
                            &tf(
                                lang,
                                "tool.pin_caption_count",
                                &[&format!("Pinterest: {query}"), &count.to_string()],
                            ),
                            1020,
                        ));
                    }
                    group.push(InputMedia::Photo(p));
                }
                let _ = ctx.bot.send_media_group(ctx.chat, group).await;
            }
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.pin_done_count",
                    &[&id.to_string(), &count.to_string()],
                ),
                page_back_kb(2, lang),
            )
            .await;
        });
        return Ok(());
    }

    let url = match crate::ssrf::validate_public_url(trimmed).await {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                format!(
                    "⚠️ {}",
                    tf(lang, "common.invalid_url", &[&crate::errsafe::safe_err(&e)])
                ),
            )
            .reply_markup(page_back_kb(2, lang))
            .await?;
            return Ok(());
        }
    };

    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, url.clone(), t(lang, "tool.job_pin"), state).await?
    else {
        return Ok(());
    };

    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.fetch_pin"));
        ctx.edit(&tf(lang, "tool.pin_fetching", &[&id.to_string()]))
            .await;

        let dir = unique_temp_dir(&cfg.download_dir, "pin", id);

        // 1. Coba Tiiezhu API /v1/pinterest?url= terlebih dahulu bila dikonfigurasi.
        if ctx.state.tiiezhu.is_configured() {
            match ctx.state.tiiezhu.resolve_pinterest(&url, &cancel).await {
                Ok(pin) => {
                    if let Some(ref vid_url) = pin.video_url {
                        if let Ok((path, size, _)) = ctx
                            .state
                            .tiiezhu
                            .download_media_to_dir(
                                vid_url,
                                &dir,
                                &pin.title,
                                "mp4",
                                cfg.max_file_bytes(),
                                cfg.job_timeout_secs,
                                &cancel,
                            )
                            .await
                        {
                            let sz = fmt_bytes(size);
                            let caption = truncate(
                                &tf(lang, "tool.pin_caption_title_size", &[&pin.title, &sz]),
                                1020,
                            );
                            if send_media(&ctx.bot, ctx.chat, &path, &caption)
                                .await
                                .is_ok()
                            {
                                ctx.edit_with_kb(
                                    &tf(lang, "job.done", &[&id.to_string(), &sz]),
                                    page_back_kb(2, lang),
                                )
                                .await;
                                cleanup(None, &dir).await;
                                return;
                            }
                        }
                    }
                    let img_target = pin
                        .original_image_url
                        .as_deref()
                        .or(pin.image_url.as_deref());
                    if let Some(img_url) = img_target {
                        let cap = cfg.max_file_bytes().min(TELEGRAM_PHOTO_MAX_BYTES);
                        if let Ok(img) = ctx
                            .state
                            .tiiezhu
                            .download_image_bytes(img_url, cap, &cancel)
                            .await
                        {
                            let sz = fmt_bytes(img.bytes.len() as u64);
                            let fname = format!("pinterest.{}", img.ext);
                            let caption = truncate(
                                &tf(lang, "tool.pin_caption_title_size", &[&pin.title, &sz]),
                                1020,
                            );
                            if ctx
                                .bot
                                .send_photo(ctx.chat, InputFile::memory(img.bytes).file_name(fname))
                                .caption(caption)
                                .await
                                .is_ok()
                            {
                                ctx.edit_with_kb(
                                    &tf(lang, "job.done", &[&id.to_string(), &sz]),
                                    page_back_kb(2, lang),
                                )
                                .await;
                                cleanup(None, &dir).await;
                                return;
                            }
                        }
                    }
                }
                Err(e) if !tiiezhu::can_fallback_after_api_err(&e) => {
                    ctx.edit_with_kb(&fmt_job_err(id, &e, 60, lang), page_back_kb(2, lang))
                        .await;
                    cleanup(None, &dir).await;
                    return;
                }
                Err(_) => {}
            }
        }

        // 2. Fallback lokal via tools::download_photos.
        match tools::download_photos(
            &ctx.state.http,
            &cfg.omniget_bin,
            &cfg.ytdlp_bin,
            &cfg.ffmpeg_bin,
            &url,
            &dir,
            cfg.max_file_bytes(),
            &cancel,
        )
        .await
        {
            Ok(batch) if !batch.files.is_empty() => {
                let path = &batch.files[0];
                let caption = truncate(&tf(lang, "tool.pin_caption", &[&batch.title]), 1020);
                match ctx
                    .bot
                    .send_photo(ctx.chat, InputFile::file(path))
                    .caption(caption)
                    .await
                {
                    Ok(_) => {
                        ctx.edit_with_kb(
                            &tf(lang, "tool.pin_done_one", &[&id.to_string()]),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.pin_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                }
            }
            Ok(_) => {
                ctx.edit_with_kb(
                    &tf(lang, "tool.pin_not_found", &[&id.to_string()]),
                    page_back_kb(2, lang),
                )
                .await;
            }
            Err(e) => {
                ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), page_back_kb(2, lang))
                    .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

// ============================================================================
// 4. Fitur v16–v20 (Tiiezhu API + fallback lokal)
// ============================================================================

pub(crate) fn format_removebg_start_notice(lang: Lang, job_id: u64, _has_poof_key: bool) -> String {
    tf(lang, "tool.removebg_start", &[&job_id.to_string()])
}

pub(crate) fn format_removebg_success(
    lang: Lang,
    job_id: u64,
    outcome: &RemoveBgOutcome,
    sz: &str,
) -> (String, String) {
    let done = tf(lang, "job.done", &[&job_id.to_string(), sz]);
    match outcome.source {
        RemoveBgSource::Poof => (tf(lang, "tool.removebg_caption", &[sz]), done),
        RemoveBgSource::BgNinja => {
            // Atribusi minimal wajib lisensi BGNinja, hanya di caption saat jalur ini dipakai.
            let reason = outcome
                .fallback_reason
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            let caption = tf(lang, "tool.removebg_caption_fb", &[&reason, sz]);
            (truncate(&caption, 1020), done)
        }
    }
}

const HD_AI_MAX_INPUT_SIDE: u32 = 1024; // v70: panel 150% vCPU, cap lebih kecil agar tidak menggantung
const HD_MAX_OUTPUT_SIDE: u32 = 4096;
const HD_AI_X4V3_TIMEOUT_SECS: u64 = 900;
const HD_AI_X4PLUS_TIMEOUT_SECS: u64 = 900;
const HD_LANCZOS_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HdAiModel {
    X4V3,
    X4Plus,
}

impl HdAiModel {
    pub(crate) const fn filename(self) -> &'static str {
        match self {
            Self::X4V3 => "realesr-general-x4v3.onnx",
            Self::X4Plus => "realesrgan-x4plus-int8.onnx",
        }
    }

    pub(crate) const fn timeout(self) -> std::time::Duration {
        match self {
            Self::X4V3 => std::time::Duration::from_secs(HD_AI_X4V3_TIMEOUT_SECS),
            Self::X4Plus => std::time::Duration::from_secs(HD_AI_X4PLUS_TIMEOUT_SECS),
        }
    }

    pub(crate) const fn engine(self) -> HdEngine {
        match self {
            Self::X4V3 => HdEngine::RealEsrganX4V3,
            Self::X4Plus => HdEngine::RealEsrganX4Plus,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HdEngine {
    RealEsrganX4V3,
    RealEsrganX4Plus,
    LanczosFallback,
}

impl HdEngine {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::RealEsrganX4V3 => "Real-ESRGAN x4v3 (AI)",
            Self::RealEsrganX4Plus => "Real-ESRGAN x4plus (AI)",
            Self::LanczosFallback => "Lanczos + Sharpen (fallback)",
        }
    }
}

pub(crate) fn select_hd_model(_dims: Option<(u32, u32)>) -> HdAiModel {
    // v70 audit live: model x4plus di panel 150% vCPU >8 menit untuk 2x.
    // Selalu model general x4v3 yang jauh lebih ringan; kualitas AI tetap,
    // batas waktu 900 detik lalu fallback Lanczos jujur.
    HdAiModel::X4V3
}

fn resolve_hd_model_path(
    model_dir: &std::path::Path,
    preferred: HdAiModel,
) -> Option<(HdAiModel, std::path::PathBuf)> {
    let primary = model_dir.join(preferred.filename());
    if primary.is_file() {
        return Some((preferred, primary));
    }
    if preferred == HdAiModel::X4Plus {
        let fast = model_dir.join(HdAiModel::X4V3.filename());
        if fast.is_file() {
            return Some((HdAiModel::X4V3, fast));
        }
    }
    None
}

pub(crate) fn ai_input_cap_filter(dims: Option<(u32, u32)>) -> Option<&'static str> {
    // shortcut: tanpa tiler di v25, kecilkan input AI >1280 px sebelum inference; upgrade bila tiler dibutuhkan
    let needs_cap = dims.is_none_or(|(w, h)| w.max(h) > HD_AI_MAX_INPUT_SIDE);
    needs_cap.then_some("scale='min(1024,iw)':'min(1024,ih)':force_original_aspect_ratio=decrease")
}

pub(crate) fn ai_postprocess_filter(
    factor: u8,
    ai_out_dims: Option<(u32, u32)>,
) -> Option<&'static str> {
    match factor {
        2 => Some(
            "scale='min(4096,iw/2)':'min(4096,ih/2)':force_original_aspect_ratio=decrease:flags=lanczos",
        ),
        3 => Some(
            "scale='min(4096,iw*3/4)':'min(4096,ih*3/4)':force_original_aspect_ratio=decrease:flags=lanczos",
        ),
        _ => {
            let exceeds_cap = ai_out_dims.is_none_or(|(w, h)| w.max(h) > HD_MAX_OUTPUT_SIDE);
            exceeds_cap.then_some(
                "scale='min(4096,iw)':'min(4096,ih)':force_original_aspect_ratio=decrease:flags=lanczos",
            )
        }
    }
}

pub(crate) fn format_hd_start_notice(lang: Lang, job_id: u64, factor: u8, fast: bool) -> String {
    tf(
        lang,
        if fast {
            "tool.hd_start_fast"
        } else {
            "tool.hd_start"
        },
        &[&job_id.to_string(), &factor.to_string()],
    )
}

/// v70: tampilkan pilihan Cepat/Maksimal untuk foto /hd (terikat pemilik).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn show_hd_choice(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    file_id: FileId,
    file_size: Option<u64>,
    ext: String,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let id = state.put_hd_pending(file_id, file_size, ext, uid);
    let kb = InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            t(lang, "tool.hd_btn_fast"),
            format!("hdchoice:fast:{id}"),
        )],
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.hd_btn_max2"),
                format!("hdchoice:max2:{id}"),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.hd_btn_max4"),
                format!("hdchoice:max4:{id}"),
            ),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "common.back_menu"),
            "menu:main",
        )],
    ]);
    bot.send_message(chat, t(lang, "tool.hd_choice"))
        .reply_markup(kb)
        .await?;
    Ok(())
}

pub(crate) fn format_hd_caption(
    lang: Lang,
    factor: u8,
    engine: HdEngine,
    sz: &str,
    fast: bool,
) -> String {
    let path = t(
        lang,
        if fast {
            "tool.hd_path_fast"
        } else {
            "tool.hd_path_max"
        },
    );
    tf(
        lang,
        "tool.hd_caption",
        &[&factor.to_string(), engine.label(), sz, path],
    )
}

async fn run_hd_cmd(
    bin: &str,
    args: &[std::ffi::OsString],
    timeout: std::time::Duration,
    cancel: &CancellationToken,
    label: &str,
    lang: Lang,
) -> anyhow::Result<()> {
    if cancel.is_cancelled() {
        return Err(omniget::OmnigetError::Cancelled.into());
    }
    let mut child = tokio::process::Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stderr_task = child
        .stderr
        .take()
        .map(|se| tokio::spawn(omniget::drain_tail(se)));
    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            if let Some(t) = stderr_task { t.abort(); }
            return Err(omniget::OmnigetError::Cancelled.into());
        }
        res = tokio::time::timeout(timeout, child.wait()) => {
            match res {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    if let Some(t) = stderr_task { t.abort(); }
                    return Err(e.into());
                }
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    if let Some(t) = stderr_task { t.abort(); }
                    anyhow::bail!(
                        "{}",
                        tf(
                            lang,
                            "tool.hd_timeout",
                            &[label, &timeout.as_secs().to_string()],
                        )
                    );
                }
            }
        }
    };
    let err_tail = match stderr_task {
        Some(t) => t.await.unwrap_or_default(),
        None => String::new(),
    };
    if !status.success() {
        let brief = err_tail.lines().last().unwrap_or("").trim();
        if brief.is_empty() {
            anyhow::bail!(
                "{}",
                tf(
                    lang,
                    "tool.hd_failed_exit",
                    &[label, &format!("{:?}", status.code())],
                )
            );
        }
        anyhow::bail!("{}", tf(lang, "tool.hd_failed", &[label, brief]));
    }
    Ok(())
}

async fn read_image_dims_head(path: &std::path::Path) -> Option<(u32, u32)> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(path).await.ok()?;
    let mut buf = [0u8; 64];
    let n = f.read(&mut buf).await.ok()?;
    tools::detect_image_dims_for_vector(&buf[..n])
}

#[allow(clippy::too_many_arguments)]
async fn try_hd_ai(
    ffmpeg_bin: &str,
    upscaler_bin: &str,
    model_dir: &std::path::Path,
    in_path: &std::path::Path,
    out_path: &std::path::Path,
    dir: &std::path::Path,
    input_dims: Option<(u32, u32)>,
    factor: u8,
    cancel: &CancellationToken,
    lang: Lang,
) -> anyhow::Result<HdEngine> {
    let preferred = select_hd_model(input_dims);
    let Some((model, model_path)) = resolve_hd_model_path(model_dir, preferred) else {
        anyhow::bail!(
            "{}",
            tf(
                lang,
                "tool.hd_model_missing",
                &[&model_dir.display().to_string()],
            )
        );
    };

    let ai_input = if let Some(cap_vf) = ai_input_cap_filter(input_dims) {
        let capped = dir.join("ai_in.png");
        let ff_args = [
            "-y".into(),
            "-i".into(),
            in_path.as_os_str().to_os_string(),
            "-vf".into(),
            cap_vf.into(),
            "-frames:v".into(),
            "1".into(),
            "-update".into(),
            "1".into(),
            capped.as_os_str().to_os_string(),
        ];
        run_hd_cmd(
            ffmpeg_bin,
            &ff_args,
            std::time::Duration::from_secs(HD_LANCZOS_TIMEOUT_SECS),
            cancel,
            t(lang, "tool.hd_label_cap"),
            lang,
        )
        .await?;
        capped
    } else {
        in_path.to_path_buf()
    };

    let ai_raw_out = dir.join("ai_out.png");
    let up_args = [
        "--model".into(),
        model_path.as_os_str().to_os_string(),
        "--input".into(),
        ai_input.as_os_str().to_os_string(),
        "--output".into(),
        ai_raw_out.as_os_str().to_os_string(),
    ];
    run_hd_cmd(
        upscaler_bin,
        &up_args,
        model.timeout(),
        cancel,
        model.engine().label(),
        lang,
    )
    .await?;

    let ai_meta = tokio::fs::metadata(&ai_raw_out).await?;
    if ai_meta.len() == 0 {
        anyhow::bail!("{}", t(lang, "tool.hd_sidecar_empty"));
    }

    let ai_dims = read_image_dims_head(&ai_raw_out).await;
    if let Some(post_vf) = ai_postprocess_filter(factor, ai_dims) {
        let ff_args = [
            "-y".into(),
            "-i".into(),
            ai_raw_out.as_os_str().to_os_string(),
            "-vf".into(),
            post_vf.into(),
            "-frames:v".into(),
            "1".into(),
            "-update".into(),
            "1".into(),
            out_path.as_os_str().to_os_string(),
        ];
        run_hd_cmd(
            ffmpeg_bin,
            &ff_args,
            std::time::Duration::from_secs(HD_LANCZOS_TIMEOUT_SECS),
            cancel,
            t(lang, "tool.hd_label_postscale"),
            lang,
        )
        .await?;
    } else {
        tokio::fs::rename(&ai_raw_out, out_path).await?;
    }

    Ok(model.engine())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_hd_pipeline_fast(
    ffmpeg_bin: &str,
    raw_bytes: &[u8],
    ext: &str,
    dir: &std::path::Path,
    job_id: u64,
    max_file_bytes: u64,
    max_file_mb: u64,
    cancel: &CancellationToken,
    lang: Lang,
) -> anyhow::Result<(std::path::PathBuf, u64, HdEngine)> {
    run_hd_pipeline_inner(
        ffmpeg_bin,
        "",
        std::path::Path::new("."),
        raw_bytes,
        ext,
        2,
        dir,
        job_id,
        max_file_bytes,
        max_file_mb,
        cancel,
        lang,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_hd_pipeline(
    ffmpeg_bin: &str,
    upscaler_bin: &str,
    model_dir: &std::path::Path,
    raw_bytes: &[u8],
    ext: &str,
    factor: u8,
    dir: &std::path::Path,
    job_id: u64,
    max_file_bytes: u64,
    max_file_mb: u64,
    cancel: &CancellationToken,
    lang: Lang,
) -> anyhow::Result<(std::path::PathBuf, u64, HdEngine)> {
    run_hd_pipeline_inner(
        ffmpeg_bin,
        upscaler_bin,
        model_dir,
        raw_bytes,
        ext,
        factor,
        dir,
        job_id,
        max_file_bytes,
        max_file_mb,
        cancel,
        lang,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_hd_pipeline_inner(
    ffmpeg_bin: &str,
    upscaler_bin: &str,
    model_dir: &std::path::Path,
    raw_bytes: &[u8],
    ext: &str,
    factor: u8,
    dir: &std::path::Path,
    job_id: u64,
    max_file_bytes: u64,
    max_file_mb: u64,
    cancel: &CancellationToken,
    lang: Lang,
    use_ai: bool,
) -> anyhow::Result<(std::path::PathBuf, u64, HdEngine)> {
    if cancel.is_cancelled() {
        return Err(omniget::OmnigetError::Cancelled.into());
    }

    let in_path = dir.join(format!("in.{ext}"));
    let out_path = dir.join(format!("hd_{factor}x_{job_id}.png"));
    tokio::fs::write(&in_path, raw_bytes).await?;

    let input_dims = tools::detect_image_dims_for_vector(raw_bytes);
    let ai_res = if use_ai {
        try_hd_ai(
            ffmpeg_bin,
            upscaler_bin,
            model_dir,
            &in_path,
            &out_path,
            dir,
            input_dims,
            factor,
            cancel,
            lang,
        )
        .await
    } else {
        Err(anyhow::anyhow!("jalur cepat tanpa AI"))
    };
    let engine = match ai_res {
        Ok(eng) => eng,
        Err(e) => {
            if cancel.is_cancelled()
                || matches!(
                    e.downcast_ref::<omniget::OmnigetError>(),
                    Some(omniget::OmnigetError::Cancelled)
                )
            {
                return Err(omniget::OmnigetError::Cancelled.into());
            }
            tracing::warn!(
                job_id,
                reason = %crate::errsafe::safe_err(&e),
                "HD AI tidak tersedia/gagal, fallback ke Lanczos lokal"
            );
            let vf = format!(
                "scale='min(4096,iw*{factor})':'min(4096,ih*{factor})':force_original_aspect_ratio=decrease:flags=lanczos,unsharp=5:5:0.8:3:3:0.4"
            );
            let ff_args = [
                "-y".into(),
                "-i".into(),
                in_path.as_os_str().to_os_string(),
                "-vf".into(),
                vf.into(),
                "-frames:v".into(),
                "1".into(),
                "-update".into(),
                "1".into(),
                out_path.as_os_str().to_os_string(),
            ];
            run_hd_cmd(
                ffmpeg_bin,
                &ff_args,
                std::time::Duration::from_secs(HD_LANCZOS_TIMEOUT_SECS),
                cancel,
                t(lang, "tool.hd_label_upscale"),
                lang,
            )
            .await?;
            HdEngine::LanczosFallback
        }
    };

    let meta = tokio::fs::metadata(&out_path).await?;
    if meta.len() == 0 {
        anyhow::bail!("{}", t(lang, "tool.hd_result_empty"));
    }
    if meta.len() > max_file_bytes {
        anyhow::bail!(
            "{}",
            tf(
                lang,
                "tool.hd_too_big",
                &[&fmt_bytes(meta.len()), &max_file_mb.to_string()],
            )
        );
    }
    Ok((out_path, meta.len(), engine))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_image_tool(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    file_id: FileId,
    file_size: Option<u64>,
    ext: String,
    kind: ImageToolKind,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let max_in = state
        .config
        .max_file_bytes()
        .min(TELEGRAM_GETFILE_MAX_BYTES);
    if let Some(sz) = file_size {
        if sz > max_in {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "tool.hd_photo_too_big",
                    &[&fmt_bytes(sz), &(max_in / 1_048_576).to_string()],
                ),
            )
            .reply_markup(page_back_kb(2, lang))
            .await?;
            return Ok(());
        }
    }

    let label = kind.label(lang);
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, label.clone(), &label, state).await?
    else {
        return Ok(());
    };

    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.dl_photo_tg"));
        ctx.edit(&tf(lang, "tool.dl_photo_tg", &[&id.to_string()]))
            .await;

        let tg_file = match ctx.bot.get_file(file_id).await {
            Ok(f) => f,
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.img_info_failed",
                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
                return;
            }
        };
        if u64::from(tg_file.size) > max_in {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.img_too_big",
                    &[&id.to_string(), &(max_in / 1_048_576).to_string()],
                ),
                page_back_kb(2, lang),
            )
            .await;
            return;
        }
        let mut cursor = Cursor::new(Vec::<u8>::new());
        if let Err(e) = ctx.bot.download_file(&tg_file.path, &mut cursor).await {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.img_dl_failed",
                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                ),
                page_back_kb(2, lang),
            )
            .await;
            return;
        }
        let raw_bytes = cursor.into_inner();
        if raw_bytes.is_empty() {
            ctx.edit_with_kb(
                &tf(lang, "tool.img_empty", &[&id.to_string()]),
                page_back_kb(2, lang),
            )
            .await;
            return;
        }

        match kind {
            ImageToolKind::RemoveBg => {
                let poof_key = cfg.poof_api_key.as_deref();
                ctx.stage(None, t(lang, "stage.remove_bg"));
                ctx.edit(&format_removebg_start_notice(lang, id, poof_key.is_some()))
                    .await;
                match ctx
                    .state
                    .tiiezhu
                    .remove_bg(&raw_bytes, &ext, poof_key, cfg.max_file_bytes(), &cancel)
                    .await
                {
                    Ok(outcome) => {
                        let sz = fmt_bytes(outcome.png.len() as u64);
                        let fname = format!("removebg_{id}.png");
                        let (caption, done_text) = format_removebg_success(lang, id, &outcome, &sz);
                        match ctx
                            .bot
                            .send_document(
                                ctx.chat,
                                InputFile::memory(outcome.png).file_name(fname),
                            )
                            .caption(caption)
                            .await
                        {
                            Ok(_) => {
                                ctx.edit_with_kb(&done_text, page_back_kb(2, lang)).await;
                            }
                            Err(e) => {
                                ctx.edit_with_kb(
                                    &tf(
                                        lang,
                                        "tool.img_send_failed",
                                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                    ),
                                    page_back_kb(2, lang),
                                )
                                .await;
                            }
                        }
                    }
                    Err(e) => {
                        ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), page_back_kb(2, lang))
                            .await;
                    }
                }
            }
            ImageToolKind::Hd(_) | ImageToolKind::HdFast => {
                let fast = kind == ImageToolKind::HdFast;
                let factor = match kind {
                    ImageToolKind::Hd(o) => o.unwrap_or(2).clamp(2, 4),
                    _ => 2,
                };
                ctx.stage(None, t(lang, "stage.hd_ai"));
                ctx.edit(&format_hd_start_notice(lang, id, factor, fast))
                    .await;

                let primary_dir = unique_temp_dir(&cfg.download_dir, "hd", id);
                let dir = if tokio::fs::create_dir_all(&primary_dir).await.is_ok() {
                    primary_dir
                } else {
                    let fb = unique_temp_dir(&std::env::temp_dir(), "hd", id);
                    let _ = tokio::fs::create_dir_all(&fb).await;
                    fb
                };

                // v70 audit: kabar progres tiap 60 detik agar tidak menggantung diam.
                let hb_bot = ctx.bot.clone();
                let (hb_chat, hb_msg) = (ctx.chat, ctx.msg_id);
                let heartbeat = tokio::spawn(async move {
                    let mut mins = 0u64;
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                        mins += 1;
                        let _ = hb_bot
                            .edit_message_text(
                                hb_chat,
                                hb_msg,
                                tf(
                                    lang,
                                    "tool.hd_progress",
                                    &[&id.to_string(), &mins.to_string()],
                                ),
                            )
                            .await;
                    }
                });
                let conv = if fast {
                    run_hd_pipeline_fast(
                        &cfg.ffmpeg_bin,
                        &raw_bytes,
                        &ext,
                        &dir,
                        id,
                        cfg.max_file_bytes(),
                        cfg.max_file_mb,
                        &cancel,
                        lang,
                    )
                    .await
                } else {
                    run_hd_pipeline(
                        &cfg.ffmpeg_bin,
                        &cfg.upscaler_bin,
                        &cfg.upscaler_model_dir,
                        &raw_bytes,
                        &ext,
                        factor,
                        &dir,
                        id,
                        cfg.max_file_bytes(),
                        cfg.max_file_mb,
                        &cancel,
                        lang,
                    )
                    .await
                };
                heartbeat.abort();

                match conv {
                    Ok((path, sz_bytes, engine)) => {
                        let sz = fmt_bytes(sz_bytes);
                        let caption = format_hd_caption(lang, factor, engine, &sz, fast);
                        match ctx
                            .bot
                            .send_document(ctx.chat, InputFile::file(&path))
                            .caption(caption)
                            .await
                        {
                            Ok(_) => {
                                ctx.edit_with_kb(
                                    &tf(lang, "job.done", &[&id.to_string(), &sz]),
                                    page_back_kb(2, lang),
                                )
                                .await;
                            }
                            Err(e) => {
                                ctx.edit_with_kb(
                                    &tf(
                                        lang,
                                        "tool.hd_send_failed",
                                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                    ),
                                    page_back_kb(2, lang),
                                )
                                .await;
                            }
                        }
                    }
                    Err(e) => {
                        ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), page_back_kb(2, lang))
                            .await;
                    }
                }
                cleanup(None, &dir).await;
            }
        }
    });
    Ok(())
}

// ============================================================================
// v31: /compress, /potong, /hdvideo — tool media lokal via ffmpeg (CPU panel,
// tanpa API key). Batas unduh getFile Telegram: 20 MB (TELEGRAM_GETFILE_MAX_BYTES).
// ============================================================================

/// Timeout ffmpeg untuk tool media video (di bawah timeout job 600 detik).
const MEDIA_FFMPEG_TIMEOUT_SECS: u64 = 540;

/// Jenis tool media lokal (ffmpeg).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MediaToolKind {
    /// Kompres: video → H.264 CRF 28 (maks 1280px), gambar → JPEG q5,
    /// audio → 128k. Hanya media; file lain ditolak dengan pesan jelas.
    Compress,
    /// Potong audio/video dengan stream copy (cepat; potongan di keyframe).
    Trim {
        start_secs: f64,
        end_secs: Option<f64>,
    },
    /// HD Cepat: upscale Lanczos maks 1080p + denoise + sharpen (BUKAN AI).
    HdVideo,
    /// Konversi gambar (v32, /convert): ubah format jpg/png/webp, opsional
    /// resize lebar (jaga rasio aspek).
    Convert {
        format: &'static str,
        width: Option<u32>,
    },
    /// Video/file -> MP3 (v36, /tomp3): ekstrak audio 192k.
    ToMp3,
    /// Ubah pitch/kecepatan rekaman suara (v36, /voicefx).
    VoiceFx { effect: VoiceFxEffect },
    /// Hapus metadata EXIF foto (v36, /cleanexif): salin tanpa metadata.
    CleanExif,
}

impl MediaToolKind {
    pub(crate) fn label(self, lang: Lang) -> String {
        match self {
            Self::Compress => t(lang, "media.label_compress").into(),
            Self::Trim { .. } => t(lang, "media.label_trim").into(),
            Self::HdVideo => t(lang, "media.label_hdvideo").into(),
            Self::Convert { .. } => t(lang, "media.label_convert").into(),
            Self::ToMp3 => t(lang, "media.label_tomp3").into(),
            Self::VoiceFx { .. } => t(lang, "media.label_voicefx").into(),
            Self::CleanExif => t(lang, "media.label_cleanexif").into(),
        }
    }
}

/// Parse argumen format `/convert`: "jpg"|"jpeg" → "jpg", "png", "webp".
/// `None` (tanpa argumen) → default "png". `Err(())` = format tidak dikenal.
pub fn parse_convert_format(raw: Option<&str>) -> Result<&'static str, ()> {
    let Some(raw) = raw else {
        return Ok("png");
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Ok("jpg"),
        "png" => Ok("png"),
        "webp" => Ok("webp"),
        _ => Err(()),
    }
}

/// Parse argumen lebar `/convert`: piksel 2–4096. `None` → tanpa resize.
/// Lebar ganjil dibulatkan ke bawah ke genap (aman untuk encoder yuv420).
pub fn parse_convert_width(raw: Option<&str>) -> Result<Option<u32>, ()> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let v: u32 = raw.trim().parse().map_err(|_| ())?;
    if !(2..=4096).contains(&v) {
        return Err(());
    }
    Ok(Some(v & !1))
}

/// Parse waktu "90" / "1:30" / "01:02:30" → detik. Tolak negatif & format aneh.
pub fn parse_time_secs(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((h, rest)) = s.split_once(':') {
        // hh:mm:ss atau mm:ss — tiap bagian < 60 kecuali jam.
        let (hours, min_sec) = if let Some((m, sec)) = rest.split_once(':') {
            let h: f64 = h.parse().ok()?;
            if !(0.0..=23.0).contains(&h) {
                return None;
            }
            (h * 3600.0, (m, sec))
        } else {
            (0.0, (h, rest))
        };
        let (m, sec) = min_sec;
        let mm: f64 = m.parse().ok()?;
        let ss: f64 = sec.parse().ok()?;
        if !(0.0..60.0).contains(&mm) || !(0.0..60.0).contains(&ss) {
            return None;
        }
        Some(hours + mm * 60.0 + ss)
    } else {
        let v: f64 = s.parse().ok()?;
        if v < 0.0 || !v.is_finite() {
            return None;
        }
        Some(v)
    }
}

/// Format detik untuk argumen ffmpeg (`-ss` / `-to`).
fn fmt_secs(secs: f64) -> String {
    if secs.fract() == 0.0 {
        format!("{}", secs as u64)
    } else {
        format!("{secs:.3}")
    }
}

/// Apakah byte PNG punya kanal alpha (color type 4/6 di IHDR, offset 25).
pub fn png_has_alpha(bytes: &[u8]) -> bool {
    bytes.len() > 25 && bytes[..8] == *b"\x89PNG\r\n\x1a\n" && matches!(bytes[25], 4 | 6)
}

pub(crate) fn is_video_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "mov" | "mkv" | "webm" | "avi")
}

fn is_audio_ext(ext: &str) -> bool {
    matches!(ext, "mp3" | "m4a" | "wav" | "flac" | "ogg" | "opus")
}

fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "png" | "webp")
}

/// Ekstensi output untuk tool media. `None` = kombinasi tidak didukung.
pub fn media_out_ext(kind: MediaToolKind, ext: &str, png_alpha: bool) -> Option<&'static str> {
    let ext = ext.to_ascii_lowercase();
    match kind {
        MediaToolKind::Compress => {
            if is_video_ext(&ext) {
                Some("mp4")
            } else if is_image_ext(&ext) {
                Some(if ext == "png" && png_alpha {
                    "png"
                } else {
                    "jpg"
                })
            } else if ext == "mp3" {
                Some("mp3")
            } else if ext == "m4a" {
                Some("m4a")
            } else if matches!(ext.as_str(), "wav" | "flac") {
                Some("mp3")
            } else if matches!(ext.as_str(), "ogg" | "opus") {
                Some("opus")
            } else {
                None
            }
        }
        MediaToolKind::Trim { .. } => {
            // Output = container yang sama (semua ekstensi di daftar ini kanonis).
            const TRIM_EXTS: &[&str] = &[
                "mp4", "mov", "mkv", "webm", "avi", "mp3", "m4a", "wav", "flac", "ogg", "opus",
            ];
            TRIM_EXTS.iter().find(|e| **e == ext).copied()
        }
        MediaToolKind::HdVideo => {
            if is_video_ext(&ext) {
                Some("mp4")
            } else {
                None
            }
        }
        MediaToolKind::Convert { format, .. } => {
            if is_image_ext(&ext) || matches!(ext.as_str(), "bmp" | "gif") {
                Some(format)
            } else {
                None
            }
        }
        MediaToolKind::ToMp3 => {
            if is_video_ext(&ext) || is_audio_ext(&ext) {
                Some("mp3")
            } else {
                None
            }
        }
        MediaToolKind::VoiceFx { .. } => {
            if is_audio_ext(&ext) {
                Some("mp3")
            } else {
                None
            }
        }
        MediaToolKind::CleanExif => {
            if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
                Some(match ext.as_str() {
                    "jpeg" => "jpg",
                    "jpg" => "jpg",
                    "png" => "png",
                    _ => "webp",
                })
            } else {
                None
            }
        }
    }
}

/// Bangun argumen ffmpeg untuk tool media. `None` = kombinasi tidak didukung.
pub fn media_ffmpeg_args(
    kind: MediaToolKind,
    ext: &str,
    in_path: &std::path::Path,
    out_path: &std::path::Path,
    png_alpha: bool,
) -> Option<Vec<std::ffi::OsString>> {
    let ext = ext.to_ascii_lowercase();
    let _ = media_out_ext(kind, &ext, png_alpha)?;
    let inp: std::ffi::OsString = in_path.as_os_str().into();
    let outp: std::ffi::OsString = out_path.as_os_str().into();
    match kind {
        MediaToolKind::Compress => {
            if is_video_ext(&ext) {
                Some(vec![
                    "-y".into(),
                    "-i".into(),
                    inp,
                    "-vf".into(),
                    "scale='min(1280,iw)':-2".into(),
                    "-c:v".into(),
                    "libx264".into(),
                    "-crf".into(),
                    "28".into(),
                    "-preset".into(),
                    "veryfast".into(),
                    "-c:a".into(),
                    "aac".into(),
                    "-b:a".into(),
                    "96k".into(),
                    "-movflags".into(),
                    "+faststart".into(),
                    outp,
                ])
            } else if matches!(ext.as_str(), "jpg" | "jpeg" | "webp")
                || (ext == "png" && !png_alpha)
            {
                Some(vec![
                    "-y".into(),
                    "-i".into(),
                    inp,
                    "-q:v".into(),
                    "5".into(),
                    outp,
                ])
            } else if ext == "png" {
                // PNG ber-alpha dipertahankan sebagai PNG (tanpa ubah ke JPEG).
                Some(vec![
                    "-y".into(),
                    "-i".into(),
                    inp,
                    "-c:v".into(),
                    "png".into(),
                    outp,
                ])
            } else if is_audio_ext(&ext) {
                let (codec, bitrate): (&str, &str) = match ext.as_str() {
                    "mp3" | "wav" | "flac" => ("libmp3lame", "128k"),
                    "m4a" => ("aac", "128k"),
                    _ => ("libopus", "96k"),
                };
                Some(vec![
                    "-y".into(),
                    "-i".into(),
                    inp,
                    "-c:a".into(),
                    codec.into(),
                    "-b:a".into(),
                    bitrate.into(),
                    outp,
                ])
            } else {
                None
            }
        }
        MediaToolKind::Trim { start_secs, end_secs } => {
            let mut args: Vec<std::ffi::OsString> =
                vec!["-y".into(), "-ss".into(), fmt_secs(start_secs).into()];
            if let Some(end) = end_secs {
                args.push("-to".into());
                args.push(fmt_secs(end).into());
            }
            args.extend([
                "-i".into(),
                inp,
                "-c".into(),
                "copy".into(),
                outp,
            ]);
            Some(args)
        }
        MediaToolKind::HdVideo => Some(vec![
            "-y".into(),
            "-i".into(),
            inp,
            "-vf".into(),
            "scale='min(1920,iw*2)':'min(1080,ih*2)':force_original_aspect_ratio=decrease:flags=lanczos,hqdn3d=1.5:1.5:6:6,unsharp=5:5:0.8:3:3:0.4".into(),
            "-c:v".into(),
            "libx264".into(),
            "-crf".into(),
            "20".into(),
            "-preset".into(),
            "veryfast".into(),
            "-c:a".into(),
            "copy".into(),
            "-movflags".into(),
            "+faststart".into(),
            outp,
        ]),
        MediaToolKind::Convert { width, .. } => {
            let mut args: Vec<std::ffi::OsString> = vec!["-y".into(), "-i".into(), inp];
            if let Some(w) = width {
                args.push("-vf".into());
                args.push(format!("scale={w}:-2").into());
            }
            args.push(outp);
            Some(args)
        }
        MediaToolKind::ToMp3 => Some(vec![
            "-y".into(),
            "-i".into(),
            inp,
            "-vn".into(),
            "-c:a".into(),
            "libmp3lame".into(),
            "-b:a".into(),
            "192k".into(),
            outp,
        ]),
        MediaToolKind::VoiceFx { effect } => {
            let filter = match effect {
                VoiceFxEffect::Half => "atempo=0.5".to_string(),
                VoiceFxEffect::OneHalf => "atempo=1.5".to_string(),
                VoiceFxEffect::Double => "atempo=2.0".to_string(),
                // Chipmunk: naikkan sample rate lalu turunkan tempo agar
                // durasi hampir sama tapi pitch naik.
                VoiceFxEffect::Chipmunk => {
                    "asetrate=48000*1.5,atempo=0.6666667,aresample=48000".to_string()
                }
            };
            Some(vec![
                "-y".into(),
                "-i".into(),
                inp,
                "-af".into(),
                filter.into(),
                "-c:a".into(),
                "libmp3lame".into(),
                "-b:a".into(),
                "128k".into(),
                outp,
            ])
        }
        MediaToolKind::CleanExif => {
            // Re-encode, BUKAN `-c copy`: segmen EXIF (APP1 JPEG, tEXt PNG,
            // chunk EXIF WebP) adalah bagian dari bitstream gambar — stream
            // copy mempertahankannya utuh (terbukti: JPEG EXIF 11 entri
            // tetap 11 setelah `-c copy`). Re-encode + `-map_metadata -1`
            // menghapusnya (terbukti 11 -> 0 di JPEG/PNG/WebP).
            let mut args: Vec<std::ffi::OsString> = vec![
                "-y".into(),
                "-i".into(),
                inp,
                "-map_metadata".into(),
                "-1".into(),
            ];
            match ext.as_str() {
                "jpg" | "jpeg" => {
                    args.extend(["-q:v".into(), "2".into()]);
                }
                "webp" => {
                    args.extend(["-lossless".into(), "1".into()]);
                }
                _ => {}
            }
            args.push(outp);
            Some(args)
        }
    }
}

/// Jalankan tool media lokal (ffmpeg) untuk file Telegram user.
/// `file_name` dipakai untuk nama file hasil (tanpa ekstensi diganti).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_media_tool(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    file_id: FileId,
    file_size: Option<u64>,
    file_name: String,
    ext: String,
    kind: MediaToolKind,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let label = kind.label(lang);
    let max_in = state
        .config
        .max_file_bytes()
        .min(TELEGRAM_GETFILE_MAX_BYTES);
    if let Some(sz) = file_size {
        if sz > max_in {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "media.too_big",
                    &[&fmt_bytes(sz), &(max_in / 1_048_576).to_string()],
                ),
            )
            .reply_markup(page_back_kb(2, lang))
            .await?;
            return Ok(());
        }
    }
    // Cek dukungan tipe sebelum memakai kuota job.
    if media_out_ext(kind, &ext, false).is_none() {
        bot.send_message(chat, tf(lang, "media.unsupported", &[&label, &ext]))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, label.clone(), &label, state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.edit(&tf(lang, "tool.dl_photo_tg", &[&id.to_string()]))
            .await;
        let tg_file = match ctx.bot.get_file(file_id).await {
            Ok(f) => f,
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.img_info_failed",
                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
                return;
            }
        };
        if u64::from(tg_file.size) > max_in {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.img_too_big",
                    &[&id.to_string(), &(max_in / 1_048_576).to_string()],
                ),
                page_back_kb(2, lang),
            )
            .await;
            return;
        }
        let mut cursor = Cursor::new(Vec::<u8>::new());
        if let Err(e) = ctx.bot.download_file(&tg_file.path, &mut cursor).await {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.img_dl_failed",
                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                ),
                page_back_kb(2, lang),
            )
            .await;
            return;
        }
        let raw_bytes = cursor.into_inner();
        if raw_bytes.is_empty() {
            ctx.edit_with_kb(
                &tf(lang, "tool.img_empty", &[&id.to_string()]),
                page_back_kb(2, lang),
            )
            .await;
            return;
        }

        let dir = {
            let primary = unique_temp_dir(&cfg.download_dir, "media", id);
            if tokio::fs::create_dir_all(&primary).await.is_ok() {
                primary
            } else {
                let fb = unique_temp_dir(&std::env::temp_dir(), "media", id);
                let _ = tokio::fs::create_dir_all(&fb).await;
                fb
            }
        };
        let png_alpha = ext.eq_ignore_ascii_case("png") && png_has_alpha(&raw_bytes);
        let Some(out_ext) = media_out_ext(kind, &ext, png_alpha) else {
            ctx.edit_with_kb(
                &tf(lang, "media.unsupported", &[&label, &ext]),
                page_back_kb(2, lang),
            )
            .await;
            cleanup(None, &dir).await;
            return;
        };
        let in_path = dir.join(format!("in.{ext}"));
        // v36 (SEDANG): nama file Telegram bisa berisi `../` - sanitasi
        // stem agar hasil tidak pernah keluar dari `dir`.
        let stem_raw = file_name
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(&file_name);
        let stem = crate::tools::sanitize_filename(stem_raw);
        let out_name = match kind {
            MediaToolKind::Compress => format!("{stem}_compressed.{out_ext}"),
            MediaToolKind::Trim { .. } => format!("{stem}_trim.{out_ext}"),
            MediaToolKind::HdVideo => format!("{stem}_hd.{out_ext}"),
            MediaToolKind::Convert { .. } => format!("{stem}_converted.{out_ext}"),
            MediaToolKind::ToMp3 => format!("{stem}_mp3.{out_ext}"),
            MediaToolKind::VoiceFx { .. } => format!("{stem}_voicefx.{out_ext}"),
            MediaToolKind::CleanExif => format!("{stem}_noexif.{out_ext}"),
        };
        let out_path = dir.join(&out_name);
        debug_assert!(
            out_path.starts_with(&dir),
            "out_path keluar dari temp dir: {out_path:?}"
        );
        if tokio::fs::write(&in_path, &raw_bytes).await.is_err() {
            ctx.edit_with_kb(
                &tf(lang, "tool.img_empty", &[&id.to_string()]),
                page_back_kb(2, lang),
            )
            .await;
            cleanup(None, &dir).await;
            return;
        }
        let Some(args) = media_ffmpeg_args(kind, &ext, &in_path, &out_path, png_alpha) else {
            ctx.edit_with_kb(
                &tf(lang, "media.unsupported", &[&label, &ext]),
                page_back_kb(2, lang),
            )
            .await;
            cleanup(None, &dir).await;
            return;
        };
        let in_sz = fmt_bytes(raw_bytes.len() as u64);
        ctx.edit(&tf(lang, "job.dl_checking", &[&id.to_string()]))
            .await;
        let run = run_hd_cmd(
            &cfg.ffmpeg_bin,
            &args,
            std::time::Duration::from_secs(MEDIA_FFMPEG_TIMEOUT_SECS),
            &cancel,
            &label,
            lang,
        )
        .await;
        if let Err(e) = run {
            ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), page_back_kb(2, lang))
                .await;
            cleanup(None, &dir).await;
            return;
        }
        let Ok(meta) = tokio::fs::metadata(&out_path).await else {
            ctx.edit_with_kb(t(lang, "tool.hd_result_empty"), page_back_kb(2, lang))
                .await;
            cleanup(None, &dir).await;
            return;
        };
        if meta.len() == 0 || meta.len() > cfg.max_file_bytes() {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "media.too_big",
                    &[&fmt_bytes(meta.len()), &(cfg.max_file_mb).to_string()],
                ),
                page_back_kb(2, lang),
            )
            .await;
            cleanup(None, &dir).await;
            return;
        }
        let out_sz = fmt_bytes(meta.len());
        let caption = match kind {
            MediaToolKind::Compress => tf(lang, "media.compress_done", &[&in_sz, &out_sz]),
            MediaToolKind::Trim {
                start_secs,
                end_secs,
            } => tf(
                lang,
                "media.trim_done",
                &[
                    &fmt_secs(start_secs),
                    &end_secs
                        .map(fmt_secs)
                        .unwrap_or_else(|| t(lang, "media.trim_end").into()),
                ],
            ),
            MediaToolKind::HdVideo => tf(lang, "media.hdvideo_done", &[&out_sz]),
            MediaToolKind::Convert { format, .. } => {
                tf(lang, "media.convert_done", &[&in_sz, &out_sz, format])
            }
            MediaToolKind::ToMp3 => tf(lang, "media.tomp3_done", &[&in_sz, &out_sz]),
            MediaToolKind::VoiceFx { effect } => tf(
                lang,
                "media.voicefx_done",
                &[effect.label(), &in_sz, &out_sz],
            ),
            MediaToolKind::CleanExif => tf(lang, "media.cleanexif_done", &[&in_sz, &out_sz]),
        };
        // v32: hasil konversi jpg/png dikirim sebagai foto (bisa dipratinjau),
        // webp sebagai dokumen (Telegram tidak menampilkan webp sebagai foto).
        let send_res = if (matches!(kind, MediaToolKind::Convert { .. })
            || matches!(kind, MediaToolKind::CleanExif))
            && matches!(out_ext, "jpg" | "png")
        {
            ctx.bot
                .send_photo(ctx.chat, InputFile::file(&out_path))
                .caption(caption.clone())
                .await
                .map(|_| ())
        } else if is_video_ext(out_ext) {
            ctx.bot
                .send_video(ctx.chat, InputFile::file(&out_path))
                .caption(caption.clone())
                .await
                .map(|_| ())
        } else if is_audio_ext(out_ext) {
            ctx.bot
                .send_audio(ctx.chat, InputFile::file(&out_path))
                .caption(caption.clone())
                .await
                .map(|_| ())
        } else {
            ctx.bot
                .send_document(ctx.chat, InputFile::file(&out_path))
                .caption(caption.clone())
                .await
                .map(|_| ())
        };
        match send_res {
            Ok(_) => {
                ctx.edit_with_kb(
                    &tf(lang, "job.done", &[&id.to_string(), &out_sz]),
                    page_back_kb(2, lang),
                )
                .await;
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.hd_send_failed",
                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

pub(crate) async fn start_sticker(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let input = raw_url.trim().to_string();
    if tiiezhu_v14::extract_telegram_sticker_pack(&input).is_some()
        && !state.tiiezhu.is_configured()
    {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        input.clone(),
        t(lang, "tool.job_sticker"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.fetch_sticker"));
        ctx.edit(&tf(lang, "tool.sticker_fetching", &[&id.to_string()]))
            .await;

        let pack = match ctx
            .state
            .tiiezhu
            .resolve_sticker_pack(&input, &cancel)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                let err_txt = if tiiezhu_v14::extract_telegram_sticker_pack(&input).is_some() {
                    tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    )
                } else {
                    fmt_job_err(id, &e, 120, lang)
                };
                ctx.edit_with_kb(&err_txt, page_back_kb(2, lang)).await;
                return;
            }
        };

        let total = pack.stickers.len();
        let batch_cap = total.min(10);
        ctx.stage(None, t(lang, "stage.send_sticker"));
        ctx.edit(&tf(
            lang,
            "tool.sticker_sending",
            &[
                &id.to_string(),
                &batch_cap.to_string(),
                &total.to_string(),
                &truncate(&pack.name, 50),
            ],
        ))
        .await;

        let mut sent = 0usize;
        for (idx, surl) in pack.stickers.iter().take(batch_cap).enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            if let Ok(img) = ctx
                .state
                .tiiezhu
                .download_image_bytes(surl, 5 * 1024 * 1024, &cancel)
                .await
            {
                let fname = format!("sticker_{}_{}.{}", pack.pack_id, idx + 1, img.ext);
                let send_ok = if !pack.is_animated && img.ext == "webp" {
                    ctx.bot
                        .send_sticker(
                            ctx.chat,
                            InputFile::memory(img.bytes.clone()).file_name(fname.clone()),
                        )
                        .await
                        .is_ok()
                } else {
                    false
                };
                let doc_ok = if !send_ok {
                    ctx.bot
                        .send_document(ctx.chat, InputFile::memory(img.bytes).file_name(fname))
                        .await
                        .is_ok()
                } else {
                    false
                };
                if send_ok || doc_ok {
                    sent += 1;
                }
            }
        }

        let kind_label = if pack.is_animated {
            t(lang, "tool.sticker_animated")
        } else {
            t(lang, "tool.sticker_static")
        };
        let summary = tf(
            lang,
            "tool.sticker_summary",
            &[
                &id.to_string(),
                &truncate(&pack.name, 80),
                &truncate(&pack.author, 50),
                kind_label,
                &sent.to_string(),
                &total.to_string(),
                &pack.share_url,
                &pack.source,
            ],
        );
        ctx.edit_with_kb(&summary, page_back_kb(2, lang)).await;
    });
    Ok(())
}

pub(crate) async fn start_lirik(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_query: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let query = match tiiezhu::validate_query(raw_query) {
        Ok(q) => q,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                .reply_markup(page_back_kb(1, lang))
                .await?;
            return Ok(());
        }
    };
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(
            chat,
            tf(lang, "tool.lyrics_searching", &[&truncate(&query, 70)]),
        )
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.search_lyrics(&query, &cancel).await {
            Ok(res) => {
                let Some(first) = res.items.first() else {
                    let _ = bot
                        .edit_message_text(chat, status.id, t(lang, "tool.lyrics_not_found"))
                        .reply_markup(page_back_kb(1, lang))
                        .await;
                    return;
                };
                let mut header = format!("🎤 {} — {}", first.track_name, first.artist_name);
                if let Some(ref alb) = first.album_name {
                    header.push_str(&tf(lang, "tool.lyrics_album", &[alb]));
                }
                if let Some(d) = first.duration_seconds {
                    header.push_str(&tf(
                        lang,
                        "tool.lyrics_duration",
                        &[&crate::tiiezhu::fmt_short_duration(d)],
                    ));
                }
                header.push_str(&tf(lang, "tool.lyrics_source", &[&res.source]));

                let body = if first.instrumental && first.plain_lyrics.is_empty() {
                    t(lang, "tool.lyrics_instrumental").to_string()
                } else {
                    first.plain_lyrics.clone()
                };
                let full = truncate(&format!("{header}{body}"), TELEGRAM_MAX_TEXT_CHARS - 24);
                let _ = bot
                    .edit_message_text(chat, status.id, full)
                    .reply_markup(page_back_kb(1, lang))
                    .await;
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        format!("❌ {}", crate::errsafe::safe_err(&e)),
                    )
                    .reply_markup(page_back_kb(1, lang))
                    .await;
            }
        }
    });
    Ok(())
}

/// ID video YouTube dari berbagai bentuk URL (watch/shorts/embed/youtu.be).
fn youtube_video_id(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    // Hanya host YouTube yang diterima — `?v=` di host lain bukan video ID.
    let host = u.host_str()?.to_ascii_lowercase();
    let is_yt = host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com");
    if !is_yt {
        return None;
    }
    if u.host_str() == Some("youtu.be") {
        return u.path_segments()?.next().map(|s| s.to_string());
    }
    if let Some((_, v)) = u.query_pairs().find(|(k, _)| k == "v") {
        if !v.is_empty() {
            return Some(v.into_owned());
        }
    }
    let segs: Vec<&str> = u.path_segments()?.collect();
    if segs.len() >= 2 && matches!(segs[0], "shorts" | "embed" | "live") {
        return Some(segs[1].to_string());
    }
    None
}

/// Unduh thumbnail YouTube (mqdefault 320x180, di bawah batas 200 KB
/// thumbnail Telegram) untuk cover /lagu. URL turunan dari hasil
/// pencarian YouTube, tetap divalidasi SSRF sebelum diunduh.
async fn youtube_thumb(http: &reqwest::Client, video_url: &str) -> Option<Vec<u8>> {
    let id = youtube_video_id(video_url)?;
    let url = format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg");
    let ok = crate::ssrf::validate_public_url(&url).await.ok()?;
    let resp = http
        .get(&ok)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?.to_vec();
    if bytes.is_empty() || bytes.len() > 200_000 {
        return None;
    }
    Some(bytes)
}

/// Paket lagu lengkap (v36, no. 96): MP3 (yt-dlp, seperti /play) +
/// cover thumbnail YouTube + lirik (caption, kelebihan di pesan lanjutan).
/// Lirik gagal tetap kirim MP3 dengan catatan.
pub(crate) async fn start_lagu(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_query: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let query = match tiiezhu::validate_query(raw_query) {
        Ok(q) => q,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                .reply_markup(page_back_kb(1, lang))
                .await?;
            return Ok(());
        }
    };
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        query.clone(),
        t(lang, "tool.job_play"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(1, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.edit(&tf(
            lang,
            "tool.play_searching",
            &[&id.to_string(), &format!("\"{}\"", truncate(&query, 70))],
        ))
        .await;

        // Lirik + metadata YouTube jalan paralel; keduanya best-effort.
        let (lyr_res, meta_res) = tokio::join!(
            ctx.state.tiiezhu.search_lyrics(&query, &cancel),
            ctx.state.tiiezhu.search_youtube(&query, 1, &cancel),
        );
        let meta = meta_res.ok().and_then(|mut v| v.drain(..).next());
        let lyrics = lyr_res
            .ok()
            .and_then(|r| r.items.into_iter().next())
            .filter(|l| !l.plain_lyrics.is_empty() && !l.instrumental);

        if cancel.is_cancelled() {
            ctx.edit_with_kb(
                &tf(lang, "job.cancelled", &[&id.to_string()]),
                page_back_kb(1, lang),
            )
            .await;
            return;
        }

        let dir = unique_temp_dir(&cfg.download_dir, "lagu", id);
        let search_expr = format!("{query} official audio");
        match omniget::run_ytdlp_audio_search(
            &cfg.ytdlp_bin,
            &cfg.ffmpeg_bin,
            &search_expr,
            &dir,
            cfg.job_timeout_secs,
            &cancel,
        )
        .await
        {
            Ok(path) => {
                let size = tokio::fs::metadata(&path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                if size == 0 {
                    ctx.edit_with_kb(
                        &tf(lang, "job.music_audio_empty", &[&id.to_string()]),
                        page_back_kb(1, lang),
                    )
                    .await;
                } else if size > cfg.max_file_bytes() {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.file_too_big",
                            &[
                                &id.to_string(),
                                &format!("{:.1}", size as f64 / 1_048_576.0),
                                &cfg.max_file_mb.to_string(),
                            ],
                        ),
                        page_back_kb(1, lang),
                    )
                    .await;
                } else {
                    let sz = fmt_bytes(size);
                    let title = meta
                        .as_ref()
                        .map(|m| m.title.clone())
                        .or_else(|| lyrics.as_ref().map(|l| l.track_name.clone()))
                        .unwrap_or_else(|| query.clone());
                    let performer = meta
                        .as_ref()
                        .map(|m| m.channel.clone())
                        .or_else(|| lyrics.as_ref().map(|l| l.artist_name.clone()))
                        .unwrap_or_default();
                    let display = if performer.is_empty() {
                        title.clone()
                    } else {
                        format!("{performer} - {title}")
                    };
                    let thumb_bytes = match &meta {
                        Some(m) => youtube_thumb(&ctx.state.http, &m.url).await,
                        None => None,
                    };
                    let lyric_snippet = match &lyrics {
                        Some(l) => truncate(&l.plain_lyrics, 800),
                        None => t(lang, "tool.lagu_no_lyrics").to_string(),
                    };
                    let caption = truncate(
                        &tf(
                            lang,
                            "tool.lagu_caption",
                            &[&title, &performer, &lyric_snippet],
                        ),
                        1020,
                    );
                    ctx.stage(Some(display.clone()), t(lang, "stage.send_audio"));
                    ctx.edit(&tf(lang, "tool.send_audio_msg", &[&id.to_string(), &sz]))
                        .await;

                    let mut req = ctx
                        .bot
                        .send_audio(ctx.chat, InputFile::file(&path))
                        .title(title.clone())
                        .caption(caption);
                    if !performer.is_empty() {
                        req = req.performer(performer.clone());
                    }
                    if let Some(tb) = thumb_bytes {
                        req = req.thumbnail(InputFile::memory(tb));
                    }
                    match req.await {
                        Ok(_) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.music_done",
                                    &[&id.to_string(), &truncate(&display, 65), &sz],
                                ),
                                page_back_kb(1, lang),
                            )
                            .await;
                            // Lirik penuh sebagai pesan lanjutan bila tidak
                            // muat di caption (potongan <=4000 karakter).
                            if let Some(l) = &lyrics {
                                if l.plain_lyrics.chars().count() > 800 {
                                    let chars: Vec<char> = l.plain_lyrics.chars().collect();
                                    for chunk in chars.chunks(4000) {
                                        let piece: String = chunk.iter().collect();
                                        let _ = ctx.bot.send_message(ctx.chat, piece).await;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.send_audio_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                ),
                                page_back_kb(1, lang),
                            )
                            .await;
                        }
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    page_back_kb(1, lang),
                )
                .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

/// Cari preset Alight Motion dari kreator (v36, no. 95): API tidak punya
/// parameter kreator, jadi cari pakai nama lalu saring sisi bot dari
/// field `author` tiap hasil. Kosong -> jawab jujur tidak ditemukan.
pub(crate) async fn start_findcreator(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_name: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let name = match tiiezhu::validate_query(raw_name) {
        Ok(q) => q,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                .reply_markup(page_back_kb(2, lang))
                .await?;
            return Ok(());
        }
    };
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(
            chat,
            tf(lang, "tool.findpreset_searching", &[&truncate(&name, 60)]),
        )
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state
            .tiiezhu
            .search_ampresets(&name, Some(30), &cancel)
            .await
        {
            Ok(res) => {
                let needle = name.to_lowercase();
                let mine: Vec<_> = res
                    .items
                    .iter()
                    .filter(|it| it.author.to_lowercase().contains(&needle))
                    .collect();
                if mine.is_empty() {
                    let _ = bot
                        .edit_message_text(
                            chat,
                            status.id,
                            tf(
                                lang,
                                "tool.findcreator_empty",
                                &[&name, &res.matches_count.to_string()],
                            ),
                        )
                        .reply_markup(page_back_kb(2, lang))
                        .await;
                    return;
                }
                let mut lines = vec![tf(
                    lang,
                    "tool.findpreset_page_title",
                    &[&name, "1", "1", &mine.len().to_string()],
                )];
                for (i, it) in mine.iter().enumerate() {
                    lines.push(format!(
                        "{}. {}\n   by {} [{}]\n",
                        i + 1,
                        it.title,
                        it.author,
                        it.id
                    ));
                }
                let text = truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16);
                let _ = bot
                    .edit_message_text(chat, status.id, text)
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
            Err(e) => {
                state.report_error_to_owner(&bot, "findcreator", &e).await;
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        tf(
                            lang,
                            "tool.findpreset_failed",
                            &[&crate::errsafe::safe_err(&e)],
                        ),
                    )
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
        }
    });
    Ok(())
}

/// Sumber /topdf (v36, no. 98).
pub enum TopdfSource {
    /// Foto Telegram (file_id, ukuran, ext).
    Photo(FileId, Option<u64>, String),
    /// Teks polos.
    Text(String),
}

/// Sanitasi teks untuk font builtin PDF (WinAnsi): karakter di luar
/// Latin-1 / kontrol diganti `?` agar PDF tidak rusak.
fn sanitize_pdf_text(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c == '\n' || c == '\t' || ((c as u32) >= 0x20 && (c as u32) < 0x100) {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// Bungkus paragraf menjadi baris <= `width` karakter (pecah kata panjang).
fn wrap_pdf_lines(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            if cur.is_empty() {
                if word.chars().count() > width {
                    for chunk in word.chars().collect::<Vec<_>>().chunks(width) {
                        out.push(chunk.iter().collect());
                    }
                } else {
                    cur = word.to_string();
                }
            } else if cur.chars().count() + 1 + word.chars().count() <= width {
                cur.push(' ');
                cur.push_str(word);
            } else {
                out.push(std::mem::take(&mut cur));
                if word.chars().count() > width {
                    for chunk in word.chars().collect::<Vec<_>>().chunks(width) {
                        out.push(chunk.iter().collect());
                    }
                } else {
                    cur = word.to_string();
                }
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

/// Bangun PDF A4 dari teks polos (v36): Helvetica 11pt, margin 20mm,
/// 50 baris/halaman. Murni-Rust (printpdf), tanpa binary sistem.
fn build_text_pdf(text: &str) -> Vec<u8> {
    use printpdf::{
        BuiltinFont, Mm, Op, PdfDocument, PdfFontHandle, PdfPage, PdfSaveOptions, Point, Pt,
        TextItem,
    };
    let clean = sanitize_pdf_text(text);
    let lines = wrap_pdf_lines(&clean, 85);
    let mut pages = Vec::new();
    for chunk in lines.chunks(50) {
        let mut ops = vec![
            Op::StartTextSection,
            Op::SetTextCursor {
                pos: Point::new(Mm(20.0), Mm(277.0)),
            },
            Op::SetFont {
                font: PdfFontHandle::Builtin(BuiltinFont::Helvetica),
                size: Pt(11.0),
            },
            Op::SetLineHeight { lh: Pt(14.0) },
        ];
        for (i, line) in chunk.iter().enumerate() {
            if i > 0 {
                ops.push(Op::AddLineBreak);
            }
            ops.push(Op::ShowText {
                items: vec![TextItem::Text(line.clone())],
            });
        }
        ops.push(Op::EndTextSection);
        pages.push(PdfPage::new(Mm(210.0), Mm(297.0), ops));
    }
    if pages.is_empty() {
        pages.push(PdfPage::new(Mm(210.0), Mm(297.0), vec![]));
    }
    let mut doc = PdfDocument::new("Free Tools PDF");
    let mut warnings = Vec::new();
    doc.with_pages(pages)
        .save(&PdfSaveOptions::default(), &mut warnings)
}

/// Foto/teks -> PDF (v36, no. 98): foto dimuat dari Telegram lalu
/// disematkan ke A4 (diskalakan, di tengah); teks dibungkus + paginasi.
pub(crate) async fn start_topdf(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    source: TopdfSource,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        t(lang, "menu.btn.topdf").to_string(),
        t(lang, "menu.btn.topdf"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        let dir = unique_temp_dir(&cfg.download_dir, "topdf", id);
        let _ = tokio::fs::create_dir_all(&dir).await;
        let pdf_bytes: Option<Vec<u8>> = match source {
            TopdfSource::Text(text) => {
                let capped = truncate(&text, 20_000);
                Some(build_text_pdf(&capped))
            }
            TopdfSource::Photo(file_id, file_size, ext) => {
                let max_in = cfg.max_file_bytes().min(TELEGRAM_GETFILE_MAX_BYTES);
                if file_size.is_some_and(|sz| sz > max_in) {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "media.too_big",
                            &[
                                &fmt_bytes(file_size.unwrap_or(0)),
                                &(max_in / 1_048_576).to_string(),
                            ],
                        ),
                        page_back_kb(2, lang),
                    )
                    .await;
                    cleanup(None, &dir).await;
                    return;
                }
                let tg_file = match ctx.bot.get_file(file_id).await {
                    Ok(f) => f,
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.img_info_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            page_back_kb(2, lang),
                        )
                        .await;
                        cleanup(None, &dir).await;
                        return;
                    }
                };
                let mut cursor = Cursor::new(Vec::<u8>::new());
                let bytes = match ctx.bot.download_file(&tg_file.path, &mut cursor).await {
                    Ok(()) => cursor.into_inner(),
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.img_dl_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            page_back_kb(2, lang),
                        )
                        .await;
                        cleanup(None, &dir).await;
                        return;
                    }
                };
                if bytes.is_empty() {
                    ctx.edit_with_kb(
                        &tf(lang, "tool.img_empty", &[&id.to_string()]),
                        page_back_kb(2, lang),
                    )
                    .await;
                    cleanup(None, &dir).await;
                    return;
                }
                let _ = ext;
                let mut warnings = Vec::new();
                match printpdf::RawImage::decode_from_bytes(&bytes, &mut warnings) {
                    Ok(raw) => {
                        use printpdf::{
                            Mm, Op, PdfDocument, PdfPage, PdfSaveOptions, Pt, XObjectTransform,
                        };
                        let mut doc = PdfDocument::new("Free Tools PDF");
                        let img_id = doc.add_image(&raw);
                        // Skala ke kotak 170x257mm (A4 minus margin 20mm),
                        // di tengah halaman; 72 dpi => 1px = 1pt.
                        let w_pt = raw.width as f32;
                        let h_pt = raw.height as f32;
                        let scale = ((170.0f32 * 2.8346) / w_pt)
                            .min((257.0f32 * 2.8346) / h_pt)
                            .min(1.0);
                        let disp_w = w_pt * scale;
                        let disp_h = h_pt * scale;
                        let x = (210.0f32 * 2.8346 - disp_w) / 2.0;
                        let y = (297.0f32 * 2.8346 - disp_h) / 2.0;
                        let ops = vec![Op::UseXobject {
                            id: img_id,
                            transform: XObjectTransform {
                                translate_x: Some(Pt(x)),
                                translate_y: Some(Pt(y)),
                                rotate: None,
                                scale_x: Some(scale),
                                scale_y: Some(scale),
                                dpi: Some(72.0),
                                no_auto_scale: false,
                            },
                        }];
                        let mut warnings2 = Vec::new();
                        Some(
                            doc.with_pages(vec![PdfPage::new(Mm(210.0), Mm(297.0), ops)])
                                .save(&PdfSaveOptions::default(), &mut warnings2),
                        )
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(lang, "tool.img_dl_failed", &[&id.to_string(), &e]),
                            page_back_kb(2, lang),
                        )
                        .await;
                        cleanup(None, &dir).await;
                        return;
                    }
                }
            }
        };
        let Some(bytes) = pdf_bytes else {
            cleanup(None, &dir).await;
            return;
        };
        let out_path = dir.join("free-tools.pdf");
        if tokio::fs::write(&out_path, &bytes).await.is_err() {
            ctx.edit_with_kb(t(lang, "tool.hd_result_empty"), page_back_kb(2, lang))
                .await;
            cleanup(None, &dir).await;
            return;
        }
        let sz = fmt_bytes(bytes.len() as u64);
        let caption = tf(lang, "tool.topdf_done", &["free-tools.pdf", &sz]);
        match ctx
            .bot
            .send_document(ctx.chat, InputFile::file(&out_path))
            .caption(caption)
            .await
        {
            Ok(_) => {
                ctx.edit_with_kb(
                    &tf(lang, "job.done", &[&id.to_string(), &sz]),
                    page_back_kb(2, lang),
                )
                .await;
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.hd_send_failed",
                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

/// Unduh berkas Telegram ke memori (v36, dipakai /topdf & /cekgambar).
/// `None` = gagal, pesan sudah dikirim lewat ctx.
async fn download_tg_bytes(
    ctx: &crate::JobCtx,
    file_id: FileId,
    file_size: Option<u64>,
    max_in: u64,
    lang: Lang,
) -> Option<Vec<u8>> {
    let id = ctx.job_id;
    if file_size.is_some_and(|sz| sz > max_in) {
        ctx.edit_with_kb(
            &tf(
                lang,
                "media.too_big",
                &[
                    &fmt_bytes(file_size.unwrap_or(0)),
                    &(max_in / 1_048_576).to_string(),
                ],
            ),
            page_back_kb(2, lang),
        )
        .await;
        return None;
    }
    let tg_file = match ctx.bot.get_file(file_id).await {
        Ok(f) => f,
        Err(e) => {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.img_info_failed",
                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                ),
                page_back_kb(2, lang),
            )
            .await;
            return None;
        }
    };
    if u64::from(tg_file.size) > max_in {
        ctx.edit_with_kb(
            &tf(
                lang,
                "tool.img_too_big",
                &[&id.to_string(), &(max_in / 1_048_576).to_string()],
            ),
            page_back_kb(2, lang),
        )
        .await;
        return None;
    }
    let mut cursor = Cursor::new(Vec::<u8>::new());
    if ctx
        .bot
        .download_file(&tg_file.path, &mut cursor)
        .await
        .is_err()
    {
        ctx.edit_with_kb(
            &tf(lang, "tool.img_dl_failed", &[&id.to_string(), "Telegram"]),
            page_back_kb(2, lang),
        )
        .await;
        return None;
    }
    let bytes = cursor.into_inner();
    if bytes.is_empty() {
        ctx.edit_with_kb(
            &tf(lang, "tool.img_empty", &[&id.to_string()]),
            page_back_kb(2, lang),
        )
        .await;
        return None;
    }
    Some(bytes)
}

/// Hapus metadata EXIF dari byte gambar via ffmpeg (v36, /cekgambar):
/// tulis ke temp, re-encode + `-map_metadata -1`, baca kembali. `None`
/// bila gagal — pemanggil membatalkan (jangan kirim foto ber-EXIF ke
/// pihak ketiga bila strip gagal). Re-encode wajib: `-c copy` TIDAK
/// menghapus EXIF (segmen APP1/tEXt adalah bagian bitstream).
async fn strip_exif_bytes(
    ffmpeg_bin: &str,
    dir: &std::path::Path,
    bytes: &[u8],
    ext: &str,
    cancel: &CancellationToken,
    lang: Lang,
) -> Option<Vec<u8>> {
    let in_path = dir.join(format!("in.{ext}"));
    let out_path = dir.join(format!("stripped.{ext}"));
    if tokio::fs::write(&in_path, bytes).await.is_err() {
        return None;
    }
    let mut args: Vec<std::ffi::OsString> = vec![
        "-y".into(),
        "-i".into(),
        in_path.as_os_str().into(),
        "-map_metadata".into(),
        "-1".into(),
    ];
    match ext {
        "jpg" | "jpeg" => {
            args.extend(["-q:v".into(), "2".into()]);
        }
        "webp" => {
            args.extend(["-lossless".into(), "1".into()]);
        }
        _ => {}
    }
    args.push(out_path.as_os_str().into());
    if run_hd_cmd(
        ffmpeg_bin,
        &args,
        std::time::Duration::from_secs(30),
        cancel,
        "EXIF",
        lang,
    )
    .await
    .is_err()
    {
        return None;
    }
    tokio::fs::read(&out_path)
        .await
        .ok()
        .filter(|b| !b.is_empty())
}

/// Bangun body multipart/form-data manual (reqwest tanpa fitur multipart).
fn multipart_file_body(
    boundary: &str,
    field: &str,
    filename: &str,
    mime: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

const SAUCENAO_SEARCH_URL: &str = "https://saucenao.com/search.php";
const YANDEX_IMAGES_SEARCH_URL: &str = "https://yandex.com/images/search";

fn saucenao_header_diag(v: &serde_json::Value, api_key: &str) -> (Option<i64>, Option<String>) {
    let header = v.get("header");
    let status = header
        .and_then(|h| h.get("status"))
        .and_then(|s| s.as_i64());
    let msg = header
        .and_then(|h| h.get("message"))
        .and_then(|m| m.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            let cleaned = if api_key.is_empty() {
                raw.to_string()
            } else {
                raw.replace(api_key, "[REDACTED]")
            };
            crate::errsafe::sanitize(&cleaned)
        });
    (status, msg)
}

async fn saucenao_search_at(
    http: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
    bytes: &[u8],
    mime: &str,
) -> Option<Vec<String>> {
    let boundary = format!(
        "----bot{}",
        crate::social::crypto_random_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let body = multipart_file_body(&boundary, "file", "image.jpg", mime, bytes);
    let resp = match http
        .post(endpoint)
        .query(&[
            ("output_type", "2"),
            ("api_key", api_key),
            ("db", "999"),
            ("numres", "5"),
        ])
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            // Strip URL before logging so api_key in the query string never leaks.
            let (is_timeout, is_connect) = (e.is_timeout(), e.is_connect());
            let raw = e.without_url().to_string();
            let reason = crate::errsafe::sanitize(&if api_key.is_empty() {
                raw
            } else {
                raw.replace(api_key, "[REDACTED]")
            });
            tracing::warn!(
                is_timeout,
                is_connect,
                reason = %reason,
                "SauceNAO request failed"
            );
            return None;
        }
    };
    let http_status = resp.status().as_u16();
    if !resp.status().is_success() {
        let parsed = resp.json::<serde_json::Value>().await.ok();
        let (header_status, header_message) = parsed
            .as_ref()
            .map(|v| saucenao_header_diag(v, api_key))
            .unwrap_or((None, None));
        tracing::warn!(
            http_status,
            ?header_status,
            header_message = header_message.as_deref().unwrap_or(""),
            "SauceNAO HTTP non-2xx"
        );
        return None;
    }
    let v: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => {
            tracing::warn!(http_status, "SauceNAO invalid JSON body");
            return None;
        }
    };
    let (header_status, header_message) = saucenao_header_diag(&v, api_key);
    // SauceNAO signals API errors with header.status < 0 even on HTTP 200.
    if header_status.is_some_and(|st| st < 0) {
        tracing::warn!(
            http_status,
            ?header_status,
            header_message = header_message.as_deref().unwrap_or(""),
            "SauceNAO API rejected request"
        );
        return None;
    }
    let Some(results) = v.get("results").and_then(|r| r.as_array()) else {
        tracing::warn!(
            http_status,
            ?header_status,
            header_message = header_message.as_deref().unwrap_or(""),
            "SauceNAO response missing results array"
        );
        return None;
    };
    let mut out = Vec::new();
    for r in results {
        let Some(sim) = r
            .get("header")
            .and_then(|h| h.get("similarity"))
            .and_then(|s| {
                s.as_str()
                    .and_then(|raw| raw.parse::<f64>().ok())
                    .or_else(|| s.as_f64())
            })
        else {
            continue;
        };
        if !sim.is_finite() || sim < 60.0 {
            continue;
        }
        let Some(data) = r.get("data") else {
            continue;
        };
        let title = data
            .get("title")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                data.get("creator")
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("tanpa judul");
        let link = data
            .get("ext_urls")
            .and_then(|x| x.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        out.push(if link.is_empty() {
            format!("{title} ({sim:.0}%)")
        } else {
            format!("{title} ({sim:.0}%) - {link}")
        });
        if out.len() >= 3 {
            break;
        }
    }
    Some(out)
}

/// Validasi apakah URL akhir Yandex Images benar-benar halaman hasil pencarian
/// gambar balik (v49) — bukan halaman kosong `https://yandex.com/images/search`
/// dan bukan halaman captcha.
///
/// Format URL hasil Yandex CBIR yang sah (terverifikasi):
/// - unggahan `upfile` dialihkan ke `https://yandex.com/images/search?cbir_id=<batch>/<token>&rpt=imageview...`
/// - pencarian via URL memakai `https://yandex.com/images/search?rpt=imageview&url=https://...`
pub(crate) fn is_yandex_result_url(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("showcaptcha") || lower.contains("checkcaptcha") {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    if !matches!(
        parsed.host_str(),
        Some("yandex.com" | "www.yandex.com" | "yandex.ru" | "www.yandex.ru")
    ) {
        return false;
    }
    if !matches!(parsed.path(), "/images/search" | "/images/search/") {
        return false;
    }
    let mut has_cbir_id = false;
    let mut is_imageview = false;
    let mut has_img_url = false;
    for (k, v) in parsed.query_pairs() {
        let val = v.trim();
        if k == "cbir_id" && !val.is_empty() && !val.chars().any(char::is_whitespace) {
            has_cbir_id = true;
        } else if k == "rpt" && val.eq_ignore_ascii_case("imageview") {
            is_imageview = true;
        } else if (k == "url" || k == "img_url")
            && (val.starts_with("https://") || val.starts_with("http://"))
            && url::Url::parse(val).is_ok()
        {
            has_img_url = true;
        }
    }
    has_cbir_id || (is_imageview && has_img_url)
}

/// Cadangan Yandex Images tanpa key (v36, no. 102; validasi diperketat v49):
/// unggah file, ikuti redirect ke halaman hasil. Best-effort — Yandex sering
/// minta captcha atau mengembalikan halaman pencarian kosong; keduanya ditolak.
async fn yandex_search(http: &reqwest::Client, bytes: &[u8], mime: &str) -> Option<String> {
    yandex_search_at(http, YANDEX_IMAGES_SEARCH_URL, bytes, mime).await
}

async fn yandex_search_at(
    http: &reqwest::Client,
    endpoint: &str,
    bytes: &[u8],
    mime: &str,
) -> Option<String> {
    let boundary = format!(
        "----bot{}",
        crate::social::crypto_random_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let body = multipart_file_body(&boundary, "upfile", "image.jpg", mime, bytes);
    let resp = http
        .post(endpoint)
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .ok()?;
    let final_url = resp.url().to_string();
    if resp.status().is_success() && is_yandex_result_url(&final_url) {
        Some(final_url)
    } else {
        None
    }
}

async fn resolve_cekgambar<FY, FutY>(
    http: &reqwest::Client,
    saucenao_endpoint: &str,
    saucenao_key: Option<&str>,
    bytes: &[u8],
    mime: &str,
    lang: Lang,
    yandex_fallback: FY,
) -> String
where
    FY: FnOnce() -> FutY,
    FutY: std::future::Future<Output = Option<String>>,
{
    if let Some(key) = saucenao_key {
        match saucenao_search_at(http, saucenao_endpoint, key, bytes, mime).await {
            Some(hits) if !hits.is_empty() => {
                return tf(lang, "tool.cekgambar_found", &[&hits.join("\n")]);
            }
            Some(_) => return t(lang, "tool.cekgambar_not_found").to_string(),
            None => {}
        }
    }
    match yandex_fallback().await {
        Some(link) => tf(lang, "tool.cekgambar_fallback", &[&link]),
        None => t(lang, "tool.cekgambar_unavailable").to_string(),
    }
}

/// Hapus EXIF lalu cari sumber gambar via SauceNAO (fallback Yandex jika gagal) tanpa menyimpan file.
pub(crate) async fn start_cekgambar(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    file_id: FileId,
    file_size: Option<u64>,
    ext: String,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    // v70 audit: begin_job sudah memotong kuota; check_quota_only dobel.
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        t(lang, "menu.btn.cekgambar").to_string(),
        t(lang, "menu.btn.cekgambar"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        let dir = unique_temp_dir(&cfg.download_dir, "cekgambar", id);
        let _ = tokio::fs::create_dir_all(&dir).await;
        let max_in = cfg.max_file_bytes().min(TELEGRAM_GETFILE_MAX_BYTES);
        let Some(bytes) = download_tg_bytes(&ctx, file_id, file_size, max_in, lang).await else {
            cleanup(None, &dir).await;
            return;
        };
        // Privasi: hapus EXIF SEBELUM diteruskan ke pihak ketiga.
        let mime = match ext.as_str() {
            "png" => "image/png",
            "webp" => "image/webp",
            _ => "image/jpeg",
        };
        let Some(clean) =
            strip_exif_bytes(&cfg.ffmpeg_bin, &dir, &bytes, &ext, &cancel, lang).await
        else {
            ctx.edit_with_kb(
                &tf(lang, "tool.img_dl_failed", &[&id.to_string(), "EXIF"]),
                page_back_kb(2, lang),
            )
            .await;
            cleanup(None, &dir).await;
            return;
        };
        let result_text = resolve_cekgambar(
            &ctx.state.http,
            SAUCENAO_SEARCH_URL,
            cfg.saucenao_api_key.as_deref(),
            &clean,
            mime,
            lang,
            || yandex_search(&ctx.state.http, &clean, mime),
        )
        .await;
        ctx.edit_with_kb(&result_text, page_back_kb(2, lang)).await;
        cleanup(None, &dir).await;
    });
    Ok(())
}

/// Hasil cek keamanan link (v36, no. 152).
enum CekAmanVerdict {
    /// Tampak aman (ada riwayat scan bersih / GSB bersih).
    Safe(String),
    /// Terindikasi berbahaya.
    Risky(String),
    /// Pernah dipindai tapi tanpa verdict yang bisa dipakai.
    Unknown(String),
    /// Tidak bisa diperiksa saat ini.
    Failed(String),
}

/// Cari di urlscan.io Search API tanpa key (v36, no. 152):
/// `Ok(Some((waktu, tautan, verdict)))` = ada hit; `Ok(None)` = 0 hit;
/// `Err(())` = API tidak menjawab. Search API tidak menjanjikan verdict —
/// bila field verdict tidak ada, laporkan riwayat scan saja tanpa klaim
/// aman/berbahaya.
async fn urlscan_search(
    http: &reqwest::Client,
    domain: &str,
) -> Result<Option<(String, String, Option<bool>)>, ()> {
    let url = format!("https://urlscan.io/api/v1/search/?q=page.domain:{domain}");
    let resp = http
        .get(&url)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|_| ())?;
    if !resp.status().is_success() {
        return Err(());
    }
    let v: serde_json::Value = resp.json().await.map_err(|_| ())?;
    let Some(first) = v
        .get("results")
        .and_then(|r| r.as_array())
        .and_then(|a| a.first())
    else {
        return Ok(None);
    };
    let time = first
        .get("task")
        .and_then(|t| t.get("time"))
        .and_then(|x| x.as_str())
        .unwrap_or("-")
        .to_string();
    let uuid = first
        .get("_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let link = if uuid.is_empty() {
        String::new()
    } else {
        format!("https://urlscan.io/result/{uuid}/")
    };
    let verdict = first
        .get("verdicts")
        .and_then(|x| x.get("overall"))
        .and_then(|x| x.get("malicious"))
        .and_then(|x| x.as_bool());
    Ok(Some((time, link, verdict)))
}

/// Submit scan urlscan.io + poll hasil (butuh key, v36 no. 152).
/// Poll maks ~60 detik. Kembalikan verdict malicious bila berhasil.
async fn urlscan_scan(http: &reqwest::Client, api_key: &str, url: &str) -> Option<bool> {
    let resp = http
        .post("https://urlscan.io/api/v1/scan/")
        .header("API-Key", api_key)
        .json(&serde_json::json!({"url": url, "visibility": "public"}))
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: serde_json::Value = resp.json().await.ok()?;
    let uuid = v.get("uuid")?.as_str()?.to_string();
    for _ in 0..12 {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let r = http
            .get(format!("https://urlscan.io/api/v1/result/{uuid}/"))
            .timeout(std::time::Duration::from_secs(20))
            .send()
            .await
            .ok()?;
        if r.status().as_u16() == 404 {
            continue;
        }
        if !r.status().is_success() {
            return None;
        }
        let rv: serde_json::Value = r.json().await.ok()?;
        if let Some(m) = rv
            .get("verdicts")
            .and_then(|x| x.get("overall"))
            .and_then(|x| x.get("malicious"))
            .and_then(|x| x.as_bool())
        {
            return Some(m);
        }
        return None;
    }
    None
}

/// Cek Google Safe Browsing v4 (v36, no. 152): `Some(true)` = ada
/// ancaman, `Some(false)` = bersih, `None` = API tidak menjawab.
async fn gsb_check(http: &reqwest::Client, api_key: &str, url: &str) -> Option<bool> {
    let resp = http
        .post(format!(
            "https://safebrowsing.googleapis.com/v4/threatMatches:find?key={api_key}"
        ))
        .json(&serde_json::json!({
            "client": {"clientId": "freetools-bot", "clientVersion": "36"},
            "threatInfo": {
                "threatTypes": ["MALWARE", "SOCIAL_ENGINEERING", "UNWANTED_SOFTWARE", "POTENTIALLY_HARMFUL_APPLICATION"],
                "platformTypes": ["ANY_PLATFORM"],
                "threatEntryTypes": ["URL"],
                "threatEntries": [{"url": url}]
            }
        }))
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: serde_json::Value = resp.json().await.ok()?;
    Some(
        v.get("matches")
            .and_then(|m| m.as_array())
            .is_some_and(|a| !a.is_empty()),
    )
}

/// Cek keamanan link (v36, no. 152): urlscan Search (tanpa key) dulu;
/// bila tidak ada hit dan key urlscan ada -> submit + poll; bila urlscan
/// tidak menjawab dan key GSB ada -> Safe Browsing; bila semua tidak
/// tersedia -> pesan ramah, bukan crash. Jangan submit URL sensitif —
/// scan urlscan bersifat publik.
pub(crate) async fn start_cekaman(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    // SSRF dulu: URL pribadi/lokal tidak boleh dicek.
    let url = match crate::ssrf::validate_public_url(raw_url).await {
        Ok(u) => u,
        Err(_) => {
            bot.send_message(chat, t(lang, "tool.cekaman_private"))
                .reply_markup(page_back_kb(2, lang))
                .await?;
            return Ok(());
        }
    };
    let domain = url::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default();
    let status = bot
        .send_message(chat, tf(lang, "tool.cekaman_checking", &[&domain]))
        .await?;
    tokio::spawn(async move {
        let http = state.http.clone();
        let urlscan_key = state.config.urlscan_api_key.clone();
        let gsb_key = state.config.google_safe_browsing_api_key.clone();
        let verdict = match urlscan_search(&http, &domain).await {
            Ok(Some((time, link, Some(true)))) => CekAmanVerdict::Risky(format!(
                "Domain: {domain}\nTerakhir dipindai: {time}\nHasil: {link}"
            )),
            Ok(Some((time, link, Some(false)))) => CekAmanVerdict::Safe(format!(
                "Domain: {domain}\nTerakhir dipindai: {time}\nHasil: {link}"
            )),
            Ok(Some((time, link, None))) => {
                if link.is_empty() {
                    CekAmanVerdict::Unknown(format!("Domain: {domain}"))
                } else {
                    CekAmanVerdict::Unknown(format!(
                        "Domain: {domain}\nTerakhir dipindai: {time}\nHasil: {link}"
                    ))
                }
            }
            Ok(None) => {
                // 0 hit: submit scan baru bila ada key urlscan, kalau
                // tidak, laporkan belum pernah dipindai (bukan error).
                if let Some(key) = urlscan_key.as_deref() {
                    match urlscan_scan(&http, key, &url).await {
                        Some(true) => CekAmanVerdict::Risky(format!(
                            "Domain: {domain}\nSumber: urlscan.io (scan baru)"
                        )),
                        Some(false) => CekAmanVerdict::Safe(format!(
                            "Domain: {domain}\nSumber: urlscan.io (scan baru)"
                        )),
                        None => CekAmanVerdict::Failed(url.clone()),
                    }
                } else {
                    CekAmanVerdict::Unknown(format!("Domain: {domain}"))
                }
            }
            Err(()) => {
                // urlscan tidak menjawab: coba GSB bila ada key.
                if let Some(key) = gsb_key.as_deref() {
                    match gsb_check(&http, key, &url).await {
                        Some(true) => CekAmanVerdict::Risky(format!(
                            "Domain: {domain}\nSumber: Google Safe Browsing"
                        )),
                        Some(false) => CekAmanVerdict::Safe(format!(
                            "Domain: {domain}\nSumber: Google Safe Browsing"
                        )),
                        None => CekAmanVerdict::Failed(url.clone()),
                    }
                } else if urlscan_key.is_none() {
                    // Tidak ada key apa pun: pesan "belum dikonfigurasi".
                    let _ = bot
                        .edit_message_text(chat, status.id, t(lang, "tool.cekaman_unconfigured"))
                        .reply_markup(page_back_kb(2, lang))
                        .await;
                    return;
                } else {
                    CekAmanVerdict::Failed(url.clone())
                }
            }
        };
        let text = match verdict {
            CekAmanVerdict::Safe(d) => tf(lang, "tool.cekaman_safe", &[&d]),
            CekAmanVerdict::Risky(d) => tf(lang, "tool.cekaman_risky", &[&d]),
            CekAmanVerdict::Unknown(d) => tf(lang, "tool.cekaman_unknown", &[&d]),
            CekAmanVerdict::Failed(u) => tf(
                lang,
                "tool.cekaman_failed",
                &[&crate::errsafe::safe_err(&u)],
            ),
        };
        let _ = bot
            .edit_message_text(chat, status.id, text)
            .reply_markup(page_back_kb(2, lang))
            .await;
    });
    Ok(())
}

pub(crate) async fn start_sfx(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_query: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let query = match tiiezhu::validate_query(raw_query) {
        Ok(q) => q,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                .reply_markup(page_back_kb(1, lang))
                .await?;
            return Ok(());
        }
    };
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(
            chat,
            tf(lang, "tool.sfx_searching", &[&truncate(&query, 70)]),
        )
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.search_sfx(&query, &cancel).await {
            Ok(res) => {
                let mut lines = vec![tf(
                    lang,
                    "tool.sfx_title",
                    &[&truncate(&query, 60), &res.source],
                )];
                let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
                let mut cur_row = Vec::new();
                for (i, item) in res.items.iter().take(8).enumerate() {
                    let num = i + 1;
                    lines.push(format!("{num}. {}", truncate(&item.title, 70)));
                    let pid = state.put_pending(format!("{}|{}", item.title, item.audio_url), uid);
                    cur_row.push(InlineKeyboardButton::callback(
                        tf(lang, "tool.sfx_btn", &[&num.to_string()]),
                        format!("sfx:{pid}"),
                    ));
                    if cur_row.len() == 4 {
                        rows.push(std::mem::take(&mut cur_row));
                    }
                }
                if !cur_row.is_empty() {
                    rows.push(cur_row);
                }
                rows.push(vec![
                    InlineKeyboardButton::callback(
                        format!("⬅️ {}", t(lang, "menu.group.musik")),
                        "menu:g:musik",
                    ),
                    InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
                ]);
                lines.push(t(lang, "tool.sfx_pick").into());
                let _ = bot
                    .edit_message_text(chat, status.id, lines.join("\n"))
                    .reply_markup(InlineKeyboardMarkup::new(rows))
                    .await;
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        format!("❌ {}", crate::errsafe::safe_err(&e)),
                    )
                    .reply_markup(page_back_kb(1, lang))
                    .await;
            }
        }
    });
    Ok(())
}

pub(crate) async fn start_sfx_download(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    title: String,
    audio_url: String,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        title.clone(),
        t(lang, "tool.job_sfx"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(1, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.stage(None, t(lang, "stage.dl_sfx"));
        ctx.edit(&tf(
            lang,
            "tool.sfx_downloading",
            &[&id.to_string(), &truncate(&title, 60)],
        ))
        .await;

        let dir = unique_temp_dir(&cfg.download_dir, "sfx", id);
        match ctx
            .state
            .tiiezhu
            .download_media_to_dir(
                &audio_url,
                &dir,
                &title,
                "mp3",
                cfg.max_file_bytes(),
                60,
                &cancel,
            )
            .await
        {
            Ok((path, size, _)) => {
                let sz = fmt_bytes(size);
                match ctx
                    .bot
                    .send_audio(ctx.chat, InputFile::file(&path))
                    .title(truncate(&title, 64))
                    .performer(t(lang, "tool.sfx_performer"))
                    .caption(truncate(
                        &tf(lang, "tool.sfx_caption", &[&title, &sz]),
                        1020,
                    ))
                    .await
                {
                    Ok(_) => {
                        ctx.edit_with_kb(
                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                            page_back_kb(1, lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.send_audio_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            page_back_kb(1, lang),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), page_back_kb(1, lang))
                    .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

pub(crate) async fn start_screenshot(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    device: SsDevice,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let url = match omniget::validate_url(raw_url) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                format!(
                    "⚠️ {}",
                    tf(lang, "common.invalid_url", &[&crate::errsafe::safe_err(&e)])
                ),
            )
            .reply_markup(page_back_kb(2, lang))
            .await?;
            return Ok(());
        }
    };
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        format!("SS {} {}", device.label(), url),
        "Screenshot",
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.screenshot"));
        ctx.edit(&tf(
            lang,
            "tool.ss_taking",
            &[&id.to_string(), device.label(), &truncate(&url, 60)],
        ))
        .await;

        let ss = match ctx
            .state
            .tiiezhu
            .resolve_screenshot(&url, device, &cancel)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), page_back_kb(2, lang))
                    .await;
                return;
            }
        };

        let img = match ctx
            .state
            .tiiezhu
            .download_image_bytes(&ss.image_url, cfg.max_file_bytes(), &cancel)
            .await
        {
            Ok(i) => i,
            Err(e) => {
                ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), page_back_kb(2, lang))
                    .await;
                return;
            }
        };

        let sz = fmt_bytes(img.bytes.len() as u64);
        let fname = format!("screenshot_{}_{id}.{}", ss.device, img.ext);
        let caption = truncate(
            &tf(
                lang,
                "tool.ss_caption",
                &[
                    device.label(),
                    &ss.width.to_string(),
                    &ss.height.to_string(),
                    &sz,
                    &ss.url,
                    &ss.source,
                ],
            ),
            1020,
        );
        let sent = if (img.bytes.len() as u64) <= TELEGRAM_PHOTO_MAX_BYTES {
            ctx.bot
                .send_photo(ctx.chat, InputFile::memory(img.bytes).file_name(fname))
                .caption(caption)
                .await
        } else {
            ctx.bot
                .send_document(ctx.chat, InputFile::memory(img.bytes).file_name(fname))
                .caption(caption)
                .await
        };
        match sent {
            Ok(_) => {
                ctx.edit_with_kb(
                    &tf(lang, "job.done", &[&id.to_string(), &sz]),
                    page_back_kb(2, lang),
                )
                .await;
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.ss_send_failed",
                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

pub(crate) async fn start_qr(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_input: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let text = raw_input.trim().to_string();
    if text.is_empty() {
        bot.send_message(chat, t(lang, "tool.qr_empty"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot.send_message(chat, t(lang, "tool.qr_creating")).await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.generate_qr(&text, &cancel).await {
            Ok(qr) => {
                let caption = truncate(
                    &tf(
                        lang,
                        "tool.qr_caption",
                        &[
                            &qr.width.to_string(),
                            &qr.height.to_string(),
                            &qr.source,
                            &text,
                        ],
                    ),
                    1020,
                );
                match bot
                    .send_photo(
                        chat,
                        InputFile::memory(qr.png_bytes).file_name("qrcode.png"),
                    )
                    .caption(caption)
                    .await
                {
                    Ok(_) => {
                        let _ = bot
                            .edit_message_text(chat, status.id, t(lang, "tool.qr_done"))
                            .reply_markup(page_back_kb(2, lang))
                            .await;
                    }
                    Err(e) => {
                        let _ = bot
                            .edit_message_text(
                                chat,
                                status.id,
                                tf(
                                    lang,
                                    "tool.qr_send_failed",
                                    &[&crate::errsafe::safe_err(&e)],
                                ),
                            )
                            .reply_markup(page_back_kb(2, lang))
                            .await;
                    }
                }
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        format!("❌ {}", crate::errsafe::safe_err(&e)),
                    )
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
        }
    });
    Ok(())
}

pub(crate) fn format_bypass_result(
    lang: Lang,
    res: &tiiezhu::BypassApiResponse,
) -> (String, InlineKeyboardMarkup) {
    let method_label = match res.method.as_str() {
        "redirect" => "HTTP Redirect".to_string(),
        "deterministic" => t(lang, "tool.bypass_method_deterministic").to_string(),
        "llm" => t(lang, "tool.bypass_method_llm").to_string(),
        other => other.to_string(),
    };
    let mut lines = vec![
        t(lang, "tool.bypass_title").to_string(),
        String::new(),
        tf(lang, "tool.bypass_dest", &[&res.destination_url]),
        tf(lang, "tool.bypass_method", &[&method_label]),
    ];
    if !res.warnings.is_empty() {
        lines.push(String::new());
        lines.push(t(lang, "tool.bypass_warnings").into());
        for w in &res.warnings {
            lines.push(format!("• {w}"));
        }
    }
    let mut rows = Vec::new();
    if let Ok(u) = reqwest::Url::parse(&res.destination_url) {
        if matches!(u.scheme(), "http" | "https") {
            rows.push(vec![InlineKeyboardButton::url(
                t(lang, "tool.bypass_open_btn"),
                u,
            )]);
        }
    }
    rows.push(vec![
        InlineKeyboardButton::callback(format!("⬅️ {}", t(lang, "menu.group.foto")), "menu:g:foto"),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);
    (
        truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16),
        InlineKeyboardMarkup::new(rows),
    )
}

pub(crate) async fn start_bypass(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        bot.send_message(chat, t(lang, "tool.bypass_prompt"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let url = match crate::ssrf::validate_public_url(trimmed).await {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                format!(
                    "⚠️ {}",
                    tf(lang, "common.invalid_url", &[&crate::errsafe::safe_err(&e)])
                ),
            )
            .reply_markup(page_back_kb(2, lang))
            .await?;
            return Ok(());
        }
    };
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "tool.bypass_inactive"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let status = bot
        .send_message(chat, t(lang, "tool.bypass_checking"))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.bypass_link(&url, &cancel).await {
            Ok(res) => {
                let (text, kb) = format_bypass_result(lang, &res);
                let _ = bot
                    .edit_message_text(chat, status.id, text)
                    .reply_markup(kb)
                    .await;
            }
            Err(e) => {
                let safe = crate::errsafe::safe_err(&e);
                let msg = if safe.starts_with("🛡️")
                    || safe.starts_with("🔒")
                    || safe.starts_with("📦")
                    || safe.starts_with("ℹ️")
                {
                    safe
                } else {
                    tf(lang, "tool.bypass_failed", &[&safe])
                };
                let _ = bot
                    .edit_message_text(chat, status.id, msg)
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
        }
    });
    Ok(())
}

// ============================================================================
// Dashboard Anggota Tiiezhu (/daftar & /start reg_<KODE>)
// ============================================================================

const CANONICAL_MEMBER_DASHBOARD_URL: &str = "https://tiiezhu.my.id/member";

pub(crate) fn member_dashboard_url(api_base_url: Option<&str>) -> String {
    if let Some(raw) = api_base_url.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.len() > 8 && raw[..8].eq_ignore_ascii_case("https://") {
            return format!("{}/member", raw.trim_end_matches('/'));
        }
    }
    CANONICAL_MEMBER_DASHBOARD_URL.to_string()
}

pub(crate) fn daftar_kb(lang: Lang, dashboard_url: &str) -> InlineKeyboardMarkup {
    let mut rows = Vec::new();
    if let Ok(u) = reqwest::Url::parse(dashboard_url) {
        if matches!(u.scheme(), "http" | "https") {
            rows.push(vec![InlineKeyboardButton::url(
                t(lang, "social.daftar_open"),
                u,
            )]);
        }
    }
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "tool.back_menu"),
        "menu:main",
    )]);
    InlineKeyboardMarkup::new(rows)
}

pub(crate) fn daftar_guide_text(
    lang: Lang,
    info: Option<&tiiezhu::PublicInfoResponse>,
    _dashboard_url: &str,
) -> String {
    // Teks panduan TIDAK memuat URL dashboard (hanya tombol daftar_kb yang
    // membawanya sebagai URL tombol) — dijaga oleh test v27.
    let max_per_day = info.and_then(|i| i.member_max_keys_per_day).unwrap_or(50);
    let max_active = info.and_then(|i| i.member_max_active_keys).unwrap_or(50);
    let daily_limit = info.and_then(|i| i.member_daily_limit).unwrap_or(50);
    tf(
        lang,
        "tool.daftar_guide",
        &[
            &max_per_day.to_string(),
            &max_active.to_string(),
            &daily_limit.to_string(),
        ],
    )
}

pub(crate) fn register_confirm_result_ui(
    lang: Lang,
    res: anyhow::Result<tiiezhu::MemberRegisterConfirmResponse>,
    dashboard_url: &str,
) -> (String, InlineKeyboardMarkup) {
    match res {
        Ok(ok) => {
            let mut rows = Vec::new();
            let valid_url = reqwest::Url::parse(&ok.login_url)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"));
            if let Some(u) = valid_url {
                rows.push(vec![InlineKeyboardButton::url(
                    t(lang, "social.daftar_open"),
                    u,
                )]);
            } else if let Ok(u) = reqwest::Url::parse(dashboard_url) {
                rows.push(vec![InlineKeyboardButton::url(
                    t(lang, "social.daftar_open"),
                    u,
                )]);
            }
            rows.push(vec![InlineKeyboardButton::callback(
                t(lang, "menu.btn.open_menu"),
                "menu:main",
            )]);
            let text = t(lang, "tool.register_ok").to_string();
            (text, InlineKeyboardMarkup::new(rows))
        }
        Err(e) => {
            let safe = crate::errsafe::safe_err(&e);
            let text = tf(lang, "tool.register_failed", &[&safe]);
            (text, daftar_kb(lang, dashboard_url))
        }
    }
}

pub(crate) async fn start_member_daftar(
    bot: Bot,
    chat: ChatId,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let dashboard_url = member_dashboard_url(state.config.tiiezhu_api_url.as_deref());
    let info = if state.tiiezhu.has_url() {
        let cancel = CancellationToken::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            state.tiiezhu.public_info(&cancel),
        )
        .await
        .ok()
        .and_then(Result::ok)
    } else {
        None
    };
    let text = daftar_guide_text(lang, info.as_ref(), &dashboard_url);
    bot.send_message(chat, text)
        .reply_markup(daftar_kb(lang, &dashboard_url))
        .await?;
    Ok(())
}

pub(crate) async fn start_member_register_confirm(
    bot: Bot,
    chat: ChatId,
    telegram_user_id: i64,
    username: Option<String>,
    first_name: Option<String>,
    raw_code: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(telegram_user_id as u64);
    let dashboard_url = member_dashboard_url(state.config.tiiezhu_api_url.as_deref());
    let code = raw_code.trim().to_string();
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "tool.register_unavailable"))
            .reply_markup(daftar_kb(lang, &dashboard_url))
            .await?;
        return Ok(());
    }
    let status = bot
        .send_message(chat, t(lang, "tool.register_verifying"))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        let res = state
            .tiiezhu
            .confirm_member_register(
                &code,
                telegram_user_id,
                username.as_deref(),
                first_name.as_deref(),
                &cancel,
            )
            .await;
        // Jangan pernah catat code, login_token, atau login_url ke log!
        if let Err(ref e) = res {
            tracing::warn!(
                telegram_user_id,
                error = %crate::errsafe::safe_err(e),
                "Konfirmasi pendaftaran anggota (/v1/members/register/confirm) gagal"
            );
        }
        // v29: pendaftaran anggota berhasil → tandai Member di registri sosial
        // (status Guest/Member di /status + alur kuota habis).
        if res.is_ok() {
            if let Ok(mut store) = state.social.lock() {
                store.set_member(telegram_user_id as u64, crate::social::now_unix());
            }
        }
        let (text, kb) = register_confirm_result_ui(lang, res, &dashboard_url);
        let _ = bot
            .edit_message_text(chat, status.id, text)
            .reply_markup(kb)
            .await;
    });
    Ok(())
}

pub(crate) async fn start_ampreset(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let url = raw_url.trim().to_string();
    let status = bot
        .send_message(chat, t(lang, "tool.ampreset_extracting"))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.resolve_ampreset(&url, &cancel).await {
            Ok(am) => {
                let mut lines = vec![tf(lang, "tool.ampreset_title", &[&am.title])];
                if let Some(ref desc) = am.description {
                    lines.push(tf(lang, "tool.ampreset_detail", &[desc]));
                }
                if let Some(ref ver) = am.am_version {
                    lines.push(tf(lang, "tool.ampreset_version", &[ver]));
                }
                if !am.projects.is_empty() {
                    lines.push(tf(
                        lang,
                        "tool.ampreset_projects",
                        &[&am.projects.len().to_string()],
                    ));
                    for (i, p) in am.projects.iter().take(10).enumerate() {
                        lines.push(format!("  {}. {p}", i + 1));
                    }
                }
                let link_label = if am.source == "utilityhub-alight" && am.projects.is_empty() {
                    t(lang, "tool.ampreset_src_link")
                } else {
                    t(lang, "tool.ampreset_import_link")
                };
                lines.push(tf(
                    lang,
                    "tool.ampreset_link",
                    &[link_label, &am.canonical_url],
                ));
                lines.push(tf(lang, "tool.ampreset_source", &[&am.source]));
                let card = truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 24);

                if let Some(ref thumb) = am.thumbnail_url {
                    if let Ok(img) = state
                        .tiiezhu
                        .download_image_bytes(thumb, TELEGRAM_PHOTO_MAX_BYTES, &cancel)
                        .await
                    {
                        let _ = bot
                            .send_photo(
                                chat,
                                InputFile::memory(img.bytes)
                                    .file_name(format!("ampreset.{}", img.ext)),
                            )
                            .caption(truncate(
                                &tf(lang, "tool.ampreset_caption", &[&am.title]),
                                1020,
                            ))
                            .await;
                    }
                }
                let _ = bot
                    .edit_message_text(chat, status.id, card)
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        tf(
                            lang,
                            "tool.ampreset_failed",
                            &[&crate::errsafe::safe_err(&e)],
                        ),
                    )
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
        }
    });
    Ok(())
}

// ============================================================================
// AM Generator v34 — owner-only, lewat Tiiezhu API sendiri (POST /v1/am/send
// & /v1/am/verif). Bot TIDAK memanggil NexaDev langsung dan TIDAK butuh
// NEXADEV_API_KEY. Hasil upstream TIDAK PERNAH tampil mentah ke chat —
// selalu lewat tools::sanitize_am_result dulu. Link lengkap & key tidak
// pernah di-log.
// ============================================================================

/// Gate AM Generator v34 (murni, tanpa I/O dan TANPA panggilan API):
/// lolos bila pemakai adalah owner (`ALLOWED_USER_IDS`), ATAU member aktif
/// — flag member lokal (`social.is_member`, ditandai saat pendaftaran/
/// panel Anggota berhasil) ATAU sesi member `tzmbr_` aktif yang masih
/// berlaku di cache memori (v31). Guest/bukan member ditolak di sini,
/// SEBELUM validasi lanjutan maupun panggilan API apa pun, sehingga
/// guest tidak pernah memicu panggilan API. Member yang belum pernah
/// memakai fitur member di bot (belum ada flag/sesi lokal) diarahkan
/// ke /daftar dulu; sekali sesi member aktif, AM langsung bisa dipakai.
pub(crate) fn am_allowed(state: &AppState, uid: u64) -> bool {
    if state.config.is_admin(uid) {
        return true;
    }
    if crate::lock_or_recover(&state.social).is_member(uid) {
        return true;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    state
        .member_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&uid)
        .is_some_and(|c| c.expires_unix > now)
}

/// Error jaringan ke Tiiezhu API (koneksi/timeout) — bukan penolakan API.
fn am_is_net_error(e: &anyhow::Error) -> bool {
    let msg = e.to_string();
    msg.contains("Gagal terhubung ke server Tiiezhu API")
        || msg.contains("tidak merespons (waktu habis)")
}

/// Rate limit API (429 / kode `am_rate_limited`) — diteruskan apa adanya.
fn am_is_rate_limited(e: &anyhow::Error) -> bool {
    match e.downcast_ref::<tiiezhu::TiiezhuClientError>() {
        Some(ce) => ce.status == 429 || ce.code.as_deref() == Some("am_rate_limited"),
        None => false,
    }
}

/// Pesan chat untuk error panggilan AM: kode batas/member lebih dulu
/// (jatah harian, batas global, bukan member), lalu rate limit umum,
/// jaringan, terakhir pesan error aman dari server.
fn am_api_error_text(
    e: &anyhow::Error,
    lang: Lang,
    failed_key: &str,
    rate_limited_key: &str,
) -> String {
    if let Some(ce) = e.downcast_ref::<tiiezhu::TiiezhuClientError>() {
        match ce.code.as_deref() {
            Some("am_daily_limit") => return t(lang, "tool.am_daily_limit").to_string(),
            Some("am_global_limit") => return t(lang, "tool.am_global_limit").to_string(),
            Some("am_member_required") => return t(lang, "tool.amgen_member_only").to_string(),
            _ => {}
        }
    }
    if am_is_rate_limited(e) {
        t(lang, rate_limited_key).to_string()
    } else if am_is_net_error(e) {
        t(lang, "tool.amgen_net_error").to_string()
    } else {
        tf(lang, failed_key, &[&crate::errsafe::safe_err(e)])
    }
}

/// `/amgen <email>`: kirim magic link Alight Motion via Tiiezhu API.
/// Sukses → email disimpan ke pending 15 menit (untuk alur tempel link).
/// TIDAK lewat job gate / kuota harian umum bot (jatah 1x/hari ditegakkan
/// di API); owner dibebaskan dari batas di API (`is_owner=true`).
pub(crate) async fn start_amgen(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_email: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !am_allowed(&state, uid) {
        bot.send_message(chat, t(lang, "tool.amgen_member_only"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let email = raw_email.trim().to_string();
    if !tools::is_valid_email(&email) {
        bot.send_message(chat, t(lang, "tool.amgen_invalid_email"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(chat, tf(lang, "tool.amgen_sending", &[&email]))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        let is_owner = state.config.is_admin(uid);
        match state
            .tiiezhu
            .am_send(&email, uid as i64, is_owner, &cancel)
            .await
        {
            Ok(resp) => {
                // Kontrak: status=false sudah jadi 400 di API; bila tetap
                // lolos sebagai 200, perlakukan sebagai gagal.
                if !resp.status {
                    let clean = tools::sanitize_am_result(&resp.result);
                    let _ = bot
                        .edit_message_text(
                            chat,
                            status.id,
                            tf(lang, "tool.amgen_failed", &[&clean]),
                        )
                        .reply_markup(page_back_kb(2, lang))
                        .await;
                    return;
                }
                state.set_amgen_pending(uid, email.clone());
                let clean = tools::sanitize_am_result(&resp.result);
                let mut text = format!(
                    "{}\n\n{}",
                    tf(lang, "tool.amgen_sent", &[&email]),
                    t(lang, "tool.amgen_sent_hint")
                );
                if !clean.is_empty() {
                    text.push_str(&format!("\n\n{clean}"));
                }
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        truncate(&text, TELEGRAM_MAX_TEXT_CHARS - 24),
                    )
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
            Err(e) => {
                let text =
                    am_api_error_text(&e, lang, "tool.amgen_failed", "tool.amgen_rate_limited");
                let _ = bot
                    .edit_message_text(chat, status.id, text)
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
        }
    });
    Ok(())
}

/// `/amverif <tautan>` / `/amverif <email> <tautan>` (juga alur tempel link
/// biasa saat email tersimpan): verifikasi tautan auth Firebase via API.
/// `email` None → pesan "tidak ada email tersimpan" (tanpa panggilan API).
pub(crate) async fn start_amverif(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    email: Option<String>,
    link: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !am_allowed(&state, uid) {
        bot.send_message(chat, t(lang, "tool.amgen_member_only"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some(email) = email.filter(|e| !e.trim().is_empty()) else {
        bot.send_message(chat, t(lang, "tool.amverif_no_email"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    };
    let email = email.trim().to_string();
    if !tools::is_valid_email(&email) {
        bot.send_message(chat, t(lang, "tool.amgen_invalid_email"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let link = link.trim().to_string();
    if !tools::is_firebase_auth_link(&link) {
        bot.send_message(chat, t(lang, "tool.amverif_not_link"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(chat, t(lang, "tool.amverif_verifying"))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        let is_owner = state.config.is_admin(uid);
        match state
            .tiiezhu
            .am_verif(&email, &link, uid as i64, is_owner, &cancel)
            .await
        {
            Ok(resp) => {
                let clean = tools::sanitize_am_result(&resp.result);
                let text = if resp.status && !clean.is_empty() {
                    tf(lang, "tool.amverif_ok", &[&email, &clean])
                } else if resp.status {
                    tf(lang, "tool.amverif_ok_plain", &[&email])
                } else {
                    // Kontrak: status=false sudah jadi 400 di API.
                    tf(lang, "tool.amverif_failed", &[&clean])
                };
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        truncate(&text, TELEGRAM_MAX_TEXT_CHARS - 24),
                    )
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
            Err(e) => {
                let text =
                    am_api_error_text(&e, lang, "tool.amverif_failed", "tool.amverif_rate_limited");
                let _ = bot
                    .edit_message_text(chat, status.id, text)
                    .reply_markup(page_back_kb(2, lang))
                    .await;
            }
        }
    });
    Ok(())
}

pub(crate) async fn start_canvas(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    kind: CanvasKind,
    raw_text: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let text = raw_text.trim().to_string();
    if text.is_empty() {
        bot.send_message(chat, tf(lang, "tool.canvas_empty", &[kind.label()]))
            .reply_markup(canvas_picker_kb(lang))
            .await?;
        return Ok(());
    }

    if kind == CanvasKind::BratVid {
        let Some((ctx, cancel, guard)) = begin_job(
            bot,
            chat,
            uid,
            format!("BratVid: {text}"),
            "Brat Video",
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
                    ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), canvas_picker_kb(lang)).await;
                    return;
                }
                p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
            };
            ctx.stage(None, t(lang, "stage.render_bratvid"));
            ctx.edit(&tf(lang, "tool.bratvid_rendering", &[&id.to_string()]))
                .await;

            let text_clone = text.clone();
            let frames = match tokio::task::spawn_blocking(move || {
                canvas::render_bratvid_frames(&text_clone)
            })
            .await
            {
                Ok(Ok(f)) => f,
                Ok(Err(e)) => {
                    ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), canvas_picker_kb(lang))
                        .await;
                    return;
                }
                Err(e) => {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "tool.job_failed_plain",
                            &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                        ),
                        canvas_picker_kb(lang),
                    )
                    .await;
                    return;
                }
            };

            let primary_dir = unique_temp_dir(&cfg.download_dir, "bratvid", id);
            let dir = if tokio::fs::create_dir_all(&primary_dir).await.is_ok() {
                primary_dir
            } else {
                let fb = unique_temp_dir(&std::env::temp_dir(), "bratvid", id);
                let _ = tokio::fs::create_dir_all(&fb).await;
                fb
            };
            let out_mp4 = dir.join(format!("bratvid_{id}.mp4"));
            let enc = async {
                for (i, frame) in frames.iter().enumerate() {
                    let fpath = dir.join(format!("frame_{:03}.png", i + 1));
                    tokio::fs::write(&fpath, frame).await?;
                }
                // Hold last frame slightly longer by repeating it twice.
                if let Some(last) = frames.last() {
                    for extra in 1..=2 {
                        let fpath = dir.join(format!("frame_{:03}.png", frames.len() + extra));
                        tokio::fs::write(&fpath, last).await?;
                    }
                }
                let pattern = dir.join("frame_%03d.png");
                let mut child = tokio::process::Command::new(&cfg.ffmpeg_bin)
                    .args(["-y", "-framerate", "2", "-i"])
                    .arg(&pattern)
                    .args([
                        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-movflags", "+faststart",
                        "-r", "24",
                    ])
                    .arg(&out_mp4)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()?;
                let stderr_task = child
                    .stderr
                    .take()
                    .map(|se| tokio::spawn(omniget::drain_tail(se)));
                let status = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        if let Some(t) = stderr_task { t.abort(); }
                        return Err(omniget::OmnigetError::Cancelled.into());
                    }
                    res = tokio::time::timeout(std::time::Duration::from_secs(45), child.wait()) => {
                        match res {
                            Ok(Ok(s)) => s,
                            Ok(Err(e)) => {
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                                if let Some(t) = stderr_task { t.abort(); }
                                return Err(e.into());
                            }
                            Err(_) => {
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                                if let Some(t) = stderr_task { t.abort(); }
                                anyhow::bail!("{}", t(lang, "tool.bratvid_timeout"));
                            }
                        }
                    }
                };
                let _err = match stderr_task {
                    Some(t) => t.await.unwrap_or_default(),
                    None => String::new(),
                };
                if !status.success() {
                    anyhow::bail!("{}", t(lang, "tool.bratvid_ffmpeg_failed"));
                }
                Ok::<std::path::PathBuf, anyhow::Error>(out_mp4.clone())
            }
            .await;

            match enc {
                Ok(mp4) => {
                    let cap = truncate(&tf(lang, "tool.bratvid_caption", &[&text]), 1020);
                    match ctx
                        .bot
                        .send_video(ctx.chat, InputFile::file(&mp4))
                        .caption(cap)
                        .await
                    {
                        Ok(_) => {
                            ctx.edit_with_kb(
                                &tf(lang, "tool.bratvid_done", &[&id.to_string()]),
                                canvas_picker_kb(lang),
                            )
                            .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.send_video_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                ),
                                canvas_picker_kb(lang),
                            )
                            .await;
                        }
                    }
                }
                Err(_) => {
                    // Fallback gracefully to final static Brat PNG if ffmpeg fails.
                    if let Some(last) = frames.into_iter().last() {
                        let _ = ctx
                            .bot
                            .send_photo(ctx.chat, InputFile::memory(last).file_name("brat.png"))
                            .caption(truncate(
                                &tf(lang, "tool.brat_fallback_caption", &[&text]),
                                1020,
                            ))
                            .await;
                        ctx.edit_with_kb(
                            &tf(lang, "tool.brat_fallback_done", &[&id.to_string()]),
                            canvas_picker_kb(lang),
                        )
                        .await;
                    }
                }
            }
            cleanup(None, &dir).await;
        });
        return Ok(());
    }

    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(chat, tf(lang, "tool.canvas_rendering", &[kind.label()]))
        .await?;
    tokio::spawn(async move {
        let txt_clone = text.clone();
        match tokio::task::spawn_blocking(move || canvas::render_canvas_png(kind, &txt_clone)).await
        {
            Ok(Ok(png)) => {
                let caption = truncate(
                    &tf(lang, "tool.canvas_caption", &[kind.label(), &text]),
                    1020,
                );
                match bot
                    .send_photo(chat, InputFile::memory(png).file_name("canvas.png"))
                    .caption(caption)
                    .await
                {
                    Ok(_) => {
                        let _ = bot
                            .edit_message_text(
                                chat,
                                status.id,
                                tf(lang, "tool.canvas_done", &[kind.label()]),
                            )
                            .reply_markup(canvas_picker_kb(lang))
                            .await;
                    }
                    Err(e) => {
                        let _ = bot
                            .edit_message_text(
                                chat,
                                status.id,
                                tf(
                                    lang,
                                    "tool.canvas_send_failed",
                                    &[&crate::errsafe::safe_err(&e)],
                                ),
                            )
                            .reply_markup(canvas_picker_kb(lang))
                            .await;
                    }
                }
            }
            Ok(Err(e)) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        format!("❌ {}", crate::errsafe::safe_err(&e)),
                    )
                    .reply_markup(canvas_picker_kb(lang))
                    .await;
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        format!("❌ {}", crate::errsafe::safe_err(&e)),
                    )
                    .reply_markup(canvas_picker_kb(lang))
                    .await;
            }
        }
    });
    Ok(())
}

// ============================================================================
// 5. Stalker Picker Keyboards, Profile Card & Stalker Handlers
// ============================================================================

pub(crate) fn stalk_game_picker_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.game_ff"),
                format!("sg:{}", GamePlatform::FreeFire.code()),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.game_ml"),
                format!("sg:{}", GamePlatform::MobileLegends.code()),
            ),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "tool.game_roblox"),
            format!("sg:{}", GamePlatform::Roblox.code()),
        )],
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.game_genshin"),
                format!("sg:{}", GamePlatform::Genshin.code()),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.game_hsr"),
                format!("sg:{}", GamePlatform::Hsr.code()),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                format!("⬅️ {}", t(lang, "menu.group.game")),
                "menu:g:game",
            ),
            InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
        ],
    ])
}

/// Pemilih Cek Profil (Stalker Sosmed): platform medsos + IG Story +
/// Cek ID + grup Telegram Checker. Baris kembali ke grup Game & Profil
/// (v51 — dulu "Halaman 2").
pub(crate) fn stalk_social_picker_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.soc_ig"),
                format!("ssoc:{}", SocialPlatform::Instagram.code()),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.soc_tiktok"),
                format!("ssoc:{}", SocialPlatform::TikTok.code()),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.soc_twitter"),
                format!("ssoc:{}", SocialPlatform::Twitter.code()),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.soc_github"),
                format!("ssoc:{}", SocialPlatform::GitHub.code()),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.soc_youtube"),
                format!("ssoc:{}", SocialPlatform::YouTube.code()),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.soc_spotify"),
                format!("ssoc:{}", SocialPlatform::Spotify.code()),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.soc_telegram"),
                format!("ssoc:{}", SocialPlatform::Telegram.code()),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.soc_discord"),
                format!("ssoc:{}", SocialPlatform::Discord.code()),
            ),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "tool.soc_igstory"),
            "menu:igstory",
        )],
        vec![InlineKeyboardButton::callback(
            t(lang, "tool.soc_cekid"),
            "menu:cekid",
        )],
        // Grup menu "Telegram Checker" (stub publik menuju bot resmi) + /cekid.
        // Tombol Cek ID di atas TETAP ADA — jalur yang sudah dikenal
        // user tidak berubah.
        vec![InlineKeyboardButton::callback(
            t(lang, "tool.soc_checker"),
            "menu:checker",
        )],
        vec![
            InlineKeyboardButton::callback(
                format!("⬅️ {}", t(lang, "menu.group.game")),
                "menu:g:game",
            ),
            InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
        ],
    ])
}

pub(crate) const OFFICIAL_BOT_URL: &str = "https://t.me/freetools_app_bot";

/// Stub publik untuk grup "Telegram Checker": fitur berbayar hanya tersedia
/// di bot resmi (`https://t.me/freetools_app_bot`); tombol `/cekid` gratis
/// tetap tersedia.
pub(crate) fn telegram_checker_picker_kb(lang: Lang, back_home: bool) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    if let Ok(url) = reqwest::Url::parse(OFFICIAL_BOT_URL) {
        rows.push(vec![InlineKeyboardButton::url(
            t(lang, "tool.checker_official_btn"),
            url,
        )]);
    }
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "tool.soc_cekid"),
        "menu:cekid",
    )]);
    if back_home {
        rows.push(vec![InlineKeyboardButton::callback(
            t(lang, "menu.btn.home"),
            "menu:p1",
        )]);
    } else {
        rows.push(vec![
            InlineKeyboardButton::callback(t(lang, "tool.back_stalk"), "menu:stalk"),
            InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
        ]);
    }
    InlineKeyboardMarkup::new(rows)
}

pub(crate) fn canvas_picker_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(t(lang, "tool.cnv_brat"), "cnv:brat"),
            InlineKeyboardButton::callback(t(lang, "tool.cnv_bratvid"), "cnv:bratvid"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "tool.cnv_iqc"), "cnv:iqc"),
            InlineKeyboardButton::callback(t(lang, "tool.cnv_nokia"), "cnv:nokia"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "tool.cnv_wmp1"), "cnv:wmp1"),
            InlineKeyboardButton::callback(t(lang, "tool.cnv_wmp2"), "cnv:wmp2"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "tool.cnv_fakeff"), "cnv:fakeff"),
            InlineKeyboardButton::callback(t(lang, "tool.cnv_fakeffduo"), "cnv:fakeffduo"),
        ],
        vec![
            InlineKeyboardButton::callback(
                format!("⬅️ {}", t(lang, "menu.group.foto")),
                "menu:g:foto",
            ),
            InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
        ],
    ])
}

pub(crate) fn format_profile_card(lang: Lang, icon: &str, p: &PublicProfile) -> String {
    let mut lines = vec![tf(lang, "tool.profile_title", &[icon, &p.platform_label])];
    lines.push(tf(lang, "tool.profile_name", &[&p.display_name]));
    if let Some(ref u) = p.username {
        if !u.eq_ignore_ascii_case(&p.display_name) {
            lines.push(tf(lang, "tool.profile_username_at", &[u]));
        } else {
            lines.push(tf(lang, "tool.profile_username", &[u]));
        }
    }
    if let Some(ref id) = p.id {
        lines.push(tf(lang, "tool.profile_id", &[id]));
    }
    for (k, v) in &p.fields {
        lines.push(format!("{k}: {v}"));
    }
    if let Some(ref bio) = p.bio {
        lines.push(tf(lang, "tool.profile_bio", &[&truncate(bio, 400)]));
    }
    if !p.media_items.is_empty() {
        let any_downloadable = p.media_items.iter().any(|m| m.downloadable);
        if any_downloadable {
            lines.push(t(lang, "tool.profile_videos").into());
        } else {
            lines.push(t(lang, "tool.profile_posts").into());
        }
        for (i, item) in p.media_items.iter().take(8).enumerate() {
            let title = truncate(&item.title, 70);
            let meta = item
                .meta
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            if item.downloadable {
                lines.push(format!("{}. {title}{meta}", i + 1));
            } else {
                lines.push(format!("{}. {title}{meta}\n   🔗 {}", i + 1, item.url));
            }
        }
    }
    if let Some(ref note) = p.media_note {
        lines.push(format!("\nℹ️ {note}"));
    }
    if let Some(ref purl) = p.profile_url {
        lines.push(tf(lang, "tool.profile_url", &[purl]));
    }
    lines.push(t(lang, "tool.profile_source").into());
    truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16)
}

fn stalk_result_kb(
    lang: Lang,
    state: &AppState,
    p: &PublicProfile,
    uid: u64,
) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    let mut asset_row = Vec::new();
    if let Some(hd_url) = p.avatar_hd_url.as_deref().or(p.avatar_url.as_deref()) {
        let pid = state.put_pending(hd_url.to_string(), uid);
        asset_row.push(InlineKeyboardButton::callback(
            t(lang, "tool.avatar_hd_btn"),
            format!("avhd:{pid}"),
        ));
    }
    if let Some(ref banner) = p.banner_url {
        let bpid = state.put_pending(banner.clone(), uid);
        asset_row.push(InlineKeyboardButton::callback(
            t(lang, "tool.banner_hd_btn"),
            format!("avhd:{bpid}"),
        ));
    }
    if !asset_row.is_empty() {
        rows.push(asset_row);
    }

    let dl_videos: Vec<&ProfileMediaItem> = p
        .media_items
        .iter()
        .filter(|m| m.downloadable)
        .take(6)
        .collect();
    for (chunk_idx, chunk) in dl_videos.chunks(2).enumerate() {
        let mut row = Vec::new();
        for (offset, item) in chunk.iter().enumerate() {
            let num = chunk_idx * 2 + offset + 1;
            let pid = state.put_pending(item.url.clone(), uid);
            row.push(InlineKeyboardButton::callback(
                tf(lang, "tool.video_btn", &[&num.to_string()]),
                format!("stvid:{pid}"),
            ));
        }
        rows.push(row);
    }

    rows.push(vec![
        InlineKeyboardButton::callback(t(lang, "tool.stalk_other_btn"), "menu:stalk"),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:main"),
    ]);
    InlineKeyboardMarkup::new(rows)
}

fn platform_icon(platform: SocialPlatform) -> &'static str {
    match platform {
        SocialPlatform::Instagram => "📸",
        SocialPlatform::TikTok => "🎵",
        SocialPlatform::Twitter => "𝕏",
        SocialPlatform::GitHub => "🐙",
        SocialPlatform::YouTube => "▶️",
        SocialPlatform::Spotify => "🎧",
        SocialPlatform::Telegram => "✈️",
        SocialPlatform::Discord => "💬",
    }
}

// ===========================================================================
// v37 no. 153/154: tombol detail MLBB (skin) & Roblox (profil mendalam)
// ===========================================================================

/// Angka dengan pemisah ribuan (ID: titik, EN: koma) — untuk diamond/Rupiah.
fn fmt_num(lang: Lang, n: u64) -> String {
    let s = n.to_string();
    let sep = match lang {
        Lang::Id => '.',
        Lang::En => ',',
    };
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(c);
    }
    out
}

/// Keyboard hasil /ml: tombol "🎒 Lihat skin" + pemilih game (v37 no. 153).
/// (v39) sumber lookup dasar ikut di-encode ke callback data
/// (`ml:skins:<gid>:<sid>:<source>`) supaya callback skin bisa short-circuit
/// bila sumber bukan Stalker; `None` → format lama tanpa sumber (tetap jalan).
/// Panjang maks: 9 + 11 + 1 + 5 + 1 + 12 = 39 byte < batas Telegram 64 byte.
pub(crate) fn stalk_ml_result_kb(
    lang: Lang,
    game_id: &str,
    server_id: &str,
    source: Option<&str>,
) -> InlineKeyboardMarkup {
    let mut data = format!("ml:skins:{game_id}:{server_id}");
    if let Some(s) = source.filter(|s| !s.is_empty()) {
        data.push(':');
        data.push_str(s);
    }
    let mut rows = vec![vec![InlineKeyboardButton::callback(
        t(lang, "tool.ml_skins_btn"),
        data,
    )]];
    rows.extend(stalk_game_picker_kb(lang).inline_keyboard);
    InlineKeyboardMarkup::new(rows)
}

/// Keyboard hasil /roblox: tombol "📦 Detail" + pemilih game (v37 no. 154).
pub(crate) fn stalk_roblox_result_kb(lang: Lang, username: &str) -> InlineKeyboardMarkup {
    let mut rows = vec![vec![InlineKeyboardButton::callback(
        t(lang, "tool.roblox_detail_btn"),
        format!("rbx:detail:{username}"),
    )]];
    rows.extend(stalk_game_picker_kb(lang).inline_keyboard);
    InlineKeyboardMarkup::new(rows)
}

/// Parse input /ml mentah jadi (game_id, server_id) yang lolos validasi
/// API (game_id 7–11 digit, server_id 3–5 digit). None → tombol skin
/// tidak ditampilkan (API akan menolak juga).
fn parse_ml_ids(input: &str) -> Option<(String, String)> {
    let mut parts = input
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == '/')
        .filter(|s| !s.is_empty());
    let gid = parts.next()?;
    let sid = parts.next()?;
    if gid.bytes().all(|b| b.is_ascii_digit())
        && (7..=11).contains(&gid.len())
        && sid.bytes().all(|b| b.is_ascii_digit())
        && (3..=5).contains(&sid.len())
    {
        Some((gid.to_string(), sid.to_string()))
    } else {
        None
    }
}

/// Parse input /roblox mentah jadi username yang lolos validasi API
/// (3–20 karakter, alnum/underscore, tanpa underscore di ujung).
fn parse_roblox_username(input: &str) -> Option<String> {
    let uname = input.split_whitespace().next()?.trim_start_matches('@');
    if uname.len() < 3
        || uname.len() > 20
        || !uname
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || uname.starts_with('_')
        || uname.ends_with('_')
    {
        None
    } else {
        Some(uname.to_string())
    }
}

/// Kartu daftar skin MLBB (v37 no. 153). Aturan kejujuran kontrak:
/// - `source == "mlbb-stalker"` + `skins: Some(list)` → tampilkan daftar.
/// - `source == "mlbb-stalker"` + `skins: Some([])` → akun belum punya skin.
/// - `source == "mlbb-stalker"` + `skins: None` → daftar tidak tersedia.
/// - source lain → hanya `skins_total` (+ `collection` bila ada); daftar
///   per nama tidak tersedia karena hanya Stalker yang menyediakannya.
///   `skins_total` yang None TIDAK pernah ditampilkan sebagai 0.
pub(crate) fn format_ml_skins_card(lang: Lang, p: &MlbbProfileResponse) -> String {
    let mut lines = vec![
        tf(lang, "tool.ml_skins_title", &[&p.nickname]),
        tf(lang, "tool.ml_skins_id_line", &[&p.game_id, &p.server_id]),
    ];
    let mut rank_parts: Vec<String> = Vec::new();
    if let Some(r) = &p.rank_current {
        rank_parts.push(r.clone());
    }
    if let Some(lv) = p.level {
        rank_parts.push(format!("Lv {lv}"));
    }
    if let Some(w) = &p.winrate {
        rank_parts.push(format!("WR {w}"));
    }
    if !rank_parts.is_empty() {
        lines.push(format!("🏆 {}", rank_parts.join(" · ")));
    }
    lines.push(String::new());
    if p.source == "mlbb-stalker" {
        match &p.skins {
            Some(skins) => {
                if skins.is_empty() {
                    lines.push(t(lang, "tool.ml_skins_empty").to_string());
                } else {
                    let total = p.skins_total.unwrap_or(skins.len() as u64);
                    lines.push(tf(lang, "tool.ml_skins_total", &[&fmt_num(lang, total)]));
                    for (i, s) in skins.iter().take(15).enumerate() {
                        let mut extra: Vec<&str> = Vec::new();
                        if let Some(r) = s.rarity.as_deref() {
                            extra.push(r);
                        }
                        if let Some(se) = s.series.as_deref() {
                            extra.push(se);
                        }
                        let suffix = if extra.is_empty() {
                            String::new()
                        } else {
                            format!(" — {}", extra.join(" · "))
                        };
                        lines.push(format!("{}. {}{}", i + 1, s.name, suffix));
                    }
                    if skins.len() > 15 {
                        lines.push(tf(
                            lang,
                            "tool.ml_skins_more",
                            &[
                                &fmt_num(lang, (skins.len() - 15) as u64),
                                &fmt_num(lang, total),
                            ],
                        ));
                    }
                }
            }
            None => {
                lines.push(t(lang, "tool.ml_skins_list_unavailable").to_string());
            }
        }
        if let Some(v) = &p.skins_valuation {
            let mut parts: Vec<String> = Vec::new();
            if let Some(d) = v.estimated_diamonds {
                parts.push(format!("~{} 💎", fmt_num(lang, d)));
            }
            match (v.topup_value_idr_min, v.topup_value_idr_max) {
                (Some(min), Some(max)) => {
                    parts.push(format!("Rp {}–{}", fmt_num(lang, min), fmt_num(lang, max)))
                }
                (Some(min), None) => parts.push(format!("Rp {}+", fmt_num(lang, min))),
                (None, Some(max)) => parts.push(format!("Rp ≤{}", fmt_num(lang, max))),
                (None, None) => {}
            }
            if !parts.is_empty() {
                lines.push(tf(lang, "tool.ml_skins_valuation", &[&parts.join(" ")]));
            }
        }
    } else {
        match p.skins_total {
            Some(total) => {
                lines.push(tf(lang, "tool.ml_skins_total", &[&fmt_num(lang, total)]));
                lines.push(t(lang, "tool.ml_skins_list_unavailable").to_string());
            }
            None => {
                lines.push(t(lang, "tool.ml_skins_unknown").to_string());
            }
        }
        if let Some(c) = &p.collection {
            if let Some(level) = c.level {
                let inner = match c.points {
                    Some(points) => format!(
                        "Lv {} · {} {}",
                        level,
                        fmt_num(lang, points),
                        t(lang, "tool.ml_skins_points")
                    ),
                    None => format!("Lv {level}"),
                };
                lines.push(tf(lang, "tool.ml_skins_collection", &[&inner]));
            }
        }
    }
    truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16)
}

/// Label presence Roblox (v37 no. 154): pakai `presence_label` API bila
/// ada, kalau tidak petakan dari `presence_type` (0 offline, 1 online,
/// 2 in-game, 3 Studio).
fn roblox_presence_label(lang: Lang, p: &RobloxPresence) -> &'static str {
    let label = p.presence_label.as_deref().or(match p.presence_type {
        Some(1) => Some("online"),
        Some(2) => Some("in_game"),
        Some(3) => Some("in_studio"),
        _ => Some("offline"),
    });
    match label {
        Some("online") => t(lang, "tool.roblox_presence_online"),
        Some("in_game") => t(lang, "tool.roblox_presence_in_game"),
        Some("in_studio") => t(lang, "tool.roblox_presence_in_studio"),
        _ => t(lang, "tool.roblox_presence_offline"),
    }
}

/// Detail Roblox mendalam sebagai beberapa pesan (v37 no. 154), tiap bagian
/// ≤4096 karakter. `inventory_private=true` ditampilkan sebagai penanda,
/// bukan diklaim kosong. Bagian yang datanya kosong dilewati.
pub(crate) fn format_roblox_detail_parts(lang: Lang, p: &RobloxProfileResponse) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();

    // --- Bagian 1: identitas + presence ---
    let mut lines = vec![tf(lang, "tool.roblox_detail_title", &[&p.username])];
    if let Some(d) = &p.display_name {
        if d != &p.username {
            lines.push(tf(lang, "tool.roblox_detail_display", &[d]));
        }
    }
    let mut id_line = format!("🆔 {}", p.user_id);
    if let Some(c) = &p.created_at {
        id_line.push_str(&format!(" · {}", truncate(c, 10)));
    }
    lines.push(id_line);
    if p.has_verified_badge == Some(true) {
        lines.push(t(lang, "tool.roblox_detail_verified").to_string());
    }
    if p.is_banned {
        lines.push(t(lang, "tool.roblox_detail_banned").to_string());
    }
    if let Some(desc) = &p.description {
        if !desc.trim().is_empty() {
            lines.push(tf(lang, "tool.roblox_detail_desc", &[&truncate(desc, 300)]));
        }
    }
    if !p.previous_usernames.is_empty() {
        lines.push(tf(
            lang,
            "tool.roblox_detail_prev_names",
            &[&p.previous_usernames
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")],
        ));
    }
    if let Some(pr) = &p.presence {
        let mut loc = String::new();
        if let Some(l) = &pr.last_location {
            if !l.trim().is_empty() {
                loc = format!(" · {}", truncate(l, 80));
            }
        }
        lines.push(tf(
            lang,
            "tool.roblox_detail_presence",
            &[roblox_presence_label(lang, pr), &loc],
        ));
    }
    let mut count_parts: Vec<String> = Vec::new();
    if let Some(n) = p.friends_count {
        count_parts.push(tf(lang, "tool.roblox_counts_friends", &[&fmt_num(lang, n)]));
    }
    if let Some(n) = p.followers_count {
        count_parts.push(tf(
            lang,
            "tool.roblox_counts_followers",
            &[&fmt_num(lang, n)],
        ));
    }
    if let Some(n) = p.followings_count {
        count_parts.push(tf(
            lang,
            "tool.roblox_counts_following",
            &[&fmt_num(lang, n)],
        ));
    }
    if !count_parts.is_empty() {
        lines.push(format!("👥 {}", count_parts.join(" · ")));
    }
    parts.push(truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16));

    // --- Bagian 2: grup ---
    if !p.groups.is_empty() {
        let mut lines = vec![tf(
            lang,
            "tool.roblox_detail_groups_title",
            &[&fmt_num(lang, p.groups.len() as u64)],
        )];
        for g in p.groups.iter().take(10) {
            let role = g.role_name.as_deref().unwrap_or("-");
            lines.push(format!("• {} — {role}", g.name));
        }
        if p.groups.len() > 10 {
            lines.push(tf(
                lang,
                "tool.roblox_detail_more",
                &[&fmt_num(lang, (p.groups.len() - 10) as u64)],
            ));
        }
        parts.push(truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16));
    }

    // --- Bagian 3: game buatan + favorit ---
    let mut game_lines: Vec<String> = Vec::new();
    if !p.games_created.is_empty() {
        game_lines.push(tf(
            lang,
            "tool.roblox_detail_games_title",
            &[&fmt_num(lang, p.games_created.len() as u64)],
        ));
        for g in p.games_created.iter().take(8) {
            let name = g.name.clone().unwrap_or_else(|| "-".to_string());
            let mut meta: Vec<String> = Vec::new();
            if let Some(v) = g.visits {
                meta.push(format!("👁 {}", fmt_num(lang, v)));
            }
            if let Some(pl) = g.playing {
                meta.push(format!("▶ {}", fmt_num(lang, pl)));
            }
            let suffix = if meta.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta.join(" · "))
            };
            game_lines.push(format!("• {name}{suffix}"));
        }
        if p.games_created.len() > 8 {
            game_lines.push(tf(
                lang,
                "tool.roblox_detail_more",
                &[&fmt_num(lang, (p.games_created.len() - 8) as u64)],
            ));
        }
    }
    if !p.favorite_games.is_empty() {
        game_lines.push(tf(
            lang,
            "tool.roblox_detail_fav_title",
            &[&fmt_num(lang, p.favorite_games.len() as u64)],
        ));
        for g in p.favorite_games.iter().take(8) {
            let name = g.name.clone().unwrap_or_else(|| "-".to_string());
            game_lines.push(format!("• {name}"));
        }
        if p.favorite_games.len() > 8 {
            game_lines.push(tf(
                lang,
                "tool.roblox_detail_more",
                &[&fmt_num(lang, (p.favorite_games.len() - 8) as u64)],
            ));
        }
    }
    if !game_lines.is_empty() {
        parts.push(truncate(
            &game_lines.join("\n"),
            TELEGRAM_MAX_TEXT_CHARS - 16,
        ));
    }

    // --- Bagian 4: inventory + koleksi + game pass ---
    let mut inv_lines: Vec<String> =
        vec![t(lang, "tool.roblox_detail_inventory_title").to_string()];
    if p.inventory_private {
        inv_lines.push(t(lang, "tool.roblox_detail_inventory_private").to_string());
    } else if p.inventory.is_empty() {
        inv_lines.push(t(lang, "tool.roblox_detail_inventory_empty").to_string());
    } else {
        for it in p.inventory.iter().take(15) {
            let name = it.name.clone().unwrap_or_else(|| "-".to_string());
            let kind = it
                .asset_type
                .as_deref()
                .map(|a| format!(" ({a})"))
                .unwrap_or_default();
            inv_lines.push(format!("• {name}{kind}"));
        }
        if p.inventory.len() > 15 {
            inv_lines.push(tf(
                lang,
                "tool.roblox_detail_more",
                &[&fmt_num(lang, (p.inventory.len() - 15) as u64)],
            ));
        }
    }
    if !p.collectibles.is_empty() {
        inv_lines.push(tf(
            lang,
            "tool.roblox_detail_collectibles_title",
            &[&fmt_num(lang, p.collectibles.len() as u64)],
        ));
        for c in p.collectibles.iter().take(10) {
            let name = c.name.clone().unwrap_or_else(|| "-".to_string());
            let price = match c.recent_average_price {
                Some(v) => format!(" — R$ {}", fmt_num(lang, v)),
                None => String::new(),
            };
            inv_lines.push(format!("• {name}{price}"));
        }
        if p.collectibles.len() > 10 {
            inv_lines.push(tf(
                lang,
                "tool.roblox_detail_more",
                &[&fmt_num(lang, (p.collectibles.len() - 10) as u64)],
            ));
        }
    }
    if !p.game_passes.is_empty() {
        inv_lines.push(tf(
            lang,
            "tool.roblox_detail_passes_title",
            &[&fmt_num(lang, p.game_passes.len() as u64)],
        ));
        for gp in p.game_passes.iter().take(10) {
            let name = gp
                .display_name
                .clone()
                .or_else(|| gp.name.clone())
                .unwrap_or_else(|| "-".to_string());
            let price = match gp.price {
                Some(v) => format!(" — R$ {}", fmt_num(lang, v)),
                None => String::new(),
            };
            inv_lines.push(format!("• {name}{price}"));
        }
        if p.game_passes.len() > 10 {
            inv_lines.push(tf(
                lang,
                "tool.roblox_detail_more",
                &[&fmt_num(lang, (p.game_passes.len() - 10) as u64)],
            ));
        }
    }
    if p.inventory.is_empty()
        && !p.inventory_private
        && p.collectibles.is_empty()
        && p.game_passes.is_empty()
    {
        inv_lines.push(t(lang, "tool.roblox_detail_no_items").to_string());
    }
    parts.push(truncate(
        &inv_lines.join("\n"),
        TELEGRAM_MAX_TEXT_CHARS - 16,
    ));
    parts
}

/// Parse data callback `ml:skins:<gid>:<sid>[:<source>]` (v39). Bentuk lama
/// tanpa sumber tetap diterima (source = None → lookup seperti biasa).
/// None bila format tidak valid (bagian kosong / terlalu banyak bagian).
pub(crate) fn parse_ml_skins_rest(rest: &str) -> Option<(String, String, Option<String>)> {
    let mut parts = rest.split(':');
    let gid = parts.next().filter(|s| !s.is_empty())?;
    let sid = parts.next().filter(|s| !s.is_empty())?;
    let source = parts.next().filter(|s| !s.is_empty());
    if parts.next().is_some() {
        return None;
    }
    Some((gid.to_string(), sid.to_string(), source.map(str::to_string)))
}

/// Sumber provider yang TIDAK PERNAH menyediakan daftar skin per nama —
/// hanya Stalker yang menyediakannya. Callback skin untuk akun dengan sumber
/// ini bisa dijawab langsung tanpa lookup skins=1 (v39). Sumber tak dikenal
/// / kosong → lookup seperti biasa (default aman: jangan short-circuit untuk
/// data yang tidak dikenali). Sumber HANYA dipakai untuk perbandingan string,
/// tidak pernah dipakai membangun URL/query.
pub(crate) fn ml_skins_source_skippable(source: Option<&str>) -> bool {
    matches!(source, Some("jere" | "com1" | "zapi" | "isan-direct"))
}

/// Callback "🎒 Lihat skin" (v37 no. 153): `GET /v1/stalk/mlbb?skins=1`.
/// (v39) Bila sumber lookup dasar diketahui bukan Stalker, jawab langsung
/// tanpa memanggil API — lookup skins=1 untuk akun itu hanya mengulang
/// kegagalan Stalker (~56 detik) lalu mengembalikan `skins: null`.
#[allow(clippy::too_many_arguments)] // handler callback: konteks bot + sumber skin (v39)
pub(crate) async fn handle_ml_skins_callback(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    game_id: &str,
    server_id: &str,
    source: Option<&str>,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    if ml_skins_source_skippable(source) {
        // v39: tanpa panggilan API; tombol skin tetap ditampilkan supaya
        // user bisa mencoba lagi nanti (Stalker bisa pulih).
        // v40: pesan short-circuit tidak lagi menyebut nama penyedia —
        // sumber tetap dipakai untuk keputusan short-circuit, bukan
        // ditampilkan (aturan i18n.rs:10).
        let kb = stalk_ml_result_kb(lang, game_id, server_id, source);
        bot.send_message(
            chat,
            tf(
                lang,
                "tool.ml_skins_unavailable_source",
                &[game_id, server_id],
            ),
        )
        .reply_markup(kb)
        .await?;
        return Ok(());
    }
    let status = bot
        .send_message(
            chat,
            tf(lang, "tool.ml_skins_fetching", &[game_id, server_id]),
        )
        .await?;
    let gid = game_id.to_string();
    let sid = server_id.to_string();
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.stalk_mlbb(&gid, &sid, true, &cancel).await {
            Ok(p) => {
                let card = format_ml_skins_card(lang, &p);
                let _ = bot.edit_message_text(chat, status.id, card).await;
            }
            Err(e) => {
                // v38: pesan jujur seperti alur /ml (akun tidak ditemukan vs
                // server game tidak merespons).
                let msg = mlbb_error_text(&e, lang).unwrap_or_else(|| crate::errsafe::safe_err(&e));
                let _ = bot
                    .edit_message_text(chat, status.id, format!("❌ {msg}"))
                    .await;
            }
        }
    });
    Ok(())
}

/// Callback "📦 Detail" (v37 no. 154): `GET /v1/stalk/roblox`, kirim
/// bertingkat (bagian pertama menggantikan pesan "mengambil", sisanya
/// pesan baru). Thumbnail full-body dikirim sebagai foto bila ada
/// (unduhan lewat SSRF guard yang sama dengan avatar game).
pub(crate) async fn handle_roblox_detail_callback(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    username: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(chat, tf(lang, "tool.roblox_detail_fetching", &[username]))
        .await?;
    let uname = username.to_string();
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.stalk_roblox(&uname, &cancel).await {
            Ok(p) => {
                if let Some(ref fb) = p.thumbnails.full_body {
                    if let Ok(img) = state
                        .tiiezhu
                        .download_image_bytes(fb, TELEGRAM_PHOTO_MAX_BYTES, &cancel)
                        .await
                    {
                        let _ = bot
                            .send_photo(
                                chat,
                                InputFile::memory(img.bytes)
                                    .file_name(format!("roblox_avatar.{}", img.ext)),
                            )
                            .caption(truncate(
                                &format!("🧑 {} — {}", p.username, p.user_id),
                                1020,
                            ))
                            .await;
                    }
                }
                let mut parts = format_roblox_detail_parts(lang, &p);
                if parts.is_empty() {
                    let _ = bot
                        .edit_message_text(chat, status.id, t(lang, "tool.roblox_detail_no_items"))
                        .await;
                    return;
                }
                let first = parts.remove(0);
                let _ = bot.edit_message_text(chat, status.id, first).await;
                for part in parts {
                    let _ = bot.send_message(chat, part).await;
                }
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        format!("❌ {}", crate::errsafe::safe_err(&e)),
                    )
                    .await;
            }
        }
    });
    Ok(())
}

/// Pesan error stalk ML yang jujur (v38): bedakan "akun tidak ditemukan"
/// (404 `player_not_found`) dari "server game tidak merespons"
/// (502 `upstream_error` / 503 `mlbb_provider_unavailable`). Mengembalikan
/// `None` bila error bukan error API `/v1/stalk/mlbb` yang terpetakan —
/// caller memakai `safe_err` seperti biasa.
fn mlbb_error_text(err: &anyhow::Error, lang: Lang) -> Option<String> {
    let ce = err.downcast_ref::<tiiezhu::TiiezhuClientError>()?;
    match (ce.status, ce.code.as_deref()) {
        (404, Some("player_not_found")) => Some(t(lang, "tool.ml_not_found").to_string()),
        (502, Some("upstream_error")) | (503, Some("mlbb_provider_unavailable")) => {
            Some(t(lang, "tool.ml_upstream_down").to_string())
        }
        _ => None,
    }
}

/// v44: pemeta error Genshin/HSR (kontrak API v1.30): 404
/// `player_not_found` (UID tidak ada / profil tidak publik), 502
/// `upstream_error` dan 504 `upstream_timeout` (server game tidak
/// merespons). Pesan publik tidak menyebut penyedia.
fn enka_error_text(err: &anyhow::Error, lang: Lang) -> Option<String> {
    let ce = err.downcast_ref::<tiiezhu::TiiezhuClientError>()?;
    match (ce.status, ce.code.as_deref()) {
        (404, Some("player_not_found")) => Some(t(lang, "tool.game_not_found").to_string()),
        (502, Some("upstream_error")) | (504, Some("upstream_timeout")) => {
            Some(t(lang, "tool.game_upstream_down").to_string())
        }
        _ => None,
    }
}

pub(crate) async fn start_stalk_game(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    platform: GamePlatform,
    raw_input: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let input = raw_input.trim().to_string();
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    // v38: lookup ML dingin bisa ~1 menit — beri tahu user di awal supaya
    // tidak mengetik ulang / mengetuk tombol lagi karena mengira bot diam.
    let fetching = if platform == GamePlatform::MobileLegends {
        match parse_ml_ids(&input) {
            Some((g, z)) => tf(lang, "tool.stalk_fetching_ml", &[&g, &z]),
            None => tf(lang, "tool.stalk_fetching_game", &[platform.label()]),
        }
    } else {
        tf(lang, "tool.stalk_fetching_game", &[platform.label()])
    };
    let status = bot.send_message(chat, fetching).await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.stalk_game(platform, &input, &cancel).await {
            Ok(profile) => {
                if let Some(ref av_url) = profile.avatar_url {
                    if let Ok(img) = state
                        .tiiezhu
                        .download_image_bytes(av_url, TELEGRAM_PHOTO_MAX_BYTES, &cancel)
                        .await
                    {
                        let _ = bot
                            .send_photo(
                                chat,
                                InputFile::memory(img.bytes)
                                    .file_name(format!("game_avatar.{}", img.ext)),
                            )
                            .caption(truncate(
                                &format!(
                                    "🎮 {} — {}",
                                    profile.platform_label, profile.display_name
                                ),
                                1020,
                            ))
                            .await;
                    }
                }
                let card = format_profile_card(lang, "🎮", &profile);
                // v37 no. 153/154: tombol detail hanya bila input lolos
                // validasi API (kalau tidak, pemilih game biasa).
                // v39: sumber lookup dasar ML dibawa ke tombol skin.
                let kb = match platform {
                    GamePlatform::MobileLegends => parse_ml_ids(&input)
                        .map(|(g, z)| {
                            stalk_ml_result_kb(lang, &g, &z, profile.ml_source.as_deref())
                        })
                        .unwrap_or_else(|| stalk_game_picker_kb(lang)),
                    GamePlatform::Roblox => parse_roblox_username(&input)
                        .map(|u| stalk_roblox_result_kb(lang, &u))
                        .unwrap_or_else(|| stalk_game_picker_kb(lang)),
                    _ => stalk_game_picker_kb(lang),
                };
                let _ = bot
                    .edit_message_text(chat, status.id, card)
                    .reply_markup(kb)
                    .await;
            }
            Err(e) => {
                // v38: untuk ML, tampilkan pesan jujur (akun tidak ditemukan
                // vs server game tidak merespons) bila error terpetakan.
                // v44: sama untuk Genshin/HSR.
                let msg = if platform == GamePlatform::MobileLegends {
                    mlbb_error_text(&e, lang).unwrap_or_else(|| crate::errsafe::safe_err(&e))
                } else if matches!(platform, GamePlatform::Genshin | GamePlatform::Hsr) {
                    enka_error_text(&e, lang).unwrap_or_else(|| crate::errsafe::safe_err(&e))
                } else {
                    crate::errsafe::safe_err(&e)
                };
                let _ = bot
                    .edit_message_text(chat, status.id, format!("❌ {msg}"))
                    .reply_markup(stalk_game_picker_kb(lang))
                    .await;
            }
        }
    });
    Ok(())
}

pub(crate) async fn start_stalk_social(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    platform: SocialPlatform,
    raw_input: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let input = raw_input.trim().to_string();
    let icon = platform_icon(platform);
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(
            chat,
            tf(lang, "tool.stalk_fetching", &[icon, platform.label()]),
        )
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.stalk_social(platform, &input, &cancel).await {
            Ok(mut profile) => {
                // Jika TikTok publik dan daftar video belum terisi dari API, perkaya lewat yt-dlp lokal.
                if platform == SocialPlatform::TikTok {
                    if profile.is_private {
                        profile.media_note = Some(t(lang, "tool.stalk_private_note").into());
                    } else if profile.media_items.is_empty() {
                        if let Some(ref uname) = profile.username {
                            match omniget::list_tiktok_profile_videos(
                                &state.config.ytdlp_bin,
                                uname,
                                6,
                                &cancel,
                            )
                            .await
                            {
                                Ok(vids) if !vids.is_empty() => {
                                    profile.media_items = vids
                                        .into_iter()
                                        .map(|v| {
                                            let mut parts = Vec::new();
                                            if let Some(d) = v.duration_secs {
                                                parts.push(crate::tiiezhu::fmt_short_duration(d));
                                            }
                                            if let Some(views) = v.view_count {
                                                parts.push(tf(
                                                    lang,
                                                    "tool.stalk_views",
                                                    &[&tiiezhu::format_id_number(views)],
                                                ));
                                            }
                                            ProfileMediaItem {
                                                title: v.title,
                                                url: v.url,
                                                meta: (!parts.is_empty())
                                                    .then(|| parts.join(" • ")),
                                                downloadable: true,
                                            }
                                        })
                                        .collect();
                                }
                                _ => {
                                    profile.media_note =
                                        Some(t(lang, "tool.stalk_videos_unavailable").into());
                                }
                            }
                        }
                    }
                }

                let card = format_profile_card(lang, icon, &profile);
                let kb = stalk_result_kb(lang, &state, &profile, uid);
                let avatar_src = profile
                    .avatar_hd_url
                    .as_deref()
                    .or(profile.avatar_url.as_deref());

                if let Some(avatar) = avatar_src {
                    let cap = state.config.max_file_bytes().min(TELEGRAM_PHOTO_MAX_BYTES);
                    if let Ok(img) = state
                        .tiiezhu
                        .download_image_bytes(avatar, cap, &cancel)
                        .await
                    {
                        let fname = format!("avatar.{}", img.ext);
                        let is_gif = img.ext == "gif";
                        if card.chars().count() <= 1020 {
                            let sent_ok = if is_gif {
                                bot.send_animation(
                                    chat,
                                    InputFile::memory(img.bytes).file_name(fname),
                                )
                                .caption(card.clone())
                                .reply_markup(kb.clone())
                                .await
                                .is_ok()
                            } else {
                                bot.send_photo(chat, InputFile::memory(img.bytes).file_name(fname))
                                    .caption(card.clone())
                                    .reply_markup(kb.clone())
                                    .await
                                    .is_ok()
                            };
                            if sent_ok {
                                let _ = bot.delete_message(chat, status.id).await;
                                return;
                            }
                        } else {
                            let short_cap =
                                truncate(&format!("{icon} Avatar — {}", profile.display_name), 200);
                            if is_gif {
                                let _ = bot
                                    .send_animation(
                                        chat,
                                        InputFile::memory(img.bytes).file_name(fname),
                                    )
                                    .caption(short_cap)
                                    .await;
                            } else {
                                let _ = bot
                                    .send_photo(chat, InputFile::memory(img.bytes).file_name(fname))
                                    .caption(short_cap)
                                    .await;
                            }
                        }
                    }
                }
                let _ = bot
                    .edit_message_text(chat, status.id, card)
                    .reply_markup(kb)
                    .await;
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        tf(
                            lang,
                            "tool.stalk_failed",
                            &[platform.label(), &crate::errsafe::safe_err(&e)],
                        ),
                    )
                    .reply_markup(stalk_social_picker_kb(lang))
                    .await;
            }
        }
    });
    Ok(())
}

/// IG Story aktif (maks 10 item per cek).
pub(crate) async fn start_ig_story(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_input: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let input = raw_input.trim().trim_start_matches('@').to_string();
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(chat, t(lang, "tool.igstory_fetching"))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.fetch_ig_stories(&input, &cancel).await {
            Ok(stories) => {
                if stories.is_empty() {
                    let _ = bot
                        .edit_message_text(
                            chat,
                            status.id,
                            tf(lang, "tool.igstory_empty", &[&input]),
                        )
                        .reply_markup(stalk_social_picker_kb(lang))
                        .await;
                    return;
                }
                let total = stories.len();
                let attempted = total.min(10);
                let cap = state.config.max_file_bytes();
                let mut failed = 0usize;
                for (i, story) in stories.iter().take(attempted).enumerate() {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let InstagramStory {
                        id,
                        media_type,
                        media_url,
                        taken_at,
                    } = story;
                    match state
                        .tiiezhu
                        .download_image_bytes(media_url, cap, &cancel)
                        .await
                    {
                        Ok(img) => {
                            // Nama file memakai id story bila aman (alfanumerik/-/_), kalau tidak pakai nomor urut.
                            let stem = id
                                .as_deref()
                                .filter(|s| {
                                    !s.is_empty()
                                        && s.chars().all(|c| {
                                            c.is_ascii_alphanumeric() || c == '_' || c == '-'
                                        })
                                })
                                .map_or_else(
                                    || format!("story-{}", i + 1),
                                    |story_id| format!("story-{story_id}"),
                                );
                            // Jam story (WIB = UTC+7) bila respons menyertakan taken_at.
                            let time_note = taken_at
                                .map(|ts| {
                                    let secs = ts.saturating_add(7 * 3600) % 86_400;
                                    format!(" • {:02}:{:02} WIB", secs / 3600, (secs % 3600) / 60)
                                })
                                .unwrap_or_default();
                            let caption =
                                format!("📸 Story {}/{} • @{input}{time_note}", i + 1, total);
                            let sent_ok = if media_type == "video" {
                                bot.send_video(
                                    chat,
                                    InputFile::memory(img.bytes).file_name(format!("{stem}.mp4")),
                                )
                                .caption(caption)
                                .await
                                .is_ok()
                            } else {
                                bot.send_photo(
                                    chat,
                                    InputFile::memory(img.bytes)
                                        .file_name(format!("{stem}.{}", img.ext)),
                                )
                                .caption(caption)
                                .await
                                .is_ok()
                            };
                            if !sent_ok {
                                failed += 1;
                            }
                        }
                        Err(_) => failed += 1,
                    }
                }
                let _ = bot.delete_message(chat, status.id).await;
                if failed > 0 {
                    let _ = bot
                        .send_message(
                            chat,
                            tf(
                                lang,
                                "tool.igstory_partial",
                                &[&failed.to_string(), &attempted.to_string()],
                            ),
                        )
                        .await;
                } else if total > 10 {
                    let _ = bot
                        .send_message(
                            chat,
                            tf(lang, "tool.igstory_truncated", &[&total.to_string()]),
                        )
                        .await;
                }
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        tf(
                            lang,
                            "tool.igstory_failed",
                            &[&crate::errsafe::safe_err(&e)],
                        ),
                    )
                    .reply_markup(stalk_social_picker_kb(lang))
                    .await;
            }
        }
    });
    Ok(())
}

/// Downloads an HD avatar or banner as an uncompressed Telegram document (SSRF-guarded, JobGuard-managed).
pub(crate) async fn start_avatar_hd_download(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    url: String,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        t(lang, "tool.job_avatar_hd").to_string(),
        t(lang, "tool.job_avatar_hd"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), stalk_social_picker_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.edit(&tf(lang, "tool.avatar_downloading", &[&id.to_string()]))
            .await;
        match ctx
            .state
            .tiiezhu
            .download_image_bytes(&url, cfg.max_file_bytes(), &cancel)
            .await
        {
            Ok(img) => {
                let sz = img.bytes.len() as u64;
                let fname = format!("avatar_hd.{}", img.ext);
                ctx.edit(&tf(
                    lang,
                    "tool.avatar_sending",
                    &[&id.to_string(), &fmt_bytes(sz)],
                ))
                .await;
                match ctx
                    .bot
                    .send_document(ctx.chat, InputFile::memory(img.bytes).file_name(fname))
                    .caption(tf(lang, "tool.avatar_caption", &[&fmt_bytes(sz)]))
                    .await
                {
                    Ok(_) => {
                        ctx.edit_with_kb(
                            &tf(lang, "tool.avatar_done", &[&id.to_string()]),
                            stalk_social_picker_kb(lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.avatar_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            stalk_social_picker_kb(lang),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    stalk_social_picker_kb(lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

// ============================================================================
// 6. /terabox <url>, /facebook, /twitter, /soundcloud, /gdrive & /upload
// ============================================================================

fn platform_dl_back_kb(lang: Lang) -> InlineKeyboardMarkup {
    page_back_kb(3, lang)
}

fn explain_platform_auth_hint(lang: Lang, platform: &str, err_text: &str) -> String {
    let lower = err_text.to_ascii_lowercase();
    let needs_login = lower.contains("login")
        || lower.contains("cookie")
        || lower.contains("privat")
        || lower.contains("private")
        || lower.contains("registered")
        || lower.contains("nsfw")
        || lower.contains("age")
        || lower.contains("cannot parse data")
        || lower.contains("sign in");
    if needs_login {
        tf(lang, "tool.platform_auth_hint", &[err_text, platform])
    } else {
        err_text.to_string()
    }
}

pub(crate) async fn start_facebook(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let clean_url = match tiiezhu::validate_facebook_url(raw_url) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {}", crate::errsafe::safe_err(&e)))
                .reply_markup(platform_dl_back_kb(lang))
                .await?;
            return Ok(());
        }
    };
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        clean_url.clone(),
        t(lang, "tool.job_facebook"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), platform_dl_back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.fetch_fb"));
        ctx.edit(&tf(lang, "tool.fb_checking", &[&id.to_string()]))
            .await;

        let dir = unique_temp_dir(&cfg.download_dir, "fb", id);
        let max_bytes = cfg.max_file_bytes();
        let mut title = "Video Facebook".to_string();
        let mut uploader: Option<String> = None;
        let mut direct_url: Option<String> = None;
        let mut api_hard_err: Option<anyhow::Error> = None;

        if ctx.state.tiiezhu.is_configured() {
            match ctx
                .state
                .tiiezhu
                .resolve_facebook(&clean_url, &cancel)
                .await
            {
                Ok(res) => {
                    if !res.title.trim().is_empty() {
                        title = res.title;
                    }
                    uploader = res.uploader;
                    direct_url = res.best_video_url.or_else(|| {
                        res.formats
                            .iter()
                            .find(|f| f.ext.as_deref() == Some("mp4"))
                            .or_else(|| res.formats.first())
                            .map(|f| f.url.clone())
                    });
                }
                Err(e) if !tiiezhu::can_fallback_after_api_err(&e) => {
                    api_hard_err = Some(e);
                }
                Err(e) => {
                    tracing::warn!(
                        job_id = id,
                        error = %crate::errsafe::safe_err(&e),
                        "Tiiezhu API /v1/facebook gagal, fallback ke yt-dlp lokal"
                    );
                }
            }
        }

        if let Some(err) = api_hard_err {
            let safe =
                explain_platform_auth_hint(lang, "Facebook", &crate::errsafe::safe_err(&err));
            ctx.edit_with_kb(
                &tf(lang, "tool.job_failed_plain", &[&id.to_string(), &safe]),
                platform_dl_back_kb(lang),
            )
            .await;
            cleanup(None, &dir).await;
            return;
        }

        if let Some(ref media_url) = direct_url {
            ctx.stage(Some(title.clone()), t(lang, "stage.dl_fb_video"));
            ctx.edit(&tf(
                lang,
                "tool.dl_quoted",
                &[&id.to_string(), &truncate(&title, 70)],
            ))
            .await;
            match ctx
                .state
                .tiiezhu
                .download_media_to_dir(
                    media_url,
                    &dir,
                    "facebook_video",
                    "mp4",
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
                    let up_line = uploader
                        .as_deref()
                        .map(|u| format!("\nUploader: {u}"))
                        .unwrap_or_default();
                    let caption =
                        truncate(&tf(lang, "tool.fb_caption", &[&title, &up_line, &sz]), 1020);
                    match send_media(&ctx.bot, ctx.chat, &path, &caption).await {
                        Ok(()) => {
                            ctx.edit_with_kb(
                                &tf(lang, "job.done", &[&id.to_string(), &sz]),
                                platform_dl_back_kb(lang),
                            )
                            .await;
                            cleanup(None, &dir).await;
                            return;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.send_video_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                ),
                                platform_dl_back_kb(lang),
                            )
                            .await;
                            cleanup(None, &dir).await;
                            return;
                        }
                    }
                }
                Err(e) if e.downcast_ref::<crate::omniget::OmnigetError>().is_some() => {
                    ctx.edit_with_kb(
                        &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                        platform_dl_back_kb(lang),
                    )
                    .await;
                    cleanup(None, &dir).await;
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        job_id = id,
                        error = %crate::errsafe::safe_err(&e),
                        "Unduh direct URL Facebook gagal, mencoba yt-dlp lokal"
                    );
                }
            }
        }

        // Fallback lokal via yt-dlp.
        ctx.stage(Some(title.clone()), t(lang, "stage.dl_ytdlp"));
        ctx.edit(&tf(lang, "tool.fb_dl_fallback", &[&id.to_string()]))
            .await;
        match omniget::run_ytdlp_stream_download(
            &cfg.ytdlp_bin,
            &cfg.ffmpeg_bin,
            &clean_url,
            &dir,
            max_bytes,
            cfg.job_timeout_secs,
            &cancel,
        )
        .await
        {
            Ok((path, size)) => {
                let sz = fmt_bytes(size);
                ctx.stage(None, t(lang, "stage.send_video"));
                ctx.edit(&tf(lang, "tool.send_video", &[&id.to_string(), &sz]))
                    .await;
                let caption = truncate(&tf(lang, "tool.fb_caption", &[&title, "", &sz]), 1020);
                match send_media(&ctx.bot, ctx.chat, &path, &caption).await {
                    Ok(()) => {
                        ctx.edit_with_kb(
                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                            platform_dl_back_kb(lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.send_video_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            platform_dl_back_kb(lang),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                let safe = explain_platform_auth_hint(
                    lang,
                    "Facebook",
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                );
                ctx.edit_with_kb(&safe, platform_dl_back_kb(lang)).await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

pub(crate) async fn start_twitter(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let (clean_url, _, _) = match tiiezhu::validate_twitter_status_url(raw_url) {
        Ok(v) => v,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {}", crate::errsafe::safe_err(&e)))
                .reply_markup(platform_dl_back_kb(lang))
                .await?;
            return Ok(());
        }
    };
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        clean_url.clone(),
        t(lang, "tool.job_twitter"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), platform_dl_back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.fetch_x"));
        ctx.edit(&tf(lang, "tool.x_checking", &[&id.to_string()]))
            .await;

        let dir = unique_temp_dir(&cfg.download_dir, "tw", id);
        let max_bytes = cfg.max_file_bytes();

        match ctx.state.tiiezhu.resolve_twitter(&clean_url, &cancel).await {
            Ok(res) => {
                let author = format!("@{}", res.author_username);
                let snippet = if res.text.trim().is_empty() {
                    String::new()
                } else {
                    format!("\n{}", truncate(res.text.trim(), 200))
                };

                if let Some(vid) = res.videos.first() {
                    let mut candidates: Vec<String> = Vec::new();
                    candidates.push(vid.url.clone());
                    for var in &vid.variants {
                        let is_mp4 = var
                            .content_type
                            .as_deref()
                            .is_none_or(|c| c.contains("mp4"))
                            && !var.url.contains(".m3u8");
                        if is_mp4 && !candidates.contains(&var.url) {
                            candidates.push(var.url.clone());
                        }
                    }

                    ctx.stage(Some(author.clone()), t(lang, "stage.dl_x_video"));
                    ctx.edit(&tf(lang, "tool.x_dl_video", &[&id.to_string(), &author]))
                        .await;

                    let mut last_err: Option<anyhow::Error> = None;
                    for cand_url in &candidates {
                        match ctx
                            .state
                            .tiiezhu
                            .download_media_to_dir(
                                cand_url,
                                &dir,
                                "twitter_video",
                                "mp4",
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
                                    &tf(lang, "tool.x_caption", &[&author, &snippet, &sz]),
                                    1020,
                                );
                                match send_media(&ctx.bot, ctx.chat, &path, &caption).await {
                                    Ok(()) => {
                                        ctx.edit_with_kb(
                                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                                            platform_dl_back_kb(lang),
                                        )
                                        .await;
                                        cleanup(None, &dir).await;
                                        return;
                                    }
                                    Err(e) => {
                                        ctx.edit_with_kb(
                                            &tf(
                                                lang,
                                                "tool.send_video_failed",
                                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                            ),
                                            platform_dl_back_kb(lang),
                                        )
                                        .await;
                                        cleanup(None, &dir).await;
                                        return;
                                    }
                                }
                            }
                            Err(e)
                                if e.downcast_ref::<crate::omniget::OmnigetError>().is_some() =>
                            {
                                ctx.edit_with_kb(
                                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                                    platform_dl_back_kb(lang),
                                )
                                .await;
                                cleanup(None, &dir).await;
                                return;
                            }
                            Err(e) => {
                                last_err = Some(e);
                            }
                        }
                    }
                    let msg = last_err
                        .map(|e| fmt_job_err(id, &e, cfg.job_timeout_secs, lang))
                        .unwrap_or_else(|| tf(lang, "tool.x_dl_failed", &[&id.to_string()]));
                    ctx.edit_with_kb(&msg, platform_dl_back_kb(lang)).await;
                    cleanup(None, &dir).await;
                    return;
                }

                if !res.photos.is_empty() {
                    ctx.stage(Some(author.clone()), t(lang, "stage.dl_x_photo"));
                    ctx.edit(&tf(
                        lang,
                        "tool.x_dl_photos",
                        &[
                            &id.to_string(),
                            &res.photos.len().min(10).to_string(),
                            &author,
                        ],
                    ))
                    .await;
                    let mut imgs = Vec::new();
                    for (idx, purl) in res.photos.iter().take(10).enumerate() {
                        if let Ok(img) = ctx
                            .state
                            .tiiezhu
                            .download_image_bytes(purl, TELEGRAM_PHOTO_MAX_BYTES, &cancel)
                            .await
                        {
                            imgs.push((idx, img));
                        }
                    }
                    if imgs.is_empty() {
                        ctx.edit_with_kb(
                            &tf(lang, "tool.x_photo_failed", &[&id.to_string()]),
                            platform_dl_back_kb(lang),
                        )
                        .await;
                    } else if imgs.len() == 1 {
                        let (_, img) = imgs.remove(0);
                        let cap = truncate(
                            &tf(lang, "tool.x_caption_short", &[&author, &snippet]),
                            1020,
                        );
                        let _ = ctx
                            .bot
                            .send_photo(
                                ctx.chat,
                                InputFile::memory(img.bytes)
                                    .file_name(format!("x_photo.{}", img.ext)),
                            )
                            .caption(cap)
                            .await;
                        ctx.edit_with_kb(
                            &tf(lang, "tool.x_done_one", &[&id.to_string()]),
                            platform_dl_back_kb(lang),
                        )
                        .await;
                    } else {
                        let count = imgs.len();
                        let media: Vec<InputMedia> = imgs
                            .into_iter()
                            .enumerate()
                            .map(|(i, (_, img))| {
                                let mut m = InputMediaPhoto::new(
                                    InputFile::memory(img.bytes).file_name(format!(
                                        "x_photo_{}.{}",
                                        i + 1,
                                        img.ext
                                    )),
                                );
                                if i == 0 {
                                    m = m.caption(truncate(
                                        &tf(lang, "tool.x_caption_short", &[&author, &snippet]),
                                        1020,
                                    ));
                                }
                                InputMedia::Photo(m)
                            })
                            .collect();
                        let _ = ctx.bot.send_media_group(ctx.chat, media).await;
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.x_done_count",
                                &[&id.to_string(), &count.to_string()],
                            ),
                            platform_dl_back_kb(lang),
                        )
                        .await;
                    }
                    cleanup(None, &dir).await;
                    return;
                }

                ctx.edit_with_kb(
                    &tf(lang, "tool.x_no_media", &[&id.to_string()]),
                    platform_dl_back_kb(lang),
                )
                .await;
            }
            Err(e) => {
                let safe = explain_platform_auth_hint(
                    lang,
                    "Twitter/X",
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                );
                ctx.edit_with_kb(&safe, platform_dl_back_kb(lang)).await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

pub(crate) async fn start_soundcloud(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let clean_url = match tiiezhu::validate_soundcloud_url(raw_url) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {}", crate::errsafe::safe_err(&e)))
                .reply_markup(platform_dl_back_kb(lang))
                .await?;
            return Ok(());
        }
    };
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        clean_url.clone(),
        t(lang, "tool.job_soundcloud"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), platform_dl_back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.fetch_sc"));
        ctx.edit(&tf(lang, "tool.sc_checking", &[&id.to_string()]))
            .await;

        let dir = unique_temp_dir(&cfg.download_dir, "sc", id);
        let max_bytes = cfg.max_file_bytes();
        let mut title = "SoundCloud Track".to_string();
        let mut artist: Option<String> = None;
        let mut direct_http_stream: Option<String> = None;
        let mut api_hard_err: Option<anyhow::Error> = None;

        if ctx.state.tiiezhu.is_configured() {
            match ctx
                .state
                .tiiezhu
                .resolve_soundcloud(&clean_url, &cancel)
                .await
            {
                Ok(res) => {
                    if !res.title.trim().is_empty() {
                        title = res.title;
                    }
                    artist = res.artist;
                    direct_http_stream = res
                        .streams
                        .iter()
                        .find(|s| {
                            !s.url.contains(".m3u8")
                                && s.protocol
                                    .as_deref()
                                    .is_none_or(|p| !p.to_ascii_lowercase().contains("hls"))
                        })
                        .map(|s| s.url.clone())
                        .or_else(|| res.stream_url.filter(|u| !u.contains(".m3u8")));
                }
                Err(e) if !tiiezhu::can_fallback_after_api_err(&e) => {
                    api_hard_err = Some(e);
                }
                Err(e) => {
                    tracing::warn!(
                        job_id = id,
                        error = %crate::errsafe::safe_err(&e),
                        "Tiiezhu API /v1/soundcloud gagal, fallback ke yt-dlp lokal"
                    );
                }
            }
        }

        if let Some(err) = api_hard_err {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.job_failed_plain",
                    &[&id.to_string(), &crate::errsafe::safe_err(&err)],
                ),
                platform_dl_back_kb(lang),
            )
            .await;
            cleanup(None, &dir).await;
            return;
        }

        // Coba unduh stream progresif langsung dari hasil API bila tersedia.
        if let Some(ref stream_url) = direct_http_stream {
            ctx.stage(Some(title.clone()), t(lang, "stage.dl_sc_audio"));
            ctx.edit(&tf(
                lang,
                "tool.dl_quoted",
                &[&id.to_string(), &truncate(&title, 70)],
            ))
            .await;
            if let Ok((path, size, _)) = ctx
                .state
                .tiiezhu
                .download_media_to_dir(
                    stream_url,
                    &dir,
                    &title,
                    "mp3",
                    max_bytes,
                    cfg.job_timeout_secs,
                    &cancel,
                )
                .await
            {
                let sz = fmt_bytes(size);
                ctx.stage(None, t(lang, "stage.send_audio"));
                ctx.edit(&tf(lang, "tool.send_audio_msg", &[&id.to_string(), &sz]))
                    .await;
                let mut req = ctx
                    .bot
                    .send_audio(ctx.chat, InputFile::file(&path))
                    .title(truncate(&title, 120))
                    .caption(truncate(&tf(lang, "tool.sc_caption", &[&title, &sz]), 1020));
                if let Some(ref perf) = artist {
                    req = req.performer(truncate(perf, 120));
                }
                if req.await.is_ok() {
                    ctx.edit_with_kb(
                        &tf(lang, "job.done", &[&id.to_string(), &sz]),
                        platform_dl_back_kb(lang),
                    )
                    .await;
                    cleanup(None, &dir).await;
                    return;
                }
            }
        }

        // Fallback via yt-dlp lokal (menangani HLS/m3u8 & konversi MP3 otomatis).
        ctx.stage(Some(title.clone()), t(lang, "stage.dl_sc_mp3"));
        ctx.edit(&tf(
            lang,
            "tool.sc_dl_fallback",
            &[&id.to_string(), &truncate(&title, 60)],
        ))
        .await;
        match omniget::run_ytdlp_audio_url(
            &cfg.ytdlp_bin,
            &cfg.ffmpeg_bin,
            &clean_url,
            &dir,
            cfg.job_timeout_secs,
            &cancel,
        )
        .await
        {
            Ok(path) => {
                let size = tokio::fs::metadata(&path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                if size == 0 {
                    ctx.edit_with_kb(
                        &tf(lang, "tool.sc_audio_empty", &[&id.to_string()]),
                        platform_dl_back_kb(lang),
                    )
                    .await;
                } else if size > max_bytes {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "tool.audio_too_big",
                            &[
                                &format!("{:.1}", size as f64 / 1_048_576.0),
                                &cfg.max_file_mb.to_string(),
                            ],
                        ),
                        platform_dl_back_kb(lang),
                    )
                    .await;
                } else {
                    let sz = fmt_bytes(size);
                    ctx.stage(None, t(lang, "stage.send_audio"));
                    ctx.edit(&tf(lang, "tool.send_audio_msg", &[&id.to_string(), &sz]))
                        .await;
                    let mut req = ctx
                        .bot
                        .send_audio(ctx.chat, InputFile::file(&path))
                        .title(truncate(&title, 120))
                        .caption(truncate(&tf(lang, "tool.sc_caption", &[&title, &sz]), 1020));
                    if let Some(ref perf) = artist {
                        req = req.performer(truncate(perf, 120));
                    }
                    match req.await {
                        Ok(_) => {
                            ctx.edit_with_kb(
                                &tf(lang, "job.done", &[&id.to_string(), &sz]),
                                platform_dl_back_kb(lang),
                            )
                            .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "tool.send_audio_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                ),
                                platform_dl_back_kb(lang),
                            )
                            .await;
                        }
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    platform_dl_back_kb(lang),
                )
                .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

pub(crate) async fn start_gdrive(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let trimmed = raw_url.trim().to_string();
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        trimmed.clone(),
        t(lang, "tool.job_gdrive"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), platform_dl_back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, t(lang, "stage.fetch_gdrive"));
        ctx.edit(&tf(lang, "tool.gdrive_checking", &[&id.to_string()]))
            .await;

        let dir = unique_temp_dir(&cfg.download_dir, "gdrive", id);
        let max_bytes = cfg.max_file_bytes();

        match ctx.state.tiiezhu.resolve_gdrive(&trimmed, &cancel).await {
            Ok(info) => {
                let mut dl_kb_rows = Vec::new();
                if let Ok(u) = reqwest::Url::parse(&info.direct_download_url) {
                    dl_kb_rows.push(vec![InlineKeyboardButton::url(
                        t(lang, "tool.gdrive_browser_btn"),
                        u,
                    )]);
                }
                dl_kb_rows.push(vec![
                    InlineKeyboardButton::callback(
                        format!("⬅️ {}", t(lang, "menu.group.download")),
                        "menu:g:download",
                    ),
                    InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
                ]);
                let dl_kb = InlineKeyboardMarkup::new(dl_kb_rows);

                let mime_line = info
                    .mime_type
                    .as_deref()
                    .map(|m| tf(lang, "tool.gdrive_type", &[m]))
                    .unwrap_or_default();

                if let Some(sz) = info.size_bytes {
                    if sz > max_bytes {
                        let text = tf(
                            lang,
                            "tool.gdrive_over_limit",
                            &[
                                &info.filename,
                                &fmt_bytes(sz),
                                &mime_line,
                                &cfg.max_file_mb.to_string(),
                                &info.direct_download_url,
                            ],
                        );
                        ctx.edit_with_kb(&truncate(&text, TELEGRAM_MAX_TEXT_CHARS - 16), dl_kb)
                            .await;
                        cleanup(None, &dir).await;
                        return;
                    }
                }

                ctx.stage(Some(info.filename.clone()), t(lang, "stage.dl_gdrive"));
                ctx.edit(&tf(
                    lang,
                    "tool.dl_plain",
                    &[&id.to_string(), &truncate(&info.filename, 60)],
                ))
                .await;

                let ext_hint = info
                    .filename
                    .rsplit_once('.')
                    .map(|(_, e)| e)
                    .unwrap_or("bin");
                match ctx
                    .state
                    .tiiezhu
                    .download_media_to_dir(
                        &info.direct_download_url,
                        &dir,
                        &info.filename,
                        ext_hint,
                        max_bytes,
                        cfg.job_timeout_secs,
                        &cancel,
                    )
                    .await
                {
                    Ok((path, actual_size, _)) => {
                        let actual_sz = fmt_bytes(actual_size);
                        ctx.stage(None, t(lang, "stage.send_file"));
                        ctx.edit(&tf(lang, "job.send_file", &[&id.to_string(), &actual_sz]))
                            .await;
                        let caption = truncate(
                            &tf(
                                lang,
                                "tool.gdrive_caption",
                                &[&info.filename, &actual_sz, &mime_line],
                            ),
                            1020,
                        );
                        match send_media(&ctx.bot, ctx.chat, &path, &caption).await {
                            Ok(()) => {
                                ctx.edit_with_kb(
                                    &tf(
                                        lang,
                                        "tool.done_sent",
                                        &[
                                            &id.to_string(),
                                            &truncate(&info.filename, 60),
                                            &actual_sz,
                                        ],
                                    ),
                                    platform_dl_back_kb(lang),
                                )
                                .await;
                            }
                            Err(e) => {
                                ctx.edit_with_kb(
                                    &tf(
                                        lang,
                                        "tool.gdrive_send_failed",
                                        &[
                                            &id.to_string(),
                                            &crate::errsafe::safe_err(&e),
                                            &info.direct_download_url,
                                        ],
                                    ),
                                    dl_kb,
                                )
                                .await;
                            }
                        }
                    }
                    Err(e) => {
                        let text = tf(
                            lang,
                            "tool.gdrive_dl_failed",
                            &[
                                &info.filename,
                                &info.size_human,
                                &mime_line,
                                &crate::errsafe::safe_err(&e),
                                &info.direct_download_url,
                                &info.view_url,
                            ],
                        );
                        ctx.edit_with_kb(&truncate(&text, TELEGRAM_MAX_TEXT_CHARS - 16), dl_kb)
                            .await;
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    platform_dl_back_kb(lang),
                )
                .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

pub(crate) async fn start_terabox(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let clean_url = match tiiezhu::validate_terabox_url(raw_url) {
        Ok((u, _)) => u,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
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
        t(lang, "tool.job_terabox"),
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

        ctx.stage(None, t(lang, "stage.fetch_terabox"));
        ctx.edit(&tf(lang, "tool.tb_checking", &[&id.to_string()]))
            .await;

        let dir = unique_temp_dir(&cfg.download_dir, "terabox", id);
        match ctx
            .state
            .tiiezhu
            .fetch_terabox_info(&clean_url, &cancel)
            .await
        {
            Ok(info) => {
                let max_bytes = cfg.max_file_bytes();
                let single_downloadable = info
                    .files
                    .first()
                    .filter(|f| info.files.len() == 1 && !f.is_dir)
                    .and_then(|f| f.dlink.as_deref().map(|dl| (f, dl)));

                if let Some((file, dlink)) = single_downloadable {
                    if file.size_bytes > 0 && file.size_bytes <= max_bytes {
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
                            .unwrap_or("bin");
                        match ctx
                            .state
                            .tiiezhu
                            .download_media_to_dir(
                                dlink,
                                &dir,
                                &file.filename,
                                ext_hint,
                                max_bytes,
                                cfg.job_timeout_secs,
                                &cancel,
                            )
                            .await
                        {
                            Ok((path, actual_size, _)) => {
                                let actual_sz = fmt_bytes(actual_size);
                                ctx.stage(None, t(lang, "stage.send_file"));
                                ctx.edit(&tf(
                                    lang,
                                    "job.send_file",
                                    &[&id.to_string(), &actual_sz],
                                ))
                                .await;
                                let caption = truncate(
                                    &tf(lang, "tool.tb_caption", &[&file.filename, &actual_sz]),
                                    1020,
                                );
                                match send_media(&ctx.bot, ctx.chat, &path, &caption).await {
                                    Ok(()) => {
                                        ctx.edit_with_kb(
                                            &tf(
                                                lang,
                                                "tool.done_sent",
                                                &[
                                                    &id.to_string(),
                                                    &truncate(&file.filename, 60),
                                                    &actual_sz,
                                                ],
                                            ),
                                            page_back_kb(3, lang),
                                        )
                                        .await;
                                        cleanup(None, &dir).await;
                                        return;
                                    }
                                    Err(e) => {
                                        ctx.edit_with_kb(
                                            &tf(
                                                lang,
                                                "tool.tb_send_failed",
                                                &[
                                                    &id.to_string(),
                                                    &crate::errsafe::safe_err(&e),
                                                    dlink,
                                                ],
                                            ),
                                            page_back_kb(3, lang),
                                        )
                                        .await;
                                        cleanup(None, &dir).await;
                                        return;
                                    }
                                }
                            }
                            Err(e) => {
                                let text = tf(
                                    lang,
                                    "tool.tb_dl_failed",
                                    &[
                                        &file.filename,
                                        &sz_label,
                                        &crate::errsafe::safe_err(&e),
                                        dlink,
                                        &info.share_url,
                                    ],
                                );
                                ctx.edit_with_kb(
                                    &truncate(&text, TELEGRAM_MAX_TEXT_CHARS - 16),
                                    page_back_kb(3, lang),
                                )
                                .await;
                                cleanup(None, &dir).await;
                                return;
                            }
                        }
                    }
                }

                let mut lines = vec![tf(
                    lang,
                    "tool.tb_list_title",
                    &[&info.files.len().to_string(), &cfg.max_file_mb.to_string()],
                )];
                for (i, f) in info.files.iter().take(15).enumerate() {
                    let tag = if f.is_dir { "📁" } else { "📄" };
                    let sz = if f.is_dir {
                        t(lang, "tool.tb_folder").into()
                    } else {
                        fmt_bytes(f.size_bytes)
                    };
                    let over = if !f.is_dir && f.size_bytes > max_bytes {
                        t(lang, "tool.tb_over_limit")
                    } else {
                        ""
                    };
                    lines.push(format!("{}. {tag} {} ({sz}){over}", i + 1, f.filename));
                    if let Some(ref dl) = f.dlink {
                        lines.push(format!("   Direct: {dl}"));
                    }
                }
                lines.push(tf(lang, "tool.tb_share_links", &[&info.share_url]));
                ctx.edit_with_kb(
                    &truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16),
                    page_back_kb(3, lang),
                )
                .await;
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.tb_failed",
                        &[&id.to_string(), &crate::errsafe::safe_err(&e), &clean_url],
                    ),
                    page_back_kb(3, lang),
                )
                .await;
            }
        }
        cleanup(None, &dir).await;
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_file_upload(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    file_id: FileId,
    file_size: Option<u64>,
    filename: String,
    ext: String,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    if let Err(e) = tiiezhu::validate_clooud_upload_ext(&ext) {
        bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
            .reply_markup(page_back_kb(3, lang))
            .await?;
        return Ok(());
    }
    let max_in = state
        .config
        .max_file_bytes()
        .min(TELEGRAM_GETFILE_MAX_BYTES);
    if let Some(sz) = file_size {
        if sz > max_in {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "tool.upload_too_big",
                    &[&fmt_bytes(sz), &(max_in / 1_048_576).to_string()],
                ),
            )
            .reply_markup(page_back_kb(3, lang))
            .await?;
            return Ok(());
        }
    }

    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        filename.clone(),
        t(lang, "tool.job_upload"),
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

        ctx.stage(None, t(lang, "stage.dl_file_tg"));
        ctx.edit(&tf(lang, "tool.dl_file_tg", &[&id.to_string()]))
            .await;

        let tg_file = match ctx.bot.get_file(file_id).await {
            Ok(f) => f,
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "tool.upload_info_failed",
                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                    ),
                    page_back_kb(3, lang),
                )
                .await;
                return;
            }
        };
        if u64::from(tg_file.size) > max_in {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.upload_file_too_big",
                    &[
                        &id.to_string(),
                        &fmt_bytes(u64::from(tg_file.size)),
                        &(max_in / 1_048_576).to_string(),
                    ],
                ),
                page_back_kb(3, lang),
            )
            .await;
            return;
        }

        let mut cursor = Cursor::new(Vec::<u8>::new());
        if let Err(e) = ctx.bot.download_file(&tg_file.path, &mut cursor).await {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "tool.upload_dl_failed",
                    &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                ),
                page_back_kb(3, lang),
            )
            .await;
            return;
        }
        let raw_bytes = cursor.into_inner();
        if raw_bytes.is_empty() {
            ctx.edit_with_kb(
                &tf(lang, "tool.upload_empty", &[&id.to_string()]),
                page_back_kb(3, lang),
            )
            .await;
            return;
        }

        ctx.stage(None, t(lang, "stage.upload_file"));
        ctx.edit(&tf(
            lang,
            "tool.upload_uploading",
            &[
                &id.to_string(),
                &truncate(&filename, 50),
                &fmt_bytes(raw_bytes.len() as u64),
            ],
        ))
        .await;

        match ctx
            .state
            .tiiezhu
            .upload_file_to_clooud(&raw_bytes, &filename, &ext, &cancel)
            .await
        {
            Ok(res) => {
                let sz = fmt_bytes(res.size_bytes.unwrap_or(raw_bytes.len() as u64));
                let expiry = res
                    .expires_in
                    .as_deref()
                    .unwrap_or_else(|| t(lang, "tool.upload_expiry_default"));
                let uploaded_line = res
                    .uploaded_at
                    .as_deref()
                    .map(|t| tf(lang, "tool.upload_uploaded_at", &[t]))
                    .unwrap_or_default();
                let msg = tf(
                    lang,
                    "tool.upload_done",
                    &[&res.name, &sz, expiry, &uploaded_line, &res.url],
                );
                ctx.edit_with_kb(
                    &truncate(&msg, TELEGRAM_MAX_TEXT_CHARS - 16),
                    page_back_kb(3, lang),
                )
                .await;
            }
            Err(e) => {
                ctx.edit_with_kb(&fmt_job_err(id, &e, 30, lang), page_back_kb(3, lang))
                    .await;
            }
        }
    });
    Ok(())
}

// ============================================================================
// 8. /findpreset & /amfind — Pencarian Preset Alight Motion Publik
// ============================================================================

pub(crate) fn ampreset_api_to_catalog_items(
    resp: &tiiezhu::AmPresetSearchApiResponse,
) -> Vec<AmPresetCatalogItem> {
    resp.items
        .iter()
        .map(|it| {
            let preset_type = match (it.preset_url.is_some(), it.xml_url.is_some()) {
                (true, true) => "5MB + XML".to_string(),
                (true, false) => "5MB".to_string(),
                (false, true) => "XML".to_string(),
                (false, false) => "Preset".to_string(),
            };
            let catalog_source: &'static str = match it.source.as_str() {
                "amfinder.web.id" => "amfinder.web.id",
                "github_sakanaadesuka" => "GitHub/SakanaaDesuKa",
                "github_lenwyy" => "GitHub/Lenwyy",
                _ => "Katalog Publik",
            };
            let amfinder_page = if it.source == "amfinder.web.id" {
                it.source_url.clone()
            } else {
                None
            };
            AmPresetCatalogItem {
                title: it.title.clone(),
                author: it.author.clone(),
                preset_type,
                preset_count: None,
                views: None,
                likes: None,
                preset_link: it.preset_url.clone(),
                xml_link: it.xml_url.clone(),
                source_url: it.source_url.clone(),
                preview_url: it.video_url.clone().or_else(|| it.thumbnail_url.clone()),
                amfinder_page,
                catalog_source,
            }
        })
        .collect()
}

pub(crate) async fn start_findpreset(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_query: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let query = match tiiezhu::validate_query(raw_query) {
        Ok(q) => q,
        Err(e) => {
            bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                .reply_markup(findpreset_prompt_kb(lang))
                .await?;
            return Ok(());
        }
    };
    // Gate kuota ringan (v36, no. 3): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(
            chat,
            tf(lang, "tool.findpreset_searching", &[&truncate(&query, 60)]),
        )
        .await?;

    tokio::spawn(async move {
        let cancel = CancellationToken::new();

        // API-first via Tiiezhu API v1.13 `POST /v1/ampreset/search`, fallback ke katalog lokal.
        if state.tiiezhu.is_configured() {
            match state
                .tiiezhu
                .search_ampresets(&query, Some(25), &cancel)
                .await
            {
                Ok(api_resp) => {
                    let found = ampreset_api_to_catalog_items(&api_resp);
                    if !found.is_empty() {
                        let cid = state.put_preset_search(query.clone(), found.clone());
                        let (text, kb) = format_findpreset_page(lang, &cid, &query, &found, 0);
                        let _ = bot
                            .edit_message_text(chat, status.id, text)
                            .reply_markup(kb)
                            .await;
                        return;
                    }
                    let suggestions =
                        tools::fetch_amfinder_suggestions(&state.http, &query, &cancel).await;
                    let mut msg = tf(
                        lang,
                        "tool.findpreset_not_found",
                        &[&truncate(&query, 60), &api_resp.total_catalog.to_string()],
                    );
                    if !suggestions.is_empty() {
                        msg.push_str(t(lang, "tool.findpreset_suggest"));
                        for s in suggestions.iter().take(6) {
                            msg.push_str(&format!("• {s}\n"));
                        }
                    }
                    msg.push_str(t(lang, "tool.findpreset_try_other"));
                    let _ = bot
                        .edit_message_text(
                            chat,
                            status.id,
                            truncate(&msg, TELEGRAM_MAX_TEXT_CHARS - 16),
                        )
                        .reply_markup(findpreset_prompt_kb(lang))
                        .await;
                    return;
                }
                Err(e) if !tiiezhu::can_fallback_after_api_err(&e) => {
                    let _ = bot
                        .edit_message_text(
                            chat,
                            status.id,
                            tf(
                                lang,
                                "tool.findpreset_failed",
                                &[&crate::errsafe::safe_err(&e)],
                            ),
                        )
                        .reply_markup(page_back_kb(2, lang))
                        .await;
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        error = %crate::errsafe::safe_err(&e),
                        "Tiiezhu API /v1/ampreset/search gagal, memakai fallback katalog lokal"
                    );
                }
            }
        }

        let (catalog, sources) = match get_or_fetch_preset_catalog(&state, &cancel).await {
            Ok(pair) => pair,
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        tf(
                            lang,
                            "tool.findpreset_failed",
                            &[&crate::errsafe::safe_err(&e)],
                        ),
                    )
                    .reply_markup(page_back_kb(2, lang))
                    .await;
                return;
            }
        };

        let found = tools::search_presets_in_catalog(&catalog, &query);
        if found.is_empty() {
            let suggestions = tools::fetch_amfinder_suggestions(&state.http, &query, &cancel).await;
            let mut msg = tf(
                lang,
                "tool.findpreset_not_found_total",
                &[
                    &truncate(&query, 60),
                    &catalog.len().to_string(),
                    &sources.join(", "),
                ],
            );
            if !suggestions.is_empty() {
                msg.push_str(t(lang, "tool.findpreset_suggest_amf"));
                for s in suggestions.iter().take(6) {
                    msg.push_str(&format!("• {s}\n"));
                }
            }
            msg.push_str(t(lang, "tool.findpreset_browser_note"));
            let _ = bot
                .edit_message_text(
                    chat,
                    status.id,
                    truncate(&msg, TELEGRAM_MAX_TEXT_CHARS - 16),
                )
                .reply_markup(findpreset_prompt_kb(lang))
                .await;
            return;
        }

        let cid = state.put_preset_search(query.clone(), found.clone());
        let (text, kb) = format_findpreset_page(lang, &cid, &query, &found, 0);
        let _ = bot
            .edit_message_text(chat, status.id, text)
            .reply_markup(kb)
            .await;
    });
    Ok(())
}

async fn get_or_fetch_preset_catalog(
    state: &AppState,
    cancel: &CancellationToken,
) -> anyhow::Result<(Vec<AmPresetCatalogItem>, Vec<&'static str>)> {
    if let Some(cached) = state.get_preset_catalog_cache() {
        return Ok(cached);
    }
    let fresh = tools::fetch_am_preset_catalog(&state.http, cancel).await?;
    state.set_preset_catalog_cache(fresh.0.clone(), fresh.1.clone());
    Ok(fresh)
}

fn fmt_compact_num(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub(crate) fn format_findpreset_page(
    lang: Lang,
    cid: &str,
    query: &str,
    items: &[AmPresetCatalogItem],
    page: usize,
) -> (String, InlineKeyboardMarkup) {
    let total = items.len();
    let total_pages = total.div_ceil(PRESET_PAGE_SIZE).max(1);
    let pg = page.min(total_pages - 1);
    let start = pg * PRESET_PAGE_SIZE;
    let end = (start + PRESET_PAGE_SIZE).min(total);

    let mut text = tf(
        lang,
        "tool.findpreset_page_title",
        &[
            &truncate(query, 50),
            &(pg + 1).to_string(),
            &total_pages.to_string(),
            &total.to_string(),
        ],
    );
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    let mut pick_row: Vec<InlineKeyboardButton> = Vec::new();

    for (idx, item) in items[start..end].iter().enumerate() {
        let abs_idx = start + idx;
        let num = abs_idx + 1;
        let mut stats = vec![item.preset_type.clone()];
        if let Some(v) = item.views {
            stats.push(format!("👁️ {}", fmt_compact_num(v)));
        }
        if let Some(l) = item.likes {
            stats.push(format!("❤️ {}", fmt_compact_num(l)));
        }
        if item.preset_link.is_some() || item.xml_link.is_some() {
            stats.push(t(lang, "tool.findpreset_direct_link").into());
        }
        text.push_str(&tf(
            lang,
            "tool.findpreset_item",
            &[
                &num.to_string(),
                &truncate(&item.title, 65),
                &truncate(&item.author, 32),
                &stats.join(" · "),
            ],
        ));
        pick_row.push(InlineKeyboardButton::callback(
            format!("{num}"),
            format!("fp:sel:{cid}:{abs_idx}"),
        ));
    }
    text.push_str(t(lang, "tool.findpreset_pick"));
    if !pick_row.is_empty() {
        rows.push(pick_row);
    }

    let mut nav = Vec::new();
    if pg > 0 {
        nav.push(InlineKeyboardButton::callback(
            t(lang, "tool.prev_alt"),
            format!("fp:pg:{cid}:{}", pg - 1),
        ));
    }
    if pg + 1 < total_pages {
        nav.push(InlineKeyboardButton::callback(
            t(lang, "tool.next_alt"),
            format!("fp:pg:{cid}:{}", pg + 1),
        ));
    }
    if !nav.is_empty() {
        rows.push(nav);
    }
    rows.push(vec![
        InlineKeyboardButton::callback(format!("⬅️ {}", t(lang, "menu.group.foto")), "menu:g:foto"),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);

    (
        truncate(&text, TELEGRAM_MAX_TEXT_CHARS - 16),
        InlineKeyboardMarkup::new(rows),
    )
}

pub(crate) fn format_findpreset_detail(
    lang: Lang,
    cid: &str,
    item: &AmPresetCatalogItem,
    idx: usize,
) -> (String, InlineKeyboardMarkup) {
    let back_page = idx / PRESET_PAGE_SIZE;
    let mut text = tf(
        lang,
        "tool.findpreset_detail_head",
        &[
            &truncate(&item.title, 120),
            &truncate(&item.author, 60),
            &item.preset_type,
        ],
    );
    if let Some(cnt) = item.preset_count {
        text.push_str(&tf(lang, "tool.findpreset_links", &[&cnt.to_string()]));
    }
    if let Some(v) = item.views {
        text.push_str(&tf(lang, "tool.findpreset_views", &[&fmt_compact_num(v)]));
    }
    if let Some(l) = item.likes {
        text.push_str(&tf(lang, "tool.findpreset_likes", &[&fmt_compact_num(l)]));
    }
    text.push('\n');

    if let Some(ref link) = item.preset_link {
        text.push_str(&tf(lang, "tool.findpreset_link_5mb", &[link]));
    }
    if let Some(ref xml) = item.xml_link {
        text.push_str(&tf(lang, "tool.findpreset_link_xml", &[xml]));
    }
    if let Some(ref src) = item.source_url {
        text.push_str(&tf(lang, "tool.findpreset_link_src", &[src]));
    }
    if let Some(ref page) = item.amfinder_page {
        text.push_str(&tf(lang, "tool.findpreset_link_page", &[page]));
    }
    if let Some(ref prev) = item.preview_url {
        text.push_str(&tf(lang, "tool.findpreset_link_preview", &[prev]));
    }

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "tool.back_to_list"),
        format!("fp:pg:{cid}:{back_page}"),
    )]);
    rows.push(vec![
        InlineKeyboardButton::callback(format!("⬅️ {}", t(lang, "menu.group.foto")), "menu:g:foto"),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);

    (
        truncate(&text, TELEGRAM_MAX_TEXT_CHARS - 16),
        InlineKeyboardMarkup::new(rows),
    )
}

// ============ v41: temp mail (API no. 132-134) ============
// `mailbox_token` TIDAK PERNAH diformat ke teks user / log — token hanya
// dibaca dari store dan diteruskan sebagai parameter query ke API.

/// Pesan error temp mail yang jujur dari kode error API (404 = mailbox
/// tidak ada/kedaluwarsa, 429 = batas server tercapai). `None` → pakai
/// `safe_err` seperti handler lain.
fn tempmail_error_text(err: &anyhow::Error, lang: Lang) -> Option<String> {
    let ce = err.downcast_ref::<tiiezhu::TiiezhuClientError>()?;
    match (ce.status, ce.code.as_deref()) {
        (404, _) => Some(t(lang, "tool.tempmail_not_found").to_string()),
        (429, _) => Some(t(lang, "tool.tempmail_limit_api").to_string()),
        _ => None,
    }
}

/// Pemetaan error jujur khusus `POST /v1/tempmail/restore` (v61):
/// 400 (pola salah), 403 `mailbox_restore_forbidden` (bukan milikmu / tanpa
/// tombstone non-owner), 409 `mailbox_still_active` (masih aktif), 429
/// (batas/burst tercapai). Error lain tetap `None` → fallback generik.
pub(crate) fn tempmail_restore_error_text(err: &anyhow::Error, lang: Lang) -> Option<String> {
    let ce = err.downcast_ref::<tiiezhu::TiiezhuClientError>()?;
    match (ce.status, ce.code.as_deref()) {
        (400, _) => Some(t(lang, "tool.tempmail_restore_invalid").to_string()),
        (403, Some("mailbox_restore_forbidden")) => {
            Some(t(lang, "tool.tempmail_restore_forbidden").to_string())
        }
        (409, Some("mailbox_still_active")) => {
            Some(t(lang, "tool.tempmail_restore_active").to_string())
        }
        (429, _) => Some(t(lang, "tool.tempmail_limit_api").to_string()),
        _ => None,
    }
}

/// Daftar mailbox aktif user — alamat + masa berlaku saja, TANPA token.
pub(crate) fn format_tempmail_list(lang: Lang, boxes: &[TempMailbox]) -> String {
    if boxes.is_empty() {
        return t(lang, "tool.tempmail_list_empty").to_string();
    }
    let mut lines = vec![tf(
        lang,
        "tool.tempmail_list_title",
        &[&boxes.len().to_string(), &TEMPMAIL_MAX_PER_USER.to_string()],
    )];
    for (i, mb) in boxes.iter().enumerate() {
        lines.push(format!(
            "{}. 📧 {}\n   ⏰ {}",
            i + 1,
            mb.address,
            mb.expires_at_wib
        ));
    }
    lines.join("\n")
}

/// Kartu mailbox yang baru dibuat — alamat + masa berlaku saja, TANPA token.
pub(crate) fn format_tempmail_created(lang: Lang, mb: &TempMailbox) -> String {
    tf(
        lang,
        "tool.tempmail_created",
        &[&mb.address, &mb.expires_at_wib],
    )
}

/// Kartu mailbox yang baru dipulihkan — alamat + masa berlaku baru + catatan
/// jujur email lama tidak kembali, TANPA token.
pub(crate) fn format_tempmail_restored(lang: Lang, mb: &TempMailbox) -> String {
    tf(
        lang,
        "tool.tempmail_restored",
        &[&mb.address, &mb.expires_at_wib],
    )
}

/// Isi inbox: maks 5 pesan, cuplikan ≤150 karakter, OTP + tautan verifikasi
/// ditampilkan sebagai teks (bot TIDAK PERNAH mengikuti tautan). Seluruh
/// teks dipotong ke batas Telegram.
pub(crate) fn format_tempmail_inbox(lang: Lang, inbox: &TempMailInboxResponse) -> String {
    if inbox.messages.is_empty() {
        return tf(lang, "tool.tempmail_inbox_empty", &[&inbox.address]);
    }
    let mut lines = vec![tf(lang, "tool.tempmail_inbox_title", &[&inbox.address])];
    for m in inbox.messages.iter().take(5) {
        lines.push(format!(
            "• {} — {}\n  {}",
            truncate(&m.from, 60),
            truncate(&m.subject, 80),
            truncate(&m.date, 25)
        ));
        if !m.snippet.is_empty() {
            lines.push(format!("  {}", truncate(&m.snippet, 150)));
        }
        if let Some(otp) = &m.otp {
            lines.push(tf(lang, "tool.tempmail_otp_line", &[otp]));
        }
        for link in m.verification_links.iter().take(2) {
            lines.push(tf(lang, "tool.tempmail_link_line", &[link]));
        }
    }
    if inbox.messages.len() > 5 {
        lines.push(tf(
            lang,
            "tool.tempmail_more",
            &[&(inbox.messages.len() - 5).to_string()],
        ));
    }
    truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS - 16)
}

/// Keyboard daftar mailbox: tiap mailbox 1 baris (inbox + hapus), lalu
/// tombol buat baru + kembali ke menu.
pub(crate) fn tempmail_list_kb(lang: Lang, boxes: &[TempMailbox]) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    for mb in boxes {
        rows.push(vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.tempmail_inbox_btn"),
                format!("tm:i:{}", mb.id),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.tempmail_delete_btn"),
                format!("tm:d:{}", mb.id),
            ),
        ]);
    }
    rows.push(vec![
        InlineKeyboardButton::callback(t(lang, "tool.tempmail_new_btn"), "tm:n"),
        InlineKeyboardButton::callback(t(lang, "tool.tempmail_restore_btn"), "tm:r"),
    ]);
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.home"),
        "menu:p1",
    )]);
    InlineKeyboardMarkup::new(rows)
}

/// Parsing callback pilihan domain (`n:<domain>`), hanya menerima domain resmi.
pub(crate) fn parse_tempmail_domain_callback(rest: &str) -> Option<&'static str> {
    let domain = rest.strip_prefix("n:")?;
    TEMPMAIL_DOMAINS.into_iter().find(|&d| d == domain)
}

/// Keyboard pilihan domain saat membuat mailbox temp mail.
pub(crate) fn tempmail_domain_kb(lang: Lang) -> InlineKeyboardMarkup {
    let mut rows: Vec<Vec<InlineKeyboardButton>> = TEMPMAIL_DOMAINS
        .iter()
        .map(|domain| {
            vec![InlineKeyboardButton::callback(
                format!("📧 @{domain}"),
                format!("tm:n:{domain}"),
            )]
        })
        .collect();
    rows.push(vec![
        InlineKeyboardButton::callback(t(lang, "tool.tempmail_list_btn"), "tm:l"),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]);
    InlineKeyboardMarkup::new(rows)
}

/// Keyboard prompt pulihkan mailbox: kembali ke daftar mailbox atau menu utama.
pub(crate) fn tempmail_restore_prompt_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(t(lang, "tool.tempmail_list_btn"), "tm:l"),
        InlineKeyboardButton::callback(t(lang, "menu.btn.home"), "menu:p1"),
    ]])
}

/// Keyboard kartu mailbox baru: cek inbox + hapus + daftar saya.
pub(crate) fn tempmail_card_kb(lang: Lang, id: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            t(lang, "tool.tempmail_inbox_btn"),
            format!("tm:i:{id}"),
        )],
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.tempmail_delete_btn"),
                format!("tm:d:{id}"),
            ),
            InlineKeyboardButton::callback(t(lang, "tool.tempmail_list_btn"), "tm:l"),
        ],
    ])
}

/// Keyboard pesan inbox: perbarui + hapus + daftar saya.
pub(crate) fn tempmail_inbox_kb(lang: Lang, id: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(
                t(lang, "tool.tempmail_refresh_btn"),
                format!("tm:i:{id}"),
            ),
            InlineKeyboardButton::callback(
                t(lang, "tool.tempmail_delete_btn"),
                format!("tm:d:{id}"),
            ),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "tool.tempmail_list_btn"),
            "tm:l",
        )],
    ])
}

/// Keyboard konfirmasi hapus mailbox.
pub(crate) fn tempmail_delete_confirm_kb(lang: Lang, id: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(t(lang, "tool.tempmail_confirm_yes"), format!("tm:dc:{id}")),
        InlineKeyboardButton::callback(t(lang, "tool.tempmail_confirm_no"), "tm:l"),
    ]])
}

/// Tampilkan daftar mailbox user (dipakai `/tempmail` tanpa argumen +
/// tombol `tm:l`).
pub(crate) async fn show_tempmail_list(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
    let text = if boxes.is_empty() {
        tf(
            lang,
            "tool.tempmail_usage",
            &[&TEMPMAIL_MAX_PER_USER.to_string()],
        )
    } else {
        format_tempmail_list(lang, &boxes)
    };
    bot.send_message(chat, text)
        .reply_markup(tempmail_list_kb(lang, &boxes))
        .await?;
    Ok(())
}

/// Perintah `/tempmail [buat|inbox|hapus]` (v41). Tanpa argumen (atau
/// argumen tak dikenal) → daftar mailbox + cara pakai.
pub(crate) async fn handle_tempmail(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    args: &[&str],
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !state.tiiezhu.has_url() {
        bot.send_message(chat, t(lang, "tool.tempmail_noapi"))
            .await?;
        return Ok(());
    }
    match args.first().copied() {
        Some("buat") => prompt_tempmail_domain(bot, chat, uid, state, lang).await,
        Some("pulihkan") | Some("restore") => match args.get(1).copied() {
            Some(addr) => restore_tempmail_mailbox(bot, chat, uid, addr, state, lang).await,
            None => prompt_tempmail_restore(bot, chat, uid, state, lang).await,
        },
        Some("inbox") => {
            let mb = state
                .tempmail
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .list(uid)
                .into_iter()
                .last();
            match mb {
                Some(mb) => fetch_tempmail_inbox(bot, chat, uid, mb, state, lang).await,
                None => show_tempmail_list(bot, chat, uid, state, lang).await,
            }
        }
        Some("hapus") => {
            let mb = state
                .tempmail
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .list(uid)
                .into_iter()
                .last();
            match mb {
                Some(mb) => {
                    bot.send_message(
                        chat,
                        tf(lang, "tool.tempmail_delete_confirm", &[&mb.address]),
                    )
                    .reply_markup(tempmail_delete_confirm_kb(lang, &mb.id))
                    .await?;
                    Ok(())
                }
                None => show_tempmail_list(bot, chat, uid, state, lang).await,
            }
        }
        _ => show_tempmail_list(bot, chat, uid, state, lang).await,
    }
}

// ============================================================================
// v44 §2: temp mail anti-gagal-diam. Laporan user 2026-12-06 14:57 WIB:
// dua "Membuat mailbox…" tidak pernah selesai dan tidak meninggalkan jejak
// di log (panggilan bot tidak pernah sampai ke API; edit hasil memakai
// `let _ =` sehingga kegagalan edit tertelan diam-diam).
//   (1) `tempmail_log_ok`/`tempmail_log_err` mencatat hasil
//       create/inbox/delete — hanya jenis operasi + status HTTP/kode +
//       4 karakter pertama alamat. Token, alamat lengkap, dan isi pesan
//       TIDAK PERNAH masuk log.
//   (2) `edit_tempmail_status` mencoba edit pesan status; bila edit gagal,
//       mengirim pesan BARU dengan teks + keyboard yang sama, supaya pesan
//       status SELALU selesai.
//   (3) `create` menaikkan progres "masih membuat…" bila belum selesai
//       dalam 15 dtk; timeout 50 dtk dan tanpa retry create tetap.
// ============================================================================

/// Prefix alamat untuk log (4 karakter pertama + "…") — cukup untuk
/// korelasi, tidak cukup untuk mengidentifikasi mailbox.
pub(crate) fn tempmail_addr_prefix(address: &str) -> String {
    let head: String = address.chars().take(4).collect();
    format!("{head}…")
}

/// Log hasil sukses operasi temp mail (server-side).
fn tempmail_log_ok(op: &str, address: &str) {
    tracing::info!(
        op = op,
        addr = %tempmail_addr_prefix(address),
        "tempmail {op} ok"
    );
}

/// Log hasil gagal operasi temp mail (server-side): hanya status HTTP +
/// kode error API (bila ada) — tanpa pesan error lengkap (bisa berisi
/// alamat/token dari upstream) dan tanpa token.
fn tempmail_log_err(op: &str, address: &str, e: &anyhow::Error) {
    let (status, code) = match e.downcast_ref::<tiiezhu::TiiezhuClientError>() {
        Some(ce) => (ce.status, ce.code.clone().unwrap_or_default()),
        None => (0, String::new()),
    };
    tracing::error!(
        op = op,
        addr = %tempmail_addr_prefix(address),
        status = status,
        code = %code,
        "tempmail {op} gagal"
    );
}

/// Edit pesan status temp mail; bila edit gagal (mis. pesan dihapus user
/// atau bot restart di tengah jalan), kirim pesan BARU dengan teks +
/// keyboard yang sama — supaya status temp mail SELALU selesai, tidak
/// pernah menggantung seperti laporan 2026-12-06 14:57 WIB.
async fn edit_tempmail_status(
    bot: &Bot,
    chat: ChatId,
    status_id: teloxide::types::MessageId,
    text: String,
    kb: Option<InlineKeyboardMarkup>,
) {
    let mut req = bot.edit_message_text(chat, status_id, text.clone());
    if let Some(kb) = kb.clone() {
        req = req.reply_markup(kb);
    }
    if req.await.is_err() {
        let mut req = bot.send_message(chat, text);
        if let Some(kb) = kb {
            req = req.reply_markup(kb);
        }
        let _ = req.await;
    }
}

/// Tampilkan pilihan domain sebelum membuat mailbox (`/tempmail buat` + tombol `tm:n`).
/// Cek batas mailbox duluan agar tidak menawarkan pilihan yang pasti gagal.
pub(crate) async fn prompt_tempmail_domain(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !state.tiiezhu.has_url() {
        bot.send_message(chat, t(lang, "tool.tempmail_noapi"))
            .await?;
        return Ok(());
    }
    if crate::lock_or_recover(&state.tempmail).count(uid) >= TEMPMAIL_MAX_PER_USER {
        let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
        bot.send_message(
            chat,
            tf(
                lang,
                "tool.tempmail_limit_user",
                &[&TEMPMAIL_MAX_PER_USER.to_string()],
            ),
        )
        .reply_markup(tempmail_list_kb(lang, &boxes))
        .await?;
        return Ok(());
    }
    bot.send_message(chat, t(lang, "tool.tempmail_domain_prompt"))
        .reply_markup(tempmail_domain_kb(lang))
        .await?;
    Ok(())
}

/// Alur buat mailbox (dipakai tombol pilihan domain `tm:n:<domain>`).
/// Batas per user dicek SEBELUM memanggil API (hemat kuota key layanan).
pub(crate) async fn create_tempmail_mailbox(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    domain: Option<&'static str>,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !state.tiiezhu.has_url() {
        bot.send_message(chat, t(lang, "tool.tempmail_noapi"))
            .await?;
        return Ok(());
    }
    // Gate kuota ringan (v36): kuota harian + gift, tanpa semaphore.
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    if crate::lock_or_recover(&state.tempmail).count(uid) >= TEMPMAIL_MAX_PER_USER {
        let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
        bot.send_message(
            chat,
            tf(
                lang,
                "tool.tempmail_limit_user",
                &[&TEMPMAIL_MAX_PER_USER.to_string()],
            ),
        )
        .reply_markup(tempmail_list_kb(lang, &boxes))
        .await?;
        return Ok(());
    }
    let status = bot
        .send_message(chat, t(lang, "tool.tempmail_creating"))
        .await?;
    let api_domain = domain.filter(|&d| d != TEMPMAIL_DEFAULT_DOMAIN);
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        // v44 §2: progres "masih membuat…" bila create belum selesai
        // dalam 15 dtk (timer balapan; timeout 50 dtk + tanpa retry
        // create tetap — create ulang berisiko mailbox ganda).
        let create_fut = state.tiiezhu.create_tempmail(api_domain, &cancel);
        tokio::pin!(create_fut);
        let result = tokio::select! {
            biased;
            r = &mut create_fut => r,
            () = tokio::time::sleep(Duration::from_secs(15)) => {
                let _ = bot
                    .edit_message_text(chat, status.id, t(lang, "tool.tempmail_still_creating"))
                    .await;
                create_fut.await
            }
        };
        match result {
            Ok(created) => {
                tempmail_log_ok("create", &created.address);
                let created_unix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let mb = TempMailbox {
                    id: crate::crypto_short_id(),
                    address: created.address,
                    expires_at_wib: created.expires_at_wib,
                    token: created.mailbox_token,
                    created_unix,
                };
                // Balapan kecil: user membuat mailbox dari 2 chat sekaligus
                // dan batas tercapai di antara cek dan simpan — mailbox yang
                // sudah terbuat di API jadi yatim (kedaluwarsa 3 hari di
                // server) dan user hanya melihat pesan batas.
                // Guard Mutex TIDAK boleh dipegang melewati .await (future
                // jadi non-Send): hitung dulu, lepas guard, baru await.
                let add_result = {
                    state
                        .tempmail
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .add(uid, mb.clone())
                };
                match add_result {
                    Ok(()) => {
                        let text = format_tempmail_created(lang, &mb);
                        edit_tempmail_status(
                            &bot,
                            chat,
                            status.id,
                            text,
                            Some(tempmail_card_kb(lang, &mb.id)),
                        )
                        .await;
                    }
                    Err(_) => {
                        let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
                        edit_tempmail_status(
                            &bot,
                            chat,
                            status.id,
                            tf(
                                lang,
                                "tool.tempmail_limit_user",
                                &[&TEMPMAIL_MAX_PER_USER.to_string()],
                            ),
                            Some(tempmail_list_kb(lang, &boxes)),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                // Create gagal: tidak ada alamat (mailbox belum terbuat).
                tempmail_log_err("create", "", &e);
                let msg =
                    tempmail_error_text(&e, lang).unwrap_or_else(|| crate::errsafe::safe_err(&e));
                edit_tempmail_status(&bot, chat, status.id, format!("❌ {msg}"), None).await;
            }
        }
    });
    Ok(())
}

/// Simpan hasil `POST /v1/tempmail/restore` ke `TempMailStore` dengan id pendek
/// baru dan token barunya supaya langsung bisa dipakai flow inbox/hapus.
pub(crate) fn store_restored_tempmail(
    store: &mut crate::tempmail::TempMailStore,
    uid: u64,
    restored: crate::tiiezhu_v14::TempMailRestoreResponse,
) -> Result<TempMailbox, crate::tempmail::TempMailStoreError> {
    let created_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mb = TempMailbox {
        id: crate::crypto_short_id(),
        address: restored.address,
        expires_at_wib: restored.expires_at_wib,
        token: restored.mailbox_token,
        created_unix,
    };
    store.add(uid, mb.clone())?;
    Ok(mb)
}

/// Minta user memasukkan alamat temp mail lama untuk dipulihkan (tombol `tm:r`
/// atau `/tempmail pulihkan` tanpa argumen).
pub(crate) async fn prompt_tempmail_restore(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !state.tiiezhu.has_url() {
        bot.send_message(chat, t(lang, "tool.tempmail_noapi"))
            .await?;
        return Ok(());
    }
    if crate::lock_or_recover(&state.tempmail).count(uid) >= TEMPMAIL_MAX_PER_USER {
        let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
        bot.send_message(
            chat,
            tf(
                lang,
                "tool.tempmail_limit_user",
                &[&TEMPMAIL_MAX_PER_USER.to_string()],
            ),
        )
        .reply_markup(tempmail_list_kb(lang, &boxes))
        .await?;
        return Ok(());
    }
    state.set_awaiting(uid, crate::AwaitMode::TempMailRestore);
    bot.send_message(chat, t(lang, "tool.tempmail_restore_prompt"))
        .reply_markup(tempmail_restore_prompt_kb(lang))
        .await?;
    Ok(())
}

/// Alur pulihkan mailbox temp mail lama (v61, API v1.33.10): panggil
/// `POST /v1/tempmail/restore`, simpan token baru ke `TempMailStore` agar
/// langsung bisa dipakai flow inbox/hapus yang sudah ada.
pub(crate) async fn restore_tempmail_mailbox(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_address: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !state.tiiezhu.has_url() {
        bot.send_message(chat, t(lang, "tool.tempmail_noapi"))
            .await?;
        return Ok(());
    }
    let address = raw_address.trim().to_string();
    if !is_valid_tempmail_restore_address(&address) {
        bot.send_message(
            chat,
            format!("❌ {}", t(lang, "tool.tempmail_restore_invalid")),
        )
        .reply_markup(tempmail_restore_prompt_kb(lang))
        .await?;
        return Ok(());
    }
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    if crate::lock_or_recover(&state.tempmail).count(uid) >= TEMPMAIL_MAX_PER_USER {
        let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
        bot.send_message(
            chat,
            tf(
                lang,
                "tool.tempmail_limit_user",
                &[&TEMPMAIL_MAX_PER_USER.to_string()],
            ),
        )
        .reply_markup(tempmail_list_kb(lang, &boxes))
        .await?;
        return Ok(());
    }
    let status = bot
        .send_message(chat, t(lang, "tool.tempmail_restoring"))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state.tiiezhu.restore_tempmail(&address, &cancel).await {
            Ok(restored) => {
                tempmail_log_ok("restore", &restored.address);
                let add_result = {
                    let mut store = crate::lock_or_recover(&state.tempmail);
                    store_restored_tempmail(&mut store, uid, restored)
                };
                match add_result {
                    Ok(mb) => {
                        let text = format_tempmail_restored(lang, &mb);
                        edit_tempmail_status(
                            &bot,
                            chat,
                            status.id,
                            text,
                            Some(tempmail_card_kb(lang, &mb.id)),
                        )
                        .await;
                    }
                    Err(_) => {
                        let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
                        edit_tempmail_status(
                            &bot,
                            chat,
                            status.id,
                            tf(
                                lang,
                                "tool.tempmail_limit_user",
                                &[&TEMPMAIL_MAX_PER_USER.to_string()],
                            ),
                            Some(tempmail_list_kb(lang, &boxes)),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                tempmail_log_err("restore", &address, &e);
                let msg = tempmail_restore_error_text(&e, lang)
                    .unwrap_or_else(|| crate::errsafe::safe_err(&e));
                let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
                edit_tempmail_status(
                    &bot,
                    chat,
                    status.id,
                    format!("❌ {msg}"),
                    Some(tempmail_list_kb(lang, &boxes)),
                )
                .await;
            }
        }
    });
    Ok(())
}

/// Ambil inbox satu mailbox (dipakai `/tempmail inbox` + tombol `tm:i:<id>`).
/// Token diambil dari store — tidak pernah dari input user/chat.
pub(crate) async fn fetch_tempmail_inbox(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    mailbox: TempMailbox,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(
            chat,
            tf(lang, "tool.tempmail_inbox_fetching", &[&mailbox.address]),
        )
        .await?;
    let mb = mailbox.clone();
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state
            .tiiezhu
            .get_tempmail_inbox(&mb.address, &mb.token, &cancel)
            .await
        {
            Ok(inbox) => {
                tempmail_log_ok("inbox", &mb.address);
                let text = format_tempmail_inbox(lang, &inbox);
                edit_tempmail_status(
                    &bot,
                    chat,
                    status.id,
                    text,
                    Some(tempmail_inbox_kb(lang, &mb.id)),
                )
                .await;
            }
            Err(e) => {
                tempmail_log_err("inbox", &mb.address, &e);
                // 404 = mailbox sudah tidak ada di server → buang dari store.
                if let Some(ce) = e.downcast_ref::<tiiezhu::TiiezhuClientError>() {
                    if ce.status == 404 {
                        crate::lock_or_recover(&state.tempmail).remove(uid, &mb.id);
                    }
                }
                let msg =
                    tempmail_error_text(&e, lang).unwrap_or_else(|| crate::errsafe::safe_err(&e));
                let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
                edit_tempmail_status(
                    &bot,
                    chat,
                    status.id,
                    format!("❌ {msg}"),
                    Some(tempmail_list_kb(lang, &boxes)),
                )
                .await;
            }
        }
    });
    Ok(())
}

/// Tombol `tm:i:<id>` — cek inbox mailbox milik user sendiri.
pub(crate) async fn handle_tempmail_inbox_callback(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    id: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let Some(mb) = crate::lock_or_recover(&state.tempmail).get(uid, id) else {
        bot.send_message(chat, t(lang, "tool.tempmail_not_found"))
            .await?;
        return Ok(());
    };
    fetch_tempmail_inbox(bot, chat, uid, mb, state, lang).await
}

/// Tombol `tm:d:<id>` — minta konfirmasi hapus mailbox.
pub(crate) async fn handle_tempmail_delete_prompt(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    id: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let Some(mb) = crate::lock_or_recover(&state.tempmail).get(uid, id) else {
        bot.send_message(chat, t(lang, "tool.tempmail_not_found"))
            .await?;
        return Ok(());
    };
    bot.send_message(
        chat,
        tf(lang, "tool.tempmail_delete_confirm", &[&mb.address]),
    )
    .reply_markup(tempmail_delete_confirm_kb(lang, &mb.id))
    .await?;
    Ok(())
}

/// Tombol `tm:dc:<id>` — hapus mailbox setelah konfirmasi.
pub(crate) async fn handle_tempmail_delete_confirm(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    id: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let Some(mb) = crate::lock_or_recover(&state.tempmail).get(uid, id) else {
        bot.send_message(chat, t(lang, "tool.tempmail_not_found"))
            .await?;
        return Ok(());
    };
    if !crate::check_quota_only(&bot, chat, uid, &state, lang).await {
        return Ok(());
    }
    let status = bot
        .send_message(chat, tf(lang, "tool.tempmail_deleting", &[&mb.address]))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match state
            .tiiezhu
            .delete_tempmail(&mb.address, &mb.token, &cancel)
            .await
        {
            Ok(_) => {
                tempmail_log_ok("delete", &mb.address);
                crate::lock_or_recover(&state.tempmail).remove(uid, &mb.id);
                let boxes = crate::lock_or_recover(&state.tempmail).list(uid);
                edit_tempmail_status(
                    &bot,
                    chat,
                    status.id,
                    tf(lang, "tool.tempmail_deleted", &[&mb.address]),
                    Some(tempmail_list_kb(lang, &boxes)),
                )
                .await;
            }
            Err(e) => {
                tempmail_log_err("delete", &mb.address, &e);
                // 404 = mailbox sudah tidak ada di server → buang dari
                // store juga, lalu beri tahu user dengan pesan yang sama.
                if let Some(ce) = e.downcast_ref::<tiiezhu::TiiezhuClientError>() {
                    if ce.status == 404 {
                        crate::lock_or_recover(&state.tempmail).remove(uid, &mb.id);
                    }
                }
                let msg =
                    tempmail_error_text(&e, lang).unwrap_or_else(|| crate::errsafe::safe_err(&e));
                edit_tempmail_status(&bot, chat, status.id, format!("❌ {msg}"), None).await;
            }
        }
    });
    Ok(())
}

/// ---------- /saluran (v42, no. 85) ----------
/// Satu tujuan per user (channel/grup yang ia kelola). Tujuan hanya
/// disimpan setelah bot terverifikasi sebagai admin di sana
/// (`getChatMember`) — hasil user A tidak pernah terkirim ke tujuan user B.
/// Parse target manual: `@username` (5–32 karakter, huruf/angka/`_`) atau
/// ID chat negatif. `None` bila format tidak valid.
pub(crate) fn parse_saluran_target(arg: &str) -> Option<Recipient> {
    let arg = arg.trim();
    if let Some(name) = arg.strip_prefix('@') {
        let valid = (5..=32).contains(&name.len())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
        if !valid {
            return None;
        }
        return Some(Recipient::ChannelUsername(format!("@{name}")));
    }
    if let Ok(id) = arg.parse::<i64>() {
        if id < 0 {
            return Some(Recipient::Id(ChatId(id)));
        }
    }
    None
}

/// Label tampilan sebuah chat (dari `getChat`): judul grup/channel,
/// @username publik, atau ID.
fn saluran_chat_label(chat: &ChatFullInfo) -> String {
    if let ChatFullInfoKind::Public(pub_chat) = &chat.kind {
        if let Some(title) = pub_chat.title.as_deref().filter(|s| !s.trim().is_empty()) {
            return truncate(title.trim(), 100);
        }
        let username = match &pub_chat.kind {
            ChatFullInfoPublicKind::Channel(c) => c.username.as_deref(),
            ChatFullInfoPublicKind::Supergroup(s) => s.username.as_deref(),
            ChatFullInfoPublicKind::Group(_) => None,
        };
        if let Some(u) = username.filter(|s| !s.is_empty()) {
            return format!("@{u}");
        }
    }
    format!("ID {}", chat.id.0)
}

/// Teks status /saluran user (dipakai panel + tombol kembali).
fn saluran_status_text(state: &Arc<AppState>, uid: u64, lang: Lang) -> String {
    match crate::lock_or_recover(&state.channel).get(uid) {
        None => t(lang, "saluran.status_none").to_string(),
        Some(d) => tf(
            lang,
            "saluran.status",
            &[
                &d.label,
                &d.chat_id.to_string(),
                t(
                    lang,
                    if d.enabled {
                        "saluran.status_on"
                    } else {
                        "saluran.status_off"
                    },
                ),
            ],
        ),
    }
}

/// Keyboard panel /saluran: atur tujuan, toggle, hapus.
pub(crate) fn saluran_kb(lang: Lang, dest: Option<&ChannelDest>) -> InlineKeyboardMarkup {
    let mut rows = vec![vec![InlineKeyboardButton::callback(
        t(lang, "saluran.btn_setup"),
        "sal:setup",
    )]];
    if let Some(d) = dest {
        rows.push(vec![
            InlineKeyboardButton::callback(
                t(
                    lang,
                    if d.enabled {
                        "saluran.btn_toggle_off"
                    } else {
                        "saluran.btn_toggle_on"
                    },
                ),
                "sal:toggle",
            ),
            InlineKeyboardButton::callback(t(lang, "saluran.btn_delete"), "sal:del"),
        ]);
    }
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.home"),
        "menu:p1",
    )]);
    InlineKeyboardMarkup::new(rows)
}

/// Keyboard konfirmasi hapus tujuan.
fn saluran_delete_confirm_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(t(lang, "saluran.btn_confirm_delete"), "sal:delc"),
        InlineKeyboardButton::callback(t(lang, "saluran.btn_cancel"), "sal:back"),
    ]])
}

/// Tampilkan status /saluran + tombol (dipakai `/saluran` tanpa argumen).
pub(crate) async fn show_saluran_status(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let dest = crate::lock_or_recover(&state.channel).get(uid);
    bot.send_message(chat, saluran_status_text(&state, uid, lang))
        .reply_markup(saluran_kb(lang, dest.as_ref()))
        .await?;
    Ok(())
}

/// Verifikasi bot admin di tujuan lalu simpan sebagai tujuan user.
/// Urutan cek: tujuan ada (`getChat`) → bot anggota+admin (`getChatMember`).
/// Pesan kegagalan sudah dikirim di sini; pemanggil tidak perlu membalas lagi.
async fn save_channel_dest(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    dest: Recipient,
    state: &Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let Some(bot_id) = state.bot_id else {
        bot.send_message(chat, t(lang, "saluran.verify_failed"))
            .await?;
        return Ok(());
    };
    let Ok(target) = bot.get_chat(dest.clone()).await else {
        bot.send_message(chat, t(lang, "saluran.not_found")).await?;
        return Ok(());
    };
    let label = saluran_chat_label(&target);
    let chat_id = target.id.0;
    if chat_id >= 0 {
        // DM pengguna, bukan channel/grup — bukan tujuan yang valid.
        bot.send_message(chat, t(lang, "saluran.invalid_target"))
            .await?;
        return Ok(());
    }
    // getChat lolos tapi getChatMember gagal = bot belum ada di tujuan itu
    // (bukan admin) — pesannya sama dengan bukan admin.
    let is_admin = match bot.get_chat_member(dest.clone(), UserId(bot_id)).await {
        Ok(m) => matches!(
            m.kind,
            ChatMemberKind::Owner(_) | ChatMemberKind::Administrator(_)
        ),
        Err(_) => false,
    };
    if !is_admin {
        bot.send_message(chat, tf(lang, "saluran.not_admin", &[&label]))
            .await?;
        return Ok(());
    }
    // v70 audit: user juga wajib Owner/Administrator di tujuan — bot admin
    // di channel orang lain tidak boleh dijadikan corong spam.
    let user_is_admin = match bot.get_chat_member(dest, UserId(uid)).await {
        Ok(m) => matches!(
            m.kind,
            ChatMemberKind::Owner(_) | ChatMemberKind::Administrator(_)
        ),
        Err(_) => false,
    };
    if !user_is_admin {
        bot.send_message(chat, tf(lang, "saluran.not_admin", &[&label]))
            .await?;
        return Ok(());
    }
    crate::lock_or_recover(&state.channel).set(
        uid,
        ChannelDest {
            chat_id,
            label: label.clone(),
            enabled: true,
        },
    );
    let dest = crate::lock_or_recover(&state.channel).get(uid);
    bot.send_message(chat, tf(lang, "saluran.saved", &[&label]))
        .reply_markup(saluran_kb(lang, dest.as_ref()))
        .await?;
    Ok(())
}

/// Perintah `/saluran` (v42, no. 85): status | atur | on/off | hapus |
/// `@username` / ID langsung.
pub(crate) async fn handle_saluran(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    args: &[&str],
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    match args.first().copied() {
        None => show_saluran_status(bot, chat, uid, state, lang).await,
        Some("atur") => {
            state.set_awaiting(uid, crate::AwaitMode::SaluranForward);
            bot.send_message(chat, t(lang, "saluran.prompt"))
                .reply_markup(page_back_kb(3, lang))
                .await?;
            Ok(())
        }
        Some("on" | "off") => {
            let on = args[0] == "on";
            // JANGAN panggil set_enabled di scrutinee `match`: temporary
            // MutexGuard hidup selama match dan melewati `.await` di bawah
            // (future jadi tidak `Send`). Ikat dulu, guard lepas, baru kirim.
            let toggled = {
                let mut store = crate::lock_or_recover(&state.channel);
                store.set_enabled(uid, on)
            };
            match toggled {
                Some(d) => {
                    bot.send_message(
                        chat,
                        tf(
                            lang,
                            if on {
                                "saluran.toggled_on"
                            } else {
                                "saluran.toggled_off"
                            },
                            &[&d.label],
                        ),
                    )
                    .await?;
                    Ok(())
                }
                None => {
                    bot.send_message(chat, t(lang, "saluran.no_dest")).await?;
                    Ok(())
                }
            }
        }
        Some("hapus") => {
            let Some(d) = crate::lock_or_recover(&state.channel).get(uid) else {
                bot.send_message(chat, t(lang, "saluran.no_dest")).await?;
                return Ok(());
            };
            bot.send_message(chat, tf(lang, "saluran.delete_confirm", &[&d.label]))
                .reply_markup(saluran_delete_confirm_kb(lang))
                .await?;
            Ok(())
        }
        Some(arg) => match parse_saluran_target(arg) {
            Some(dest) => save_channel_dest(&bot, chat, uid, dest, &state, lang).await,
            None => {
                bot.send_message(chat, t(lang, "saluran.usage"))
                    .reply_markup(saluran_kb(lang, None))
                    .await?;
                Ok(())
            }
        },
    }
}

/// Alur atur tujuan lewat forward/ketik manual (v42, no. 85). Dipanggil dari
/// `on_message` SEBELUM guard SSRF/media, karena pesan forward berisi konten
/// channel dan harus ditangani apa adanya. Mode sudah `SaluranForward` saat
/// dipanggil; mode diambil (consume) hanya bila input valid atau chat-nya
/// grup — input teks yang tidak valid membiarkan mode tetap aktif + prompt
/// diulang, supaya user bisa mencoba lagi tanpa `/saluran atur` ulang.
pub(crate) async fn handle_saluran_forward(
    bot: &Bot,
    msg: &Message,
    uid: u64,
    state: &Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let chat = msg.chat.id;
    if !msg.chat.is_private() {
        state.clear_awaiting(uid);
        bot.send_message(chat, t(lang, "group.private_only"))
            .await?;
        return Ok(());
    }
    if let Some(fchat) = msg.forward_from_chat() {
        state.clear_awaiting(uid);
        return save_channel_dest(bot, chat, uid, Recipient::Id(fchat.id), state, lang).await;
    }
    let text = msg
        .text()
        .or_else(|| msg.caption())
        .map(str::trim)
        .unwrap_or("");
    match parse_saluran_target(text) {
        Some(dest) => {
            state.clear_awaiting(uid);
            save_channel_dest(bot, chat, uid, dest, state, lang).await
        }
        None => {
            bot.send_message(chat, t(lang, "saluran.prompt"))
                .reply_markup(page_back_kb(3, lang))
                .await?;
            Ok(())
        }
    }
}

/// Tombol `sal:*` — setup/toggle/hapus tujuan (v42, no. 85).
/// `msg_id` = pesan panel /saluran (diedit in-place).
pub(crate) async fn handle_saluran_callback(
    bot: Bot,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    rest: &str,
    state: Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    match rest {
        "setup" => {
            state.set_awaiting(uid, crate::AwaitMode::SaluranForward);
            bot.send_message(chat, t(lang, "saluran.prompt"))
                .reply_markup(page_back_kb(3, lang))
                .await?;
        }
        "toggle" => {
            let toggled = {
                let mut store = crate::lock_or_recover(&state.channel);
                match store.get(uid) {
                    Some(d) => {
                        let now_on = !d.enabled;
                        let label = d.label.clone();
                        store.set_enabled(uid, now_on);
                        Some((label, now_on))
                    }
                    None => None,
                }
            };
            match toggled {
                Some((label, now_on)) => {
                    let dest = crate::lock_or_recover(&state.channel).get(uid);
                    let _ = bot
                        .edit_message_text(
                            chat,
                            msg_id,
                            tf(
                                lang,
                                if now_on {
                                    "saluran.toggled_on"
                                } else {
                                    "saluran.toggled_off"
                                },
                                &[&label],
                            ),
                        )
                        .reply_markup(saluran_kb(lang, dest.as_ref()))
                        .await;
                }
                None => {
                    let _ = bot.send_message(chat, t(lang, "saluran.no_dest")).await;
                }
            }
        }
        "del" => {
            let Some(d) = crate::lock_or_recover(&state.channel).get(uid) else {
                let _ = bot.send_message(chat, t(lang, "saluran.no_dest")).await;
                return Ok(());
            };
            let _ = bot
                .edit_message_text(
                    chat,
                    msg_id,
                    tf(lang, "saluran.delete_confirm", &[&d.label]),
                )
                .reply_markup(saluran_delete_confirm_kb(lang))
                .await;
        }
        "delc" => {
            let removed = crate::lock_or_recover(&state.channel).remove(uid);
            match removed {
                Some(_) => {
                    let _ = bot
                        .edit_message_text(chat, msg_id, t(lang, "saluran.deleted"))
                        .reply_markup(saluran_kb(lang, None))
                        .await;
                }
                None => {
                    let _ = bot.send_message(chat, t(lang, "saluran.no_dest")).await;
                }
            }
        }
        "back" => {
            let dest = crate::lock_or_recover(&state.channel).get(uid);
            let _ = bot
                .edit_message_text(chat, msg_id, saluran_status_text(&state, uid, lang))
                .reply_markup(saluran_kb(lang, dest.as_ref()))
                .await;
        }
        _ => {
            let _ = bot
                .send_message(chat, t(lang, "common.unknown_button"))
                .await;
        }
    }
    Ok(())
}

// ============================================================================
// v45: Handler fitur API v1.31 (removebg/hd URL, cekaislop, google, obflua,
// timpateks, welcome, audiosticker)
// ============================================================================

/// Hilangkan penyebutan nama vendor pihak ketiga dari pesan error publik.
pub(crate) fn scrub_v131_vendor_words(raw: &str) -> String {
    let mut s = raw.to_string();
    for pat in [
        "Provider Jere",
        "provider Jere",
        "Jere:",
        "Jere ",
        "jere ",
        "jerexd.my.id",
        "jerexd",
        "PicsArt",
        "picsart",
        "SniffSlop",
        "sniffslop",
        "WeAreDevs",
        "wearedevs",
    ] {
        if s.contains(pat) {
            s = s.replace(pat, "Layanan");
        }
    }
    s.trim().to_string()
}

/// Pemeta error ramah user untuk endpoint v1.31 tanpa membocorkan nama vendor.
pub(crate) fn map_v131_err(lang: Lang, err: &anyhow::Error) -> String {
    if let Some(oe) = err.downcast_ref::<omniget::OmnigetError>() {
        return match oe {
            omniget::OmnigetError::Cancelled => t(lang, "v45.err_cancelled").to_string(),
            omniget::OmnigetError::Timeout => t(lang, "v45.err_timeout").to_string(),
        };
    }
    if let Some(api_err) = err.downcast_ref::<tiiezhu::TiiezhuClientError>() {
        return match api_err.status {
            400 => scrub_v131_vendor_words(&crate::errsafe::safe_err(&api_err.message)),
            404 => t(lang, "v45.err_not_found").to_string(),
            429 => t(lang, "v45.err_rate_limited").to_string(),
            503 if api_err.code.as_deref() == Some("provider_not_configured") => {
                t(lang, "v45.err_not_configured").to_string()
            }
            500..=599 => t(lang, "v45.err_upstream").to_string(),
            _ => scrub_v131_vendor_words(&crate::errsafe::safe_err(&api_err.message)),
        };
    }
    let raw_safe = crate::errsafe::safe_err(err);
    if raw_safe.contains("TIIEZHU_API_KEY") || raw_safe.contains("TIIEZHU_API_URL") {
        return t(lang, "v45.err_not_configured").to_string();
    }
    scrub_v131_vendor_words(&raw_safe)
}

async fn resolve_v131_image_bytes(
    tiiezhu: &tiiezhu::TiiezhuApiClient,
    output: V131ImageOutput,
    max_bytes: u64,
    cancel: &CancellationToken,
) -> anyhow::Result<(Vec<u8>, String)> {
    match output {
        V131ImageOutput::DataUri { bytes, ext } => {
            if bytes.len() as u64 > max_bytes {
                anyhow::bail!("Ukuran gambar hasil melebihi batas pengiriman Telegram.");
            }
            Ok((bytes, ext))
        }
        V131ImageOutput::Url { url, .. } => {
            let img = tiiezhu
                .download_image_bytes(&url, max_bytes, cancel)
                .await?;
            Ok((img.bytes, img.ext))
        }
    }
}

async fn upload_tg_photo_for_url(
    ctx: &crate::JobCtx,
    file_id: FileId,
    file_size: Option<u64>,
    ext: &str,
    lang: Lang,
    cancel: &CancellationToken,
) -> anyhow::Result<String> {
    let max_in = ctx
        .state
        .config
        .max_file_bytes()
        .min(TELEGRAM_GETFILE_MAX_BYTES);
    let Some(bytes) = download_tg_bytes(ctx, file_id, file_size, max_in, lang).await else {
        anyhow::bail!("{}", t(lang, "v45.err_tg_photo"));
    };
    let upload_ext = match ext.to_ascii_lowercase().as_str() {
        "png" => "png",
        "webp" => "webp",
        _ => "jpg",
    };
    let uploaded = ctx
        .state
        .tiiezhu
        .upload_file_to_clooud(
            &bytes,
            &format!("img_{}.{upload_ext}", ctx.job_id),
            upload_ext,
            cancel,
        )
        .await?;
    Ok(uploaded.url)
}

/// `/removebg <url>` & `/hd <url>` (v45) — proses URL gambar publik lewat API
/// `GET /v1/tools/removebg` atau `GET /v1/tools/hd-photo`.
pub(crate) async fn start_v131_image_url_tool(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    is_hd: bool,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let clean_url = match tiiezhu_v14::validate_v131_image_url(raw_url) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "v45.err_invalid_image_url",
                    &[&crate::errsafe::safe_err(&e)],
                ),
            )
            .reply_markup(page_back_kb(2, lang))
            .await?;
            return Ok(());
        }
    };
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let job_label = if is_hd {
        t(lang, "menu.btn.hd")
    } else {
        t(lang, "menu.btn.removebg")
    };
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, clean_url.clone(), job_label, state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        let proc_key = if is_hd {
            "v45.hd_url_processing"
        } else {
            "v45.removebg_url_processing"
        };
        ctx.stage(None, job_label);
        ctx.edit(&tf(lang, proc_key, &[&id.to_string()])).await;

        let api_res = if is_hd {
            ctx.state
                .tiiezhu
                .upscale_photo_v131(&clean_url, &cancel)
                .await
        } else {
            ctx.state
                .tiiezhu
                .remove_bg_url_v131(&clean_url, &cancel)
                .await
        };
        let out = match api_res {
            Ok(o) => o,
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
                return;
            }
        };
        let dims_note = match &out {
            V131ImageOutput::Url {
                width: Some(w),
                height: Some(h),
                ..
            } => format!(" ({w}×{h})"),
            _ => String::new(),
        };
        match resolve_v131_image_bytes(&ctx.state.tiiezhu, out, cfg.max_file_bytes(), &cancel).await
        {
            Ok((bytes, ext)) => {
                let sz = fmt_bytes(bytes.len() as u64);
                let prefix = if is_hd { "hd2x" } else { "removebg" };
                let fname = format!("{prefix}_{id}.{ext}");
                let cap_key = if is_hd {
                    "v45.hd_url_caption"
                } else {
                    "v45.removebg_url_caption"
                };
                let caption = truncate(&tf(lang, cap_key, &[&dims_note, &sz]), 1020);
                match ctx
                    .bot
                    .send_document(ctx.chat, InputFile::memory(bytes).file_name(fname))
                    .caption(caption)
                    .await
                {
                    Ok(_) => {
                        ctx.edit_with_kb(
                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.img_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

pub(crate) fn format_cekaislop_card(lang: Lang, res: &CekAiSlopResult) -> String {
    let mut lines = vec![t(lang, "v45.cekaislop_header").to_string()];
    lines.push(format!("🔗 {}", res.url));
    if let Some(ref title) = res.title {
        lines.push(tf(lang, "v45.cekaislop_title", &[&truncate(title, 180)]));
    }
    if let Some(ref score) = res.score_text {
        lines.push(tf(lang, "v45.cekaislop_score", &[score]));
    }
    if let Some(ref verdict) = res.verdict {
        lines.push(tf(
            lang,
            "v45.cekaislop_verdict",
            &[&truncate(verdict, 400)],
        ));
    }
    for detail in &res.details {
        lines.push(format!("• {}", truncate(detail, 200)));
    }
    truncate(&lines.join("\n"), TELEGRAM_MAX_TEXT_CHARS)
}

/// `/cekaislop <url>` (v45) — `GET /v1/tools/cek-aislop?url=`.
pub(crate) async fn start_cekaislop(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let clean_url = match tiiezhu_v14::validate_v131_http_url(raw_url, "url") {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(lang, "common.invalid_url", &[&crate::errsafe::safe_err(&e)]),
            )
            .reply_markup(page_back_kb(2, lang))
            .await?;
            return Ok(());
        }
    };
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        clean_url.clone(),
        t(lang, "menu.btn.cekaislop"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.stage(None, t(lang, "menu.btn.cekaislop"));
        ctx.edit(&tf(lang, "v45.cekaislop_processing", &[&id.to_string()]))
            .await;
        match ctx
            .state
            .tiiezhu
            .check_aislop_v131(&clean_url, &cancel)
            .await
        {
            Ok(res) => {
                ctx.edit_with_kb(&format_cekaislop_card(lang, &res), page_back_kb(2, lang))
                    .await;
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

pub(crate) fn format_google_search_card(
    lang: Lang,
    query: &str,
    res: &GoogleSearchResult,
) -> String {
    let mut out = vec![tf(lang, "v45.google_header", &[&truncate(query, 120)])];
    if let Some(ref summary) = res.summary {
        out.push(String::new());
        out.push(tf(lang, "v45.google_summary", &[&truncate(summary, 1200)]));
    }
    if !res.items.is_empty() {
        out.push(String::new());
        for (i, it) in res.items.iter().enumerate() {
            let mut block = format!("{}. {}\n{}", i + 1, truncate(&it.title, 120), it.url);
            if let Some(ref snip) = it.snippet {
                block.push('\n');
                block.push_str(&truncate(snip, 200));
            }
            out.push(block);
        }
    }
    truncate(&out.join("\n"), TELEGRAM_MAX_TEXT_CHARS)
}

/// `/google <kata kunci>` (v45) — `GET /v1/tools/google-search?q=`.
pub(crate) async fn start_google_search(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_query: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let query = match tiiezhu_v14::validate_v131_text(raw_query, "q", 200) {
        Ok(q) => q,
        Err(_) => {
            bot.send_message(chat, t(lang, "prompt.google"))
                .reply_markup(page_back_kb(2, lang))
                .await?;
            return Ok(());
        }
    };
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        query.clone(),
        t(lang, "menu.btn.google"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.stage(None, t(lang, "menu.btn.google"));
        ctx.edit(&tf(lang, "v45.google_processing", &[&id.to_string()]))
            .await;
        match ctx.state.tiiezhu.google_search_v131(&query, &cancel).await {
            Ok(res) => {
                ctx.edit_with_kb(
                    &format_google_search_card(lang, &query, &res),
                    page_back_kb(2, lang),
                )
                .await;
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

/// `/obflua <url-.lua>` (v45) — `GET /v1/tools/obfuscate-lua?url=`.
pub(crate) async fn start_obflua(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_url: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let clean_url = match tiiezhu_v14::validate_lua_file_url(raw_url) {
        Ok(u) => u,
        Err(_) => {
            bot.send_message(chat, t(lang, "v45.obflua_usage"))
                .reply_markup(page_back_kb(2, lang))
                .await?;
            return Ok(());
        }
    };
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        clean_url.clone(),
        t(lang, "menu.btn.obflua"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.stage(None, t(lang, "menu.btn.obflua"));
        ctx.edit(&tf(lang, "v45.obflua_processing", &[&id.to_string()]))
            .await;
        match ctx
            .state
            .tiiezhu
            .obfuscate_lua_v131(&clean_url, &cancel)
            .await
        {
            Ok(ObfuscateLuaOutput::Code(code)) => {
                let bytes = code.into_bytes();
                let sz = fmt_bytes(bytes.len() as u64);
                let fname = format!("obfuscated_{id}.lua");
                let caption = truncate(&tf(lang, "v45.obflua_caption", &[&sz]), 1020);
                match ctx
                    .bot
                    .send_document(ctx.chat, InputFile::memory(bytes).file_name(fname))
                    .caption(caption)
                    .await
                {
                    Ok(_) => {
                        ctx.edit_with_kb(
                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.img_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                }
            }
            Ok(ObfuscateLuaOutput::Url(out_url)) => {
                let dir = unique_temp_dir(&cfg.download_dir, "obflua", id);
                let dl = ctx
                    .state
                    .tiiezhu
                    .download_media_to_dir(
                        &out_url,
                        &dir,
                        &format!("obfuscated_{id}"),
                        "lua",
                        cfg.max_file_bytes(),
                        cfg.job_timeout_secs,
                        &cancel,
                    )
                    .await;
                match dl {
                    Ok((path, size, _)) => {
                        let sz = fmt_bytes(size);
                        let caption = truncate(&tf(lang, "v45.obflua_caption", &[&sz]), 1020);
                        match ctx
                            .bot
                            .send_document(ctx.chat, InputFile::file(&path))
                            .caption(caption)
                            .await
                        {
                            Ok(_) => {
                                ctx.edit_with_kb(
                                    &tf(lang, "job.done", &[&id.to_string(), &sz]),
                                    page_back_kb(2, lang),
                                )
                                .await;
                            }
                            Err(e) => {
                                ctx.edit_with_kb(
                                    &tf(
                                        lang,
                                        "tool.img_send_failed",
                                        &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                                    ),
                                    page_back_kb(2, lang),
                                )
                                .await;
                            }
                        }
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "job.failed",
                                &[&id.to_string(), &map_v131_err(lang, &e)],
                            ),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                }
                cleanup(None, &dir).await;
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

/// Parse argumen `/timpateks`:
/// - Bila `has_photo`: seluruh argumen adalah `teksAtas|teksBawah`.
/// - Bila tanpa foto: `<url-bg> <teksAtas|teksBawah>`.
pub(crate) fn parse_timpateks_args(
    raw: &str,
    has_photo: bool,
) -> anyhow::Result<(Option<String>, String)> {
    let trimmed = raw.trim();
    if has_photo {
        let text = tiiezhu_v14::validate_timpateks_text(trimmed)?;
        return Ok((None, text));
    }
    let Some((first, rest)) = trimmed.split_once(char::is_whitespace) else {
        anyhow::bail!("Format: /timpateks <url-gambar> <teksAtas|teksBawah>");
    };
    let bg = tiiezhu_v14::validate_v131_http_url(first, "bg")?;
    let text = tiiezhu_v14::validate_timpateks_text(rest.trim())?;
    Ok((Some(bg), text))
}

/// `/timpateks` (v45) — `GET /v1/maker/timpateks?bg=&text=`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_timpateks(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    bg_url: Option<String>,
    photo: Option<(FileId, Option<u64>, String)>,
    text: String,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        truncate(&text, 60),
        t(lang, "menu.btn.timpateks"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.stage(None, t(lang, "menu.btn.timpateks"));
        ctx.edit(&tf(lang, "v45.timpateks_processing", &[&id.to_string()]))
            .await;

        let resolved_bg = match bg_url {
            Some(u) => u,
            None => match photo {
                Some((fid, fsz, ext)) => {
                    match upload_tg_photo_for_url(&ctx, fid, fsz, &ext, lang, &cancel).await {
                        Ok(u) => u,
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.failed",
                                    &[&id.to_string(), &map_v131_err(lang, &e)],
                                ),
                                page_back_kb(2, lang),
                            )
                            .await;
                            return;
                        }
                    }
                }
                None => {
                    ctx.edit_with_kb(t(lang, "v45.timpateks_usage"), page_back_kb(2, lang))
                        .await;
                    return;
                }
            },
        };
        let out = match ctx
            .state
            .tiiezhu
            .make_timpateks_v131(&resolved_bg, &text, &cancel)
            .await
        {
            Ok(o) => o,
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
                return;
            }
        };
        match resolve_v131_image_bytes(&ctx.state.tiiezhu, out, cfg.max_file_bytes(), &cancel).await
        {
            Ok((bytes, ext)) => {
                let sz = fmt_bytes(bytes.len() as u64);
                let fname = format!("timpateks_{id}.{ext}");
                let caption = truncate(&tf(lang, "v45.timpateks_caption", &[&sz]), 1020);
                let sent = if (bytes.len() as u64) <= TELEGRAM_PHOTO_MAX_BYTES {
                    ctx.bot
                        .send_photo(
                            ctx.chat,
                            InputFile::memory(bytes.clone()).file_name(fname.clone()),
                        )
                        .caption(caption.clone())
                        .await
                        .is_ok()
                } else {
                    false
                };
                let ok = if sent {
                    Ok(())
                } else {
                    ctx.bot
                        .send_document(ctx.chat, InputFile::memory(bytes).file_name(fname))
                        .caption(caption)
                        .await
                        .map(|_| ())
                };
                match ok {
                    Ok(()) => {
                        ctx.edit_with_kb(
                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.img_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

/// Parse argumen `/welcome`:
/// - Dengan foto reply/caption: `nama | nama grup`
/// - Tanpa foto: `nama | nama grup | url-avatar`
pub(crate) fn parse_welcome_args(
    raw: &str,
    has_photo: bool,
) -> anyhow::Result<(String, String, Option<String>)> {
    let parts: Vec<&str> = raw.split('|').map(str::trim).collect();
    if has_photo {
        if parts.len() < 2 {
            anyhow::bail!("Format (balas foto): /welcome <nama> | <nama grup>");
        }
        let username = tiiezhu_v14::validate_v131_text(parts[0], "username", 100)?;
        let groupname = tiiezhu_v14::validate_v131_text(parts[1], "groupname", 100)?;
        return Ok((username, groupname, None));
    }
    if parts.len() < 3 {
        anyhow::bail!("Format: /welcome <nama> | <nama grup> | <url-avatar>");
    }
    let username = tiiezhu_v14::validate_v131_text(parts[0], "username", 100)?;
    let groupname = tiiezhu_v14::validate_v131_text(parts[1], "groupname", 100)?;
    let avatar = tiiezhu_v14::validate_v131_http_url(parts[2], "avatar")?;
    Ok((username, groupname, Some(avatar)))
}

/// `/welcome` (v45) — `GET /v1/maker/welcome?username=&groupname=&avatar=`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_welcome(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    username: String,
    groupname: String,
    avatar_url: Option<String>,
    photo: Option<(FileId, Option<u64>, String)>,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        truncate(&format!("{username} | {groupname}"), 60),
        t(lang, "menu.btn.welcome"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.stage(None, t(lang, "menu.btn.welcome"));
        ctx.edit(&tf(lang, "v45.welcome_processing", &[&id.to_string()]))
            .await;

        let resolved_avatar = match avatar_url {
            Some(u) => u,
            None => match photo {
                Some((fid, fsz, ext)) => {
                    match upload_tg_photo_for_url(&ctx, fid, fsz, &ext, lang, &cancel).await {
                        Ok(u) => u,
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.failed",
                                    &[&id.to_string(), &map_v131_err(lang, &e)],
                                ),
                                page_back_kb(2, lang),
                            )
                            .await;
                            return;
                        }
                    }
                }
                None => {
                    ctx.edit_with_kb(t(lang, "v45.welcome_usage"), page_back_kb(2, lang))
                        .await;
                    return;
                }
            },
        };
        let out = match ctx
            .state
            .tiiezhu
            .make_welcome_v131(&username, &groupname, &resolved_avatar, &cancel)
            .await
        {
            Ok(o) => o,
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
                return;
            }
        };
        match resolve_v131_image_bytes(&ctx.state.tiiezhu, out, cfg.max_file_bytes(), &cancel).await
        {
            Ok((bytes, ext)) => {
                let sz = fmt_bytes(bytes.len() as u64);
                let fname = format!("welcome_{id}.{ext}");
                let caption = truncate(
                    &tf(lang, "v45.welcome_caption", &[&username, &groupname, &sz]),
                    1020,
                );
                let sent = if (bytes.len() as u64) <= TELEGRAM_PHOTO_MAX_BYTES {
                    ctx.bot
                        .send_photo(
                            ctx.chat,
                            InputFile::memory(bytes.clone()).file_name(fname.clone()),
                        )
                        .caption(caption.clone())
                        .await
                        .is_ok()
                } else {
                    false
                };
                let ok = if sent {
                    Ok(())
                } else {
                    ctx.bot
                        .send_document(ctx.chat, InputFile::memory(bytes).file_name(fname))
                        .caption(caption)
                        .await
                        .map(|_| ())
                };
                match ok {
                    Ok(()) => {
                        ctx.edit_with_kb(
                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "tool.img_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e)],
                            ),
                            page_back_kb(2, lang),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

/// Parse argumen `/audiosticker`:
/// - `url-gambar | url-audio [| pack | author]`
/// - atau spasi: `<url-gambar> <url-audio> [pack] [author]`
pub(crate) fn parse_audiosticker_args(
    raw: &str,
) -> anyhow::Result<(String, String, String, String)> {
    let trimmed = raw.trim();
    let (m_raw, a_raw, p_raw, au_raw) = if trimmed.contains('|') {
        let parts: Vec<&str> = trimmed.split('|').map(str::trim).collect();
        if parts.len() < 2 {
            anyhow::bail!("Format: /audiosticker <url-gambar> | <url-audio> [| <pack> | <author>]");
        }
        (
            parts[0],
            parts[1],
            parts
                .get(2)
                .copied()
                .filter(|s| !s.is_empty())
                .unwrap_or("Free Tools"),
            parts
                .get(3)
                .copied()
                .filter(|s| !s.is_empty())
                .unwrap_or("Free Tools"),
        )
    } else {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 2 {
            anyhow::bail!("Format: /audiosticker <url-gambar> <url-audio> [pack] [author]");
        }
        (
            parts[0],
            parts[1],
            parts.get(2).copied().unwrap_or("Free Tools"),
            parts.get(3).copied().unwrap_or("Free Tools"),
        )
    };
    let media = tiiezhu_v14::validate_v131_http_url(m_raw, "media")?;
    let audio = tiiezhu_v14::validate_v131_http_url(a_raw, "audio")?;
    let pack = tiiezhu_v14::validate_v131_text(p_raw, "pack", 100)?;
    let author = tiiezhu_v14::validate_v131_text(au_raw, "author", 100)?;
    Ok((media, audio, pack, author))
}

/// `/audiosticker` (v45) — `GET /v1/maker/audiosticker?media=&audio=&pack=&author=`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_audiosticker(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    media_url: String,
    audio_url: String,
    pack: String,
    author: String,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    let Some((ctx, cancel, guard)) = begin_job(
        bot,
        chat,
        uid,
        truncate(&pack, 60),
        t(lang, "menu.btn.audiosticker"),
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
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), page_back_kb(2, lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.stage(None, t(lang, "menu.btn.audiosticker"));
        ctx.edit(&tf(lang, "v45.audiosticker_processing", &[&id.to_string()]))
            .await;

        let res: AudioStickerOutput = match ctx
            .state
            .tiiezhu
            .make_audiosticker_v131(&media_url, &audio_url, &pack, &author, &cancel)
            .await
        {
            Ok(o) => o,
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
                return;
            }
        };

        let mut sent_any = false;
        let mut total_bytes = 0u64;
        let dir = unique_temp_dir(&cfg.download_dir, "audiosticker", id);

        // 1) Stiker WebP (dari base64 atau URL).
        let webp_bytes = if let Some(b) = res.sticker_bytes {
            Some(b)
        } else if let Some(ref surl) = res.sticker_url {
            ctx.state
                .tiiezhu
                .download_image_bytes(surl, cfg.max_file_bytes(), &cancel)
                .await
                .ok()
                .map(|img| img.bytes)
        } else {
            None
        };
        if let Some(bytes) = webp_bytes {
            total_bytes = total_bytes.saturating_add(bytes.len() as u64);
            let fname = format!("audiosticker_{id}.webp");
            let sent_sticker = if !res.is_animated {
                ctx.bot
                    .send_sticker(
                        ctx.chat,
                        InputFile::memory(bytes.clone()).file_name(fname.clone()),
                    )
                    .await
                    .is_ok()
            } else {
                false
            };
            if sent_sticker
                || ctx
                    .bot
                    .send_document(ctx.chat, InputFile::memory(bytes).file_name(fname))
                    .await
                    .is_ok()
            {
                sent_any = true;
            }
        }

        // 2) Audio OGG (dari base64 atau URL).
        if let Some(bytes) = res.audio_bytes {
            total_bytes = total_bytes.saturating_add(bytes.len() as u64);
            let fname = format!("audiosticker_{id}.ogg");
            let sent_audio = ctx
                .bot
                .send_audio(
                    ctx.chat,
                    InputFile::memory(bytes.clone()).file_name(fname.clone()),
                )
                .await
                .is_ok();
            if sent_audio
                || ctx
                    .bot
                    .send_document(ctx.chat, InputFile::memory(bytes).file_name(fname))
                    .await
                    .is_ok()
            {
                sent_any = true;
            }
        } else if let Some(ref aurl) = res.audio_url {
            if let Ok((path, sz, _)) = ctx
                .state
                .tiiezhu
                .download_media_to_dir(
                    aurl,
                    &dir,
                    &format!("audiosticker_{id}"),
                    "ogg",
                    cfg.max_file_bytes(),
                    cfg.job_timeout_secs,
                    &cancel,
                )
                .await
            {
                total_bytes = total_bytes.saturating_add(sz);
                if ctx
                    .bot
                    .send_audio(ctx.chat, InputFile::file(&path))
                    .await
                    .is_ok()
                    || ctx
                        .bot
                        .send_document(ctx.chat, InputFile::file(&path))
                        .await
                        .is_ok()
                {
                    sent_any = true;
                }
            }
        }
        cleanup(None, &dir).await;

        if sent_any {
            let sz = fmt_bytes(total_bytes);
            let meta = match (
                res.pack.as_deref().unwrap_or(&pack),
                res.author.as_deref().unwrap_or(&author),
                res.seconds,
            ) {
                (p, a, Some(sec)) => format!("{p} • {a} • {sec}s"),
                (p, a, None) => format!("{p} • {a}"),
            };
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "v45.audiosticker_done",
                    &[&id.to_string(), &truncate(&meta, 120), &sz],
                ),
                page_back_kb(2, lang),
            )
            .await;
        } else {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "job.failed",
                    &[&id.to_string(), t(lang, "v45.err_upstream")],
                ),
                page_back_kb(2, lang),
            )
            .await;
        }
    });
    Ok(())
}

/// Parse argumen `/cekid <id-numerik>` (v47): ketat hanya 1 ID angka (5–19 digit,
/// boleh diawali satu `-` untuk grup/supergrup/channel; tolak `0`, `@username`,
/// tautan `t.me/...`, huruf, spasi/ID ganda, atau kosong).
pub(crate) fn parse_cekid_arg(raw: &str) -> Option<ChatId> {
    let s = raw.trim();
    let digits = s.strip_prefix('-').unwrap_or(s);
    if !(5..=19).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = s.parse::<i64>().ok()?;
    if id == 0 {
        return None;
    }
    Some(ChatId(id))
}

/// Format hasil `getChat` untuk `/cekid` (pengguna, grup, supergrup, channel).
/// Nama/judul dipotong 100 char agar aman di bawah batas 4096 Telegram; tautan
/// `https://t.me/<username>` hanya ditampilkan bila entitas punya username publik.
fn format_cekid_result(chat: &ChatFullInfo, lang: Lang) -> String {
    let mut lines = vec![t(lang, "cekid.header").to_string(), String::new()];
    let raw_username: Option<&str> = match &chat.kind {
        ChatFullInfoKind::Private(priv_chat) => {
            let name = [
                priv_chat
                    .first_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                priv_chat
                    .last_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
            lines.push(tf(lang, "cekid.kind_label", &[t(lang, "cekid.kind_user")]));
            if !name.is_empty() {
                lines.push(tf(lang, "cekid.name_label", &[&truncate(&name, 100)]));
            }
            priv_chat.username.as_deref()
        }
        ChatFullInfoKind::Public(pub_chat) => {
            let (k, uname) = match &pub_chat.kind {
                ChatFullInfoPublicKind::Group(_) => ("cekid.kind_group", None),
                ChatFullInfoPublicKind::Supergroup(s) => {
                    ("cekid.kind_supergroup", s.username.as_deref())
                }
                ChatFullInfoPublicKind::Channel(c) => ("cekid.kind_channel", c.username.as_deref()),
            };
            lines.push(tf(lang, "cekid.kind_label", &[t(lang, k)]));
            if let Some(title) = pub_chat
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                lines.push(tf(lang, "cekid.title_label", &[&truncate(title, 100)]));
            }
            uname
        }
    };
    if let Some(uname) = raw_username
        .map(str::trim)
        .map(|u| u.trim_start_matches('@'))
        .filter(|u| !u.is_empty() && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        let uname_safe = truncate(uname, 64);
        lines.push(tf(lang, "cekid.username_label", &[&uname_safe]));
        lines.push(tf(lang, "cekid.link_label", &[&uname_safe]));
    }
    lines.push(tf(lang, "cekid.id_label", &[&chat.id.0.to_string()]));
    lines.join("\n")
}

/// Format balasan akhir `/cekid` dari hasil `getChat` tanpa membocorkan error
/// mentah Telegram pada jalur gagal.
fn format_cekid_outcome<E>(res: Result<&ChatFullInfo, E>, lang: Lang) -> String {
    match res {
        Ok(info) => format_cekid_result(info, lang),
        Err(_) => t(lang, "cekid.not_found").to_string(),
    }
}

/// Logika inti bersama `/cekid` (v47/v48) untuk perintah `/cekid <id>` dan
/// jalur tombol `menu:cekid`: validasi ketat `parse_cekid_arg`, panggil lookup
/// `getChat`, lalu format hasil atau pesan gagal jujur tanpa error mentah.
async fn resolve_cekid_reply<F, Fut, E>(raw_arg: &str, lang: Lang, lookup: F) -> String
where
    F: FnOnce(ChatId) -> Fut,
    Fut: std::future::IntoFuture<Output = Result<ChatFullInfo, E>>,
{
    let Some(target_id) = parse_cekid_arg(raw_arg) else {
        return t(lang, "cekid.usage").to_string();
    };
    format_cekid_outcome(lookup(target_id).await.as_ref(), lang)
}

/// Jalankan lookup `/cekid <id-numerik>` (v47/v48): dipakai bersama oleh
/// perintah `/cekid` dan mode menunggu tombol `menu:cekid`. Publik (DM & grup),
/// tanpa kuota/key/penyimpanan data.
pub(crate) async fn run_cekid_lookup(
    bot: Bot,
    chat: ChatId,
    lang: Lang,
    raw_arg: &str,
) -> ResponseResult<()> {
    let reply = resolve_cekid_reply(raw_arg, lang, |id| bot.get_chat(id)).await;
    bot.send_message(chat, reply).await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolsCmd {
    Help,
    Uuid {
        count: Option<usize>,
    },
    Password {
        length: Option<usize>,
        symbols: Option<bool>,
    },
    Hash {
        text: String,
    },
    Encode {
        mode: &'static str,
        text: String,
    },
    Decode {
        mode: &'static str,
        text: String,
    },
    Timestamp {
        unix: Option<String>,
        iso: Option<String>,
    },
    Text {
        mode: &'static str,
        text: String,
    },
    Json {
        text: String,
    },
    Color {
        hex: String,
    },
}

impl ToolsCmd {
    fn label(&self) -> &'static str {
        match self {
            Self::Help => "help",
            Self::Uuid { .. } => "uuid",
            Self::Password { .. } => "password",
            Self::Hash { .. } => "hash",
            Self::Encode { .. } => "encode",
            Self::Decode { .. } => "decode",
            Self::Timestamp { .. } => "timestamp",
            Self::Text { .. } => "text",
            Self::Json { .. } => "json",
            Self::Color { .. } => "color",
        }
    }
}

fn split_first_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => Some((&trimmed[..idx], trimmed[idx..].trim_start())),
        None => Some((trimmed, "")),
    }
}

fn parse_password_symbols_flag(token: &str) -> Option<bool> {
    match token.to_ascii_lowercase().as_str() {
        "simbol" | "symbols" | "true" => Some(true),
        "nosimbol" | "nosymbols" | "false" => Some(false),
        _ => None,
    }
}

fn parse_codec_mode_arg(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "base64" => Some("base64"),
        "url" => Some("url"),
        "hex" => Some("hex"),
        _ => None,
    }
}

fn parse_text_mode_arg(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "slug" => Some("slug"),
        "upper" => Some("upper"),
        "lower" => Some("lower"),
        "title" => Some("title"),
        "snake" => Some("snake"),
        "camel" => Some("camel"),
        "kebab" => Some("kebab"),
        _ => None,
    }
}

pub(crate) fn parse_tools_args(raw: &str) -> Result<ToolsCmd, &'static str> {
    let Some((sub, rest)) = split_first_token(raw) else {
        return Ok(ToolsCmd::Help);
    };
    match sub.to_ascii_lowercase().as_str() {
        "help" => Ok(ToolsCmd::Help),
        "uuid" => {
            if rest.is_empty() {
                return Ok(ToolsCmd::Uuid { count: None });
            }
            let n = rest.parse::<usize>().map_err(|_| "tools.usage_uuid")?;
            if !(1..=20).contains(&n) {
                return Err("tools.usage_uuid");
            }
            Ok(ToolsCmd::Uuid { count: Some(n) })
        }
        "password" => {
            let toks: Vec<&str> = rest.split_whitespace().collect();
            match toks.as_slice() {
                [] => Ok(ToolsCmd::Password {
                    length: None,
                    symbols: None,
                }),
                [one] => {
                    if let Some(sym) = parse_password_symbols_flag(one) {
                        Ok(ToolsCmd::Password {
                            length: None,
                            symbols: Some(sym),
                        })
                    } else if let Ok(len) = one.parse::<usize>() {
                        if (8..=128).contains(&len) {
                            Ok(ToolsCmd::Password {
                                length: Some(len),
                                symbols: None,
                            })
                        } else {
                            Err("tools.usage_password")
                        }
                    } else {
                        Err("tools.usage_password")
                    }
                }
                [first, second] => {
                    let len = first.parse::<usize>().map_err(|_| "tools.usage_password")?;
                    if !(8..=128).contains(&len) {
                        return Err("tools.usage_password");
                    }
                    let sym = parse_password_symbols_flag(second).ok_or("tools.usage_password")?;
                    Ok(ToolsCmd::Password {
                        length: Some(len),
                        symbols: Some(sym),
                    })
                }
                _ => Err("tools.usage_password"),
            }
        }
        "hash" => {
            if rest.is_empty() {
                return Err("tools.usage_hash");
            }
            Ok(ToolsCmd::Hash {
                text: rest.to_string(),
            })
        }
        "encode" => {
            let (mode_raw, text) = split_first_token(rest).ok_or("tools.usage_encode")?;
            let mode = parse_codec_mode_arg(mode_raw).ok_or("tools.usage_encode")?;
            if text.is_empty() {
                return Err("tools.usage_encode");
            }
            Ok(ToolsCmd::Encode {
                mode,
                text: text.to_string(),
            })
        }
        "decode" => {
            let (mode_raw, text) = split_first_token(rest).ok_or("tools.usage_decode")?;
            let mode = parse_codec_mode_arg(mode_raw).ok_or("tools.usage_decode")?;
            if text.is_empty() {
                return Err("tools.usage_decode");
            }
            Ok(ToolsCmd::Decode {
                mode,
                text: text.to_string(),
            })
        }
        "timestamp" => {
            if rest.is_empty() {
                return Ok(ToolsCmd::Timestamp {
                    unix: None,
                    iso: None,
                });
            }
            if rest.parse::<i64>().is_ok() {
                Ok(ToolsCmd::Timestamp {
                    unix: Some(rest.to_string()),
                    iso: None,
                })
            } else {
                Ok(ToolsCmd::Timestamp {
                    unix: None,
                    iso: Some(rest.to_string()),
                })
            }
        }
        "text" => {
            let (mode_raw, text) = split_first_token(rest).ok_or("tools.usage_text")?;
            let mode = parse_text_mode_arg(mode_raw).ok_or("tools.usage_text")?;
            if text.is_empty() {
                return Err("tools.usage_text");
            }
            Ok(ToolsCmd::Text {
                mode,
                text: text.to_string(),
            })
        }
        "json" => {
            if rest.is_empty() {
                return Err("tools.usage_json");
            }
            Ok(ToolsCmd::Json {
                text: rest.to_string(),
            })
        }
        "color" => {
            if rest.is_empty() || rest.contains(char::is_whitespace) {
                return Err("tools.usage_color");
            }
            Ok(ToolsCmd::Color {
                hex: rest.to_string(),
            })
        }
        _ => Err("tools.unknown_sub"),
    }
}

pub(crate) fn truncate_tools_output(lang: Lang, text: &str) -> String {
    if text.chars().count() <= TELEGRAM_MAX_TEXT_CHARS {
        return text.to_string();
    }
    let note = t(lang, "tools.truncated_note");
    let budget = TELEGRAM_MAX_TEXT_CHARS.saturating_sub(note.chars().count());
    let head: String = text.chars().take(budget).collect();
    format!("{head}{note}")
}

pub(crate) fn format_tools_uuid(lang: Lang, res: &UtilUuidResponse) -> String {
    let mut lines = vec![tf(
        lang,
        "tools.uuid_header",
        &[&res.version.to_string(), &res.count.to_string()],
    )];
    lines.extend(res.uuids.iter().cloned());
    truncate_tools_output(lang, &lines.join("\n"))
}

fn strength_label(lang: Lang, strength: &str) -> &'static str {
    match strength {
        "very_strong" => t(lang, "tools.strength_very_strong"),
        "strong" => t(lang, "tools.strength_strong"),
        "fair" => t(lang, "tools.strength_fair"),
        _ => t(lang, "tools.strength_weak"),
    }
}

pub(crate) fn format_tools_password(lang: Lang, res: &UtilPasswordResponse) -> String {
    let sym = if res.symbols {
        t(lang, "tools.yes")
    } else {
        t(lang, "tools.no")
    };
    let text = tf(
        lang,
        "tools.password_result",
        &[
            &res.password,
            &res.length.to_string(),
            sym,
            &res.charset_size.to_string(),
            &format!("{:.2}", res.entropy_bits),
            strength_label(lang, &res.strength),
        ],
    );
    truncate_tools_output(lang, &text)
}

pub(crate) fn format_tools_hash(lang: Lang, res: &UtilHashResponse) -> String {
    let text = tf(
        lang,
        "tools.hash_result",
        &[&res.input_bytes.to_string(), &res.sha256, &res.sha512],
    );
    truncate_tools_output(lang, &text)
}

pub(crate) fn format_tools_codec(lang: Lang, is_decode: bool, res: &UtilCodecResponse) -> String {
    let key = if is_decode {
        "tools.decode_result"
    } else {
        "tools.encode_result"
    };
    let text = tf(
        lang,
        key,
        &[
            &res.mode,
            &res.input_bytes.to_string(),
            &res.output_bytes.to_string(),
            &res.result,
        ],
    );
    truncate_tools_output(lang, &text)
}

pub(crate) fn format_tools_timestamp(lang: Lang, res: &UtilTimestampResponse) -> String {
    let mut text = tf(
        lang,
        "tools.timestamp_result",
        &[
            &res.unix.to_string(),
            &res.unix_ms.to_string(),
            &res.iso_utc,
            &res.iso_wib,
            &res.wib_human,
            &res.source,
        ],
    );
    if let Some(ref unit) = res.unit_detected {
        text.push('\n');
        text.push_str(&tf(lang, "tools.timestamp_unit", &[unit]));
    }
    truncate_tools_output(lang, &text)
}

pub(crate) fn format_tools_text(lang: Lang, res: &UtilTextResponse) -> String {
    let text = tf(
        lang,
        "tools.text_result",
        &[
            &res.mode,
            &res.input_chars.to_string(),
            &res.output_chars.to_string(),
            &res.result,
        ],
    );
    truncate_tools_output(lang, &text)
}

pub(crate) fn format_tools_json(lang: Lang, res: &UtilJsonResponse) -> String {
    let text = tf(
        lang,
        "tools.json_result",
        &[&res.root_type, &res.pretty, &res.minified],
    );
    truncate_tools_output(lang, &text)
}

pub(crate) fn format_tools_color(lang: Lang, res: &UtilColorResponse) -> String {
    let aa = if res.contrast.wcag_aa_normal {
        "✅"
    } else {
        "❌"
    };
    let aaa = if res.contrast.wcag_aaa_normal {
        "✅"
    } else {
        "❌"
    };
    let rec_label = match res.contrast.recommended_label.as_str() {
        "white" => t(lang, "tools.color_white"),
        "black" => t(lang, "tools.color_black"),
        other => other,
    };
    let text = tf(
        lang,
        "tools.color_result",
        &[
            &res.hex,
            &res.rgb.css,
            &res.hsl.css,
            &format!("{:.4}", res.luminance),
            &format!("{:.2}", res.contrast.on_white),
            &format!("{:.2}", res.contrast.on_black),
            &res.contrast.recommended_text,
            rec_label,
            aa,
            aaa,
        ],
    );
    truncate_tools_output(lang, &text)
}

pub(crate) async fn start_tools(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw_arg: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cmd = match parse_tools_args(raw_arg) {
        Ok(ToolsCmd::Help) => {
            bot.send_message(chat, t(lang, "tools.help"))
                .reply_markup(page_back_kb(2, lang))
                .await?;
            return Ok(());
        }
        Ok(c) => c,
        Err(key) => {
            bot.send_message(chat, t(lang, key))
                .reply_markup(page_back_kb(2, lang))
                .await?;
            return Ok(());
        }
    };
    if !state.tiiezhu.is_configured() {
        bot.send_message(chat, t(lang, "v45.err_not_configured"))
            .reply_markup(page_back_kb(2, lang))
            .await?;
        return Ok(());
    }
    // Never include user input (text/hash/json/password) in the job label or logs.
    let job_label = format!("tools {}", cmd.label());
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, job_label, t(lang, "menu.btn.tools"), state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let id = ctx.job_id;
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(
                    &tf(lang, "job.cancelled", &[&id.to_string()]),
                    page_back_kb(2, lang),
                )
                .await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return,
            },
        };
        ctx.stage(None, t(lang, "menu.btn.tools"));
        let res: anyhow::Result<String> = match cmd {
            ToolsCmd::Help => Ok(t(lang, "tools.help").to_string()),
            ToolsCmd::Uuid { count } => ctx
                .state
                .tiiezhu
                .tools_uuid(count, &cancel)
                .await
                .map(|r| format_tools_uuid(lang, &r)),
            ToolsCmd::Password { length, symbols } => ctx
                .state
                .tiiezhu
                .tools_password(length, symbols, &cancel)
                .await
                .map(|r| format_tools_password(lang, &r)),
            ToolsCmd::Hash { text } => ctx
                .state
                .tiiezhu
                .tools_hash(&text, &cancel)
                .await
                .map(|r| format_tools_hash(lang, &r)),
            ToolsCmd::Encode { mode, text } => ctx
                .state
                .tiiezhu
                .tools_encode(&text, mode, &cancel)
                .await
                .map(|r| format_tools_codec(lang, false, &r)),
            ToolsCmd::Decode { mode, text } => ctx
                .state
                .tiiezhu
                .tools_decode(&text, mode, &cancel)
                .await
                .map(|r| format_tools_codec(lang, true, &r)),
            ToolsCmd::Timestamp { unix, iso } => ctx
                .state
                .tiiezhu
                .tools_timestamp(unix.as_deref(), iso.as_deref(), &cancel)
                .await
                .map(|r| format_tools_timestamp(lang, &r)),
            ToolsCmd::Text { mode, text } => ctx
                .state
                .tiiezhu
                .tools_text(&text, mode, &cancel)
                .await
                .map(|r| format_tools_text(lang, &r)),
            ToolsCmd::Json { text } => ctx
                .state
                .tiiezhu
                .tools_json(&text, &cancel)
                .await
                .map(|r| format_tools_json(lang, &r)),
            ToolsCmd::Color { hex } => ctx
                .state
                .tiiezhu
                .tools_color(&hex, &cancel)
                .await
                .map(|r| format_tools_color(lang, &r)),
        };
        match res {
            Ok(out) => {
                ctx.edit_with_kb(&out, page_back_kb(2, lang)).await;
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &map_v131_err(lang, &e)],
                    ),
                    page_back_kb(2, lang),
                )
                .await;
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_saluran_target_accepts_username_and_negative_id() {
        // @username valid (5-32 karakter, huruf/angka/_).
        assert!(matches!(
            parse_saluran_target("@namachannel"),
            Some(Recipient::ChannelUsername(_))
        ));
        assert!(matches!(
            parse_saluran_target("  @Abc_123  "),
            Some(Recipient::ChannelUsername(_))
        ));
        // ID chat negatif (grup/supergrup/channel).
        assert!(matches!(
            parse_saluran_target("-1001234567890"),
            Some(Recipient::Id(_))
        ));
        // Ditolak: username terlalu pendek / karakter ilegal / tanpa @,
        // ID positif (DM user) / nol / bukan angka.
        assert!(parse_saluran_target("@abc").is_none());
        assert!(parse_saluran_target("@nama-channel").is_none());
        assert!(parse_saluran_target("namachannel").is_none());
        assert!(parse_saluran_target("123456789").is_none());
        assert!(parse_saluran_target("0").is_none());
        assert!(parse_saluran_target("@").is_none());
        assert!(parse_saluran_target("").is_none());
    }

    #[test]
    fn test_detect_image_doc_ext_handles_mime_and_octet_stream_fallbacks() {
        assert_eq!(
            detect_image_doc_ext(Some("image/jpeg"), Some("photo.jpeg")).as_deref(),
            Some("jpg")
        );
        assert_eq!(
            detect_image_doc_ext(Some("application/octet-stream"), Some("edit.PNG")).as_deref(),
            Some("png")
        );
        assert_eq!(
            detect_image_doc_ext(None, Some("sticker.webp")).as_deref(),
            Some("webp")
        );
        assert_eq!(
            detect_image_doc_ext(Some("image/png"), None).as_deref(),
            Some("png")
        );
        assert_eq!(
            detect_image_doc_ext(Some("application/pdf"), Some("doc.pdf")),
            None
        );
    }

    #[test]
    fn test_member_daftar_and_confirm_ui_helpers() {
        use teloxide::types::InlineKeyboardButtonKind;

        assert_eq!(
            member_dashboard_url(Some("https://tiiezhu.my.id/")),
            "https://tiiezhu.my.id/member"
        );
        // Loopback local API URL falls back to canonical public HTTPS dashboard URL
        assert_eq!(
            member_dashboard_url(Some("http://127.0.0.1:8080")),
            "https://tiiezhu.my.id/member"
        );
        assert_eq!(member_dashboard_url(None), "https://tiiezhu.my.id/member");

        let guide = daftar_guide_text(Lang::Id, None, "https://tiiezhu.my.id/member");
        assert!(guide.contains("Dashboard Anggota"), "{guide}");
        assert!(!guide.contains("tiiezhu.my.id"), "{guide}");
        assert!(guide.contains("50"), "{guide}");

        let ok_resp = tiiezhu::MemberRegisterConfirmResponse {
            member: tiiezhu::MemberRecordSummary {
                id: 1,
                telegram_user_id: 99,
                username: Some("alice".into()),
                first_name: Some("Alice".into()),
                status: Some("active".into()),
                created_at_wib: None,
                last_seen_wib: None,
            },
            login_token: "tzml_0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            login_url:
                "https://tiiezhu.my.id/member?login=tzml_0123456789abcdef0123456789abcdef0123456789abcdef"
                    .into(),
        };
        let (ok_txt, ok_kb) =
            register_confirm_result_ui(Lang::Id, Ok(ok_resp), "https://tiiezhu.my.id/member");
        assert!(
            ok_txt.contains("Kamu terdaftar sebagai anggota"),
            "{ok_txt}"
        );
        assert!(
            !ok_txt.contains("tzml_"),
            "login_token must not appear in message text"
        );
        assert!(matches!(
            ok_kb.inline_keyboard[0][0].kind,
            InlineKeyboardButtonKind::Url(_)
        ));
        assert!(ok_kb.inline_keyboard[0][0]
            .text
            .contains("Buka Dashboard Anggota"));
    }

    #[test]
    fn test_bypass_format_and_ampreset_search_mapping() {
        use teloxide::types::InlineKeyboardButtonKind;

        let bp = tiiezhu::BypassApiResponse {
            destination_url: "https://example.org/target".into(),
            method: "deterministic".into(),
            warnings: vec!["Domain baru terdeteksi.".into()],
        };
        let (txt, kb) = format_bypass_result(Lang::Id, &bp);
        assert!(txt.contains("https://example.org/target"), "{txt}");
        assert!(txt.contains("Ekstraksi Deterministik"), "{txt}");
        assert!(txt.contains("Domain baru terdeteksi."), "{txt}");
        assert!(matches!(
            kb.inline_keyboard[0][0].kind,
            InlineKeyboardButtonKind::Url(_)
        ));

        let api_res = tiiezhu::AmPresetSearchApiResponse {
            query: "jedag jedug".into(),
            total_catalog: 100,
            matches_count: 1,
            items: vec![tiiezhu::AmPresetCatalogItemApi {
                id: "1".into(),
                title: "JJ Pro".into(),
                author: "Creator".into(),
                preset_url: Some("https://alight.link/xyz".into()),
                xml_url: Some("https://drive.google.com/file/d/1/view".into()),
                video_url: None,
                thumbnail_url: None,
                source_url: Some("https://amfinder.web.id/p/1".into()),
                source: "amfinder.web.id".into(),
            }],
            sources_used: vec!["amfinder.web.id".into()],
            sources_failed: vec![],
        };
        let mapped = ampreset_api_to_catalog_items(&api_res);
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].preset_type, "5MB + XML");
        assert_eq!(mapped[0].catalog_source, "amfinder.web.id");
        assert_eq!(
            mapped[0].preset_link.as_deref(),
            Some("https://alight.link/xyz")
        );
    }

    #[test]
    fn test_removebg_messages_poof_bgninja_and_fallback() {
        let start_poof = format_removebg_start_notice(Lang::Id, 7, true);
        assert!(
            start_poof.contains("Menghapus latar belakang"),
            "{start_poof}"
        );
        assert!(!start_poof.to_ascii_lowercase().contains("poof"));
        assert!(!start_poof.to_ascii_lowercase().contains("bgninja"));

        let start_nokey = format_removebg_start_notice(Lang::Id, 8, false);
        assert!(
            start_nokey.contains("Menghapus latar belakang"),
            "{start_nokey}"
        );
        assert!(!start_nokey.to_ascii_lowercase().contains("poof"));
        assert!(!start_nokey.to_ascii_lowercase().contains("bgninja"));

        let poof_out = RemoveBgOutcome {
            png: vec![0x89, b'P', b'N', b'G'],
            source: RemoveBgSource::Poof,
            fallback_reason: None,
        };
        let (cap_poof, done_poof) = format_removebg_success(Lang::Id, 1, &poof_out, "120 KB");
        assert_eq!(
            cap_poof,
            "🪄 Latar belakang dihapus (PNG transparan, 120 KB)"
        );
        assert_eq!(done_poof, "✅ Job #1 selesai (120 KB).");

        let bgninja_direct = RemoveBgOutcome {
            png: vec![0x89, b'P', b'N', b'G'],
            source: RemoveBgSource::BgNinja,
            fallback_reason: None,
        };
        let (cap_bg, done_bg) = format_removebg_success(Lang::Id, 2, &bgninja_direct, "95 KB");
        assert_eq!(
            cap_bg,
            "🪄 Latar belakang dihapus (PNG transparan, 95 KB)\nBackground removal by BGNinja"
        );
        assert!(!cap_bg.contains("bgninja.com"));
        assert!(!done_bg.to_ascii_lowercase().contains("bgninja"));
        assert!(!done_bg.to_ascii_lowercase().contains("poof"));

        let bgninja_fb = RemoveBgOutcome {
            png: vec![0x89, b'P', b'N', b'G'],
            source: RemoveBgSource::BgNinja,
            fallback_reason: Some("layanan utama sedang sibuk".into()),
        };
        let (cap_fb, done_fb) = format_removebg_success(Lang::Id, 3, &bgninja_fb, "88 KB");
        assert_eq!(
            cap_fb,
            "🪄 Latar belakang dihapus (layanan utama sedang sibuk) (PNG transparan, 88 KB)\nBackground removal by BGNinja"
        );
        assert!(!cap_fb.to_ascii_lowercase().contains("poof"));
        assert!(!done_fb.to_ascii_lowercase().contains("bgninja"));
    }

    #[test]
    fn test_hd_model_selection_and_timeouts() {
        // v70: selalu model ringan x4v3 (x4plus >8 menit di panel), timeout 900 dtk (15 menit, jalur Maksimal).
        for dims in [Some((480, 320)), Some((100, 100)), Some((1920, 1080)), None] {
            assert_eq!(select_hd_model(dims), HdAiModel::X4V3);
        }
        assert_eq!(
            HdAiModel::X4V3.timeout(),
            std::time::Duration::from_secs(900)
        );
        assert_eq!(
            HdAiModel::X4Plus.timeout(),
            std::time::Duration::from_secs(900)
        );
    }

    #[test]
    fn test_hd_ai_input_cap_1280_and_postprocess_filter() {
        assert!(ai_input_cap_filter(Some((640, 480))).is_none());
        assert!(ai_input_cap_filter(Some((1024, 1024))).is_none());
        let cap_wide = ai_input_cap_filter(Some((1920, 1080))).unwrap();
        assert!(cap_wide.contains("1024"), "{cap_wide}");
        let cap_tall = ai_input_cap_filter(Some((800, 1600))).unwrap();
        assert!(cap_tall.contains("1024"), "{cap_tall}");
        assert!(ai_input_cap_filter(None).is_some());

        // Factor 2 always downscales 4x AI output to 2x (capped 4096)
        let f2 = ai_postprocess_filter(2, Some((2560, 1920))).unwrap();
        assert!(f2.contains("iw/2") && f2.contains("4096"), "{f2}");

        // Factor 4 <= 4096 needs no postprocess; > 4096 caps at 4096
        assert!(ai_postprocess_filter(4, Some((2560, 1920))).is_none());
        assert!(ai_postprocess_filter(4, Some((4096, 3072))).is_none());
        let f4_cap = ai_postprocess_filter(4, Some((5120, 3840))).unwrap();
        assert!(f4_cap.contains("4096"), "{f4_cap}");
    }

    #[test]
    fn test_hd_captions_and_start_notice_name_engine() {
        let notice = format_hd_start_notice(Lang::Id, 9, 4, false);
        assert!(
            notice.contains("Maksimal")
                && notice.contains("memperbesar foto 4x dengan AI lokal")
                && notice.contains("belasan menit"),
            "{notice}"
        );

        let c_v3 = format_hd_caption(Lang::Id, 4, HdEngine::RealEsrganX4V3, "2.2 MB", false);
        assert!(c_v3.contains("Real-ESRGAN x4v3 (AI)"), "{c_v3}");
        assert!(c_v3.contains("4x") && c_v3.contains("2.2 MB"), "{c_v3}");

        let c_plus = format_hd_caption(Lang::Id, 4, HdEngine::RealEsrganX4Plus, "1.1 MB", false);
        assert!(c_plus.contains("Real-ESRGAN x4plus (AI)"), "{c_plus}");

        let c_fb = format_hd_caption(Lang::Id, 2, HdEngine::LanczosFallback, "450 KB", true);
        assert!(c_fb.contains("Lanczos") && c_fb.contains("Cepat"), "{c_fb}");
        // v70: dua opsi /hd jujur di kedua bahasa, tanpa janji ~1 menit lokal.
        for lang in [Lang::Id, Lang::En] {
            let choice = t(lang, "tool.hd_choice");
            assert!(
                choice.contains("Cepat") || choice.contains("Fast"),
                "{choice}"
            );
            assert!(
                choice.contains("Maksimal") || choice.contains("Maximum"),
                "{choice}"
            );
            assert!(!t(lang, "tool.hd_start").contains("~1"), "janji lama");
            assert!(
                t(lang, "prompt.hd").contains("Cepat") || t(lang, "prompt.hd").contains("Fast")
            );
        }
    }

    fn resolve_test_ffmpeg() -> String {
        if let Ok(p) = std::env::var("FFMPEG_BIN") {
            if std::path::Path::new(&p).is_file() {
                return p;
            }
        }
        let deploy = std::path::Path::new("/home/hatch/workspace/omniget-deploy/ffmpeg");
        if deploy.is_file() {
            return deploy.to_string_lossy().into_owned();
        }
        "ffmpeg".into()
    }

    fn make_solid_png_via_ffmpeg(
        ffmpeg_bin: &str,
        w: u32,
        h: u32,
        out: &std::path::Path,
    ) -> Vec<u8> {
        let status = std::process::Command::new(ffmpeg_bin)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("color=c=blue:s={w}x{h}:d=1"),
                "-frames:v",
                "1",
            ])
            .arg(out)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("ffmpeg must run to create test fixture");
        assert!(status.success(), "ffmpeg failed creating test PNG");
        std::fs::read(out).expect("read test PNG")
    }

    #[tokio::test]
    async fn test_hd_pipeline_falls_back_to_lanczos_when_sidecar_missing_or_fails() {
        let ffmpeg = resolve_test_ffmpeg();
        let tmp = unique_temp_dir(&std::env::temp_dir(), "hd_test_fb", 1);
        std::fs::create_dir_all(&tmp).unwrap();
        let sample = make_solid_png_via_ffmpeg(&ffmpeg, 64, 48, &tmp.join("fixture.png"));
        let cancel = CancellationToken::new();

        // 1. Missing sidecar & empty model dir -> fallback to Lanczos
        let d1 = tmp.join("case1");
        std::fs::create_dir_all(&d1).unwrap();
        let (p1, sz1, eng1) = run_hd_pipeline(
            &ffmpeg,
            "/nonexistent/upscaler-missing",
            &tmp,
            &sample,
            "png",
            2,
            &d1,
            101,
            50 * 1024 * 1024,
            50,
            &cancel,
            Lang::Id,
        )
        .await
        .expect("missing sidecar must fall back to Lanczos");
        assert_eq!(eng1, HdEngine::LanczosFallback);
        assert!(sz1 > 0 && p1.is_file());

        // 2. Model file exists, sidecar exits non-zero -> fallback to Lanczos
        let model_dir = tmp.join("models");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join(HdAiModel::X4Plus.filename()), b"dummy").unwrap();
        std::fs::write(model_dir.join(HdAiModel::X4V3.filename()), b"dummy").unwrap();
        let d2 = tmp.join("case2");
        std::fs::create_dir_all(&d2).unwrap();
        let (p2, sz2, eng2) = run_hd_pipeline(
            &ffmpeg,
            "/bin/false",
            &model_dir,
            &sample,
            "png",
            4,
            &d2,
            102,
            50 * 1024 * 1024,
            50,
            &cancel,
            Lang::Id,
        )
        .await
        .expect("failing sidecar must fall back to Lanczos");
        assert_eq!(eng2, HdEngine::LanczosFallback);
        assert!(sz2 > 0 && p2.is_file());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_hd_pipeline_ai_selects_model_downscales_2x_and_respects_cancel() {
        use std::os::unix::fs::PermissionsExt;

        let ffmpeg = resolve_test_ffmpeg();
        let tmp = unique_temp_dir(&std::env::temp_dir(), "hd_test_ai", 2);
        let model_dir = tmp.join("models");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join(HdAiModel::X4Plus.filename()), b"dummy").unwrap();
        std::fs::write(model_dir.join(HdAiModel::X4V3.filename()), b"dummy").unwrap();

        // Fake sidecar that records --model and produces a real 4x PNG using ffmpeg
        let log_file = tmp.join("invoked_model.txt");
        let stub = tmp.join("fake_upscaler.sh");
        let script = format!(
            "#!/bin/sh\nset -e\nMODEL=\"\"\nIN=\"\"\nOUT=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    --model) MODEL=\"$2\"; shift 2 ;;\n    --input) IN=\"$2\"; shift 2 ;;\n    --output) OUT=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\nprintf '%s' \"$MODEL\" > \"{}\"\n\"{}\" -y -i \"$IN\" -vf \"scale=iw*4:ih*4:flags=neighbor\" -frames:v 1 -update 1 \"$OUT\" >/dev/null 2>&1\n",
            log_file.display(),
            ffmpeg
        );
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = CancellationToken::new();

        // Small image (64x48 -> <= 480x320) picks x4plus, factor 2 downscales 4x->2x (128x96)
        let small = make_solid_png_via_ffmpeg(&ffmpeg, 64, 48, &tmp.join("small.png"));
        let d_small = tmp.join("run_small");
        std::fs::create_dir_all(&d_small).unwrap();
        let (out_small, sz_s, eng_s) = run_hd_pipeline(
            &ffmpeg,
            stub.to_str().unwrap(),
            &model_dir,
            &small,
            "png",
            2,
            &d_small,
            201,
            50 * 1024 * 1024,
            50,
            &cancel,
            Lang::Id,
        )
        .await
        .expect("AI pipeline small 2x must succeed");
        assert_eq!(eng_s, HdEngine::RealEsrganX4V3); // v70: selalu model ringan
        assert!(sz_s > 0);
        assert!(std::fs::read_to_string(&log_file)
            .unwrap()
            .ends_with(HdAiModel::X4V3.filename()));
        let dims_s = tools::detect_image_dims_for_vector(&std::fs::read(&out_small).unwrap());
        assert_eq!(dims_s, Some((128, 96)));

        // Larger image (640x480 > 153_600 px) picks x4v3, factor 4 keeps 2560x1920
        let large = make_solid_png_via_ffmpeg(&ffmpeg, 640, 480, &tmp.join("large.png"));
        let d_large = tmp.join("run_large");
        std::fs::create_dir_all(&d_large).unwrap();
        let (out_large, sz_l, eng_l) = run_hd_pipeline(
            &ffmpeg,
            stub.to_str().unwrap(),
            &model_dir,
            &large,
            "png",
            4,
            &d_large,
            202,
            50 * 1024 * 1024,
            50,
            &cancel,
            Lang::Id,
        )
        .await
        .expect("AI pipeline large 4x must succeed");
        assert_eq!(eng_l, HdEngine::RealEsrganX4V3);
        assert!(sz_l > 0);
        assert!(std::fs::read_to_string(&log_file)
            .unwrap()
            .ends_with(HdAiModel::X4V3.filename()));
        let dims_l = tools::detect_image_dims_for_vector(&std::fs::read(&out_large).unwrap());
        assert_eq!(dims_l, Some((2560, 1920)));

        // Oversized image (>1280px: 1600x800) gets capped to 1280x640 before AI, then 4x->5120x2560 capped to 4096x2048
        let huge = make_solid_png_via_ffmpeg(&ffmpeg, 1600, 800, &tmp.join("huge.png"));
        let d_huge = tmp.join("run_huge");
        std::fs::create_dir_all(&d_huge).unwrap();
        let (out_huge, sz_h, eng_h) = run_hd_pipeline(
            &ffmpeg,
            stub.to_str().unwrap(),
            &model_dir,
            &huge,
            "png",
            4,
            &d_huge,
            204,
            50 * 1024 * 1024,
            50,
            &cancel,
            Lang::Id,
        )
        .await
        .expect("AI pipeline oversized 4x must cap input & output");
        assert_eq!(eng_h, HdEngine::RealEsrganX4V3);
        assert!(sz_h > 0);
        assert!(d_huge.join("ai_in.png").is_file());
        let capped_in =
            tools::detect_image_dims_for_vector(&std::fs::read(d_huge.join("ai_in.png")).unwrap());
        assert_eq!(capped_in, Some((1024, 512)));
        let dims_h = tools::detect_image_dims_for_vector(&std::fs::read(&out_huge).unwrap());
        assert_eq!(dims_h, Some((4096, 2048)));

        // Cancelled token must abort immediately without fallback
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let d_cancel = tmp.join("run_cancel");
        std::fs::create_dir_all(&d_cancel).unwrap();
        let err = run_hd_pipeline(
            &ffmpeg,
            stub.to_str().unwrap(),
            &model_dir,
            &small,
            "png",
            4,
            &d_cancel,
            203,
            50 * 1024 * 1024,
            50,
            &cancelled,
            Lang::Id,
        )
        .await
        .unwrap_err();
        assert!(err.downcast_ref::<omniget::OmnigetError>().is_some());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn v31_parse_time_secs_accepts_seconds_and_colon_forms() {
        assert_eq!(parse_time_secs("90"), Some(90.0));
        assert_eq!(parse_time_secs("0"), Some(0.0));
        assert_eq!(parse_time_secs("1:30"), Some(90.0));
        assert_eq!(parse_time_secs("01:02:30"), Some(3750.0));
        assert_eq!(parse_time_secs("0:10.5"), Some(10.5));
        assert_eq!(parse_time_secs(" 2:05 "), Some(125.0));
        assert_eq!(parse_time_secs("-5"), None);
        assert_eq!(parse_time_secs("1:60"), None);
        assert_eq!(parse_time_secs("1:2:3:4"), None);
        assert_eq!(parse_time_secs("abc"), None);
        assert_eq!(parse_time_secs(""), None);
        assert_eq!(parse_time_secs("1:"), None);
    }

    #[test]
    fn v31_png_alpha_detected_from_ihdr_color_type() {
        // PNG RGBA (color type 6) vs RGB (color type 2), header minimal.
        let mut rgba = vec![0u8; 26];
        rgba[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        rgba[25] = 6;
        assert!(png_has_alpha(&rgba));
        let mut rgb = rgba.clone();
        rgb[25] = 2;
        assert!(!png_has_alpha(&rgb));
        assert!(!png_has_alpha(b"not a png"));
        assert!(!png_has_alpha(&[]));
    }

    #[test]
    fn v31_media_out_ext_and_ffmpeg_args_cover_compress_trim_hdvideo() {
        use std::path::Path;
        let inp = Path::new("/tmp/in.mp4");
        let outp = Path::new("/tmp/out.mp4");
        // Kompres video → mp4, CRF 28, maks 1280px.
        assert_eq!(
            media_out_ext(MediaToolKind::Compress, "mp4", false),
            Some("mp4")
        );
        let args = media_ffmpeg_args(MediaToolKind::Compress, "mp4", inp, outp, false).unwrap();
        let joined = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("libx264"), "{joined}");
        assert!(joined.contains("28"), "{joined}");
        assert!(joined.contains("min(1280,iw)"), "{joined}");
        // Kompres gambar → jpg; PNG ber-alpha tetap png.
        assert_eq!(
            media_out_ext(MediaToolKind::Compress, "jpg", false),
            Some("jpg")
        );
        assert_eq!(
            media_out_ext(MediaToolKind::Compress, "png", true),
            Some("png")
        );
        assert_eq!(
            media_out_ext(MediaToolKind::Compress, "png", false),
            Some("jpg")
        );
        assert_eq!(media_out_ext(MediaToolKind::Compress, "zip", false), None);
        assert!(media_ffmpeg_args(MediaToolKind::Compress, "zip", inp, outp, false).is_none());
        // Potong: stream copy, -ss sebelum -i, container sama.
        let trim = MediaToolKind::Trim {
            start_secs: 10.0,
            end_secs: Some(30.0),
        };
        assert_eq!(media_out_ext(trim, "mp3", false), Some("mp3"));
        assert_eq!(media_out_ext(trim, "jpg", false), None);
        let targs = media_ffmpeg_args(trim, "mp3", inp, outp, false).unwrap();
        let tjoined = targs
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(tjoined.contains("-ss 10"), "{tjoined}");
        assert!(tjoined.contains("-to 30"), "{tjoined}");
        assert!(tjoined.contains("copy"), "{tjoined}");
        // HD video: hanya video, Lanczos + denoise + sharpen, maks 1080p.
        assert_eq!(
            media_out_ext(MediaToolKind::HdVideo, "mp4", false),
            Some("mp4")
        );
        assert_eq!(media_out_ext(MediaToolKind::HdVideo, "mp3", false), None);
        let hargs = media_ffmpeg_args(MediaToolKind::HdVideo, "mp4", inp, outp, false).unwrap();
        let hjoined = hargs
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(hjoined.contains("lanczos"), "{hjoined}");
        assert!(hjoined.contains("hqdn3d"), "{hjoined}");
        assert!(hjoined.contains("min(1080,ih*2)"), "{hjoined}");
        assert!(
            !hjoined.contains("real-esrgan") && !hjoined.contains("Real-ESRGAN"),
            "{hjoined}"
        );
    }

    #[test]
    fn v32_convert_args_format_width_and_ffmpeg() {
        use std::path::Path;
        assert_eq!(parse_convert_format(None), Ok("png"));
        assert_eq!(parse_convert_format(Some("jpg")), Ok("jpg"));
        assert_eq!(parse_convert_format(Some("JPEG")), Ok("jpg"));
        assert_eq!(parse_convert_format(Some("webp")), Ok("webp"));
        assert!(parse_convert_format(Some("gif")).is_err());
        assert!(parse_convert_format(Some("")).is_err());
        assert_eq!(parse_convert_width(None), Ok(None));
        assert_eq!(parse_convert_width(Some("800")), Ok(Some(800)));
        assert_eq!(parse_convert_width(Some("801")), Ok(Some(800))); // ganjil → genap
        assert_eq!(parse_convert_width(Some("4096")), Ok(Some(4096)));
        assert!(parse_convert_width(Some("1")).is_err());
        assert!(parse_convert_width(Some("4097")).is_err());
        assert!(parse_convert_width(Some("abc")).is_err());
        let inp = Path::new("/tmp/in.png");
        let outp = Path::new("/tmp/out.webp");
        let conv = MediaToolKind::Convert {
            format: "webp",
            width: Some(800),
        };
        assert_eq!(media_out_ext(conv, "png", false), Some("webp"));
        assert_eq!(media_out_ext(conv, "mp4", false), None);
        let args = media_ffmpeg_args(conv, "png", inp, outp, false).unwrap();
        let joined = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("scale=800:-2"), "{joined}");
        assert!(joined.contains("out.webp"), "{joined}");
        let conv2 = MediaToolKind::Convert {
            format: "png",
            width: None,
        };
        let args2 = media_ffmpeg_args(conv2, "jpg", inp, outp, false).unwrap();
        let joined2 = args2
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!joined2.contains("-vf"), "{joined2}");
    }

    #[test]
    fn v32_convert_runs_ffmpeg_on_test_image_when_available() {
        // Konversi nyata di file uji; dilewati bila ffmpeg tidak ada di PATH.
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("omniget_convert_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("in.png");
        let dst = dir.join("out.webp");
        let gen = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=16x16",
                "-frames:v",
                "1",
            ])
            .arg(&src)
            .output()
            .expect("ffmpeg generate test image");
        assert!(gen.status.success(), "ffmpeg gagal membuat gambar uji");
        let conv = MediaToolKind::Convert {
            format: "webp",
            width: Some(8),
        };
        let args = media_ffmpeg_args(conv, "png", &src, &dst, false).unwrap();
        let run = std::process::Command::new("ffmpeg")
            .args(&args)
            .output()
            .expect("ffmpeg convert");
        assert!(run.status.success(), "ffmpeg convert gagal");
        let meta = std::fs::metadata(&dst).expect("hasil konversi ada");
        assert!(meta.len() > 0, "hasil konversi kosong");
        let _ = std::fs::remove_dir_all(&dir);
    }
    // ================= v36: tes per fitur baru =================

    #[test]
    fn test_v36_voicefx_effect_parsing() {
        // Argumen perintah + alias.
        assert_eq!(VoiceFxEffect::from_arg("0.5x"), Some(VoiceFxEffect::Half));
        assert_eq!(VoiceFxEffect::from_arg("0.5"), Some(VoiceFxEffect::Half));
        assert_eq!(VoiceFxEffect::from_arg("lambat"), Some(VoiceFxEffect::Half));
        assert_eq!(
            VoiceFxEffect::from_arg("1.5x"),
            Some(VoiceFxEffect::OneHalf)
        );
        assert_eq!(
            VoiceFxEffect::from_arg("cepat"),
            Some(VoiceFxEffect::OneHalf)
        );
        assert_eq!(VoiceFxEffect::from_arg("2x"), Some(VoiceFxEffect::Double));
        assert_eq!(VoiceFxEffect::from_arg("2"), Some(VoiceFxEffect::Double));
        assert_eq!(
            VoiceFxEffect::from_arg("chipmunk"),
            Some(VoiceFxEffect::Chipmunk)
        );
        assert_eq!(
            VoiceFxEffect::from_arg("chip"),
            Some(VoiceFxEffect::Chipmunk)
        );
        assert_eq!(VoiceFxEffect::from_arg("3x"), None);
        assert_eq!(VoiceFxEffect::from_arg(""), None);
        // Callback: kode pendek round-trip.
        for eff in [
            VoiceFxEffect::Half,
            VoiceFxEffect::OneHalf,
            VoiceFxEffect::Double,
            VoiceFxEffect::Chipmunk,
        ] {
            assert_eq!(VoiceFxEffect::from_callback(eff.code()), Some(eff));
        }
        assert_eq!(VoiceFxEffect::from_callback("bogus"), None);
        // parse: None -> pemilih efek.
        assert_eq!(parse_voicefx_effect(None), None);
        assert_eq!(parse_voicefx_effect(Some("bogus")), None);
        assert_eq!(
            parse_voicefx_effect(Some("2x")),
            Some(VoiceFxEffect::Double)
        );
        // Label tampil.
        assert_eq!(VoiceFxEffect::Half.label(), "0.5x");
        assert_eq!(VoiceFxEffect::Chipmunk.label(), "chipmunk");
    }

    #[test]
    fn test_v36_youtube_video_id() {
        assert_eq!(
            youtube_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            youtube_video_id("https://youtu.be/dQw4w9WgXcQ"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            youtube_video_id("https://www.youtube.com/shorts/dQw4w9WgXcQ"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            youtube_video_id("https://www.youtube.com/embed/dQw4w9WgXcQ"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(youtube_video_id("https://www.youtube.com/watch?v="), None);
        assert_eq!(youtube_video_id("https://example.com/watch?v=abc"), None);
        assert_eq!(youtube_video_id("bukan url"), None);
    }

    #[test]
    fn test_v36_pdf_text_sanitize_wrap_build() {
        // sanitize: karakter di luar Latin-1 jadi '?', newline/tab dipertahankan.
        assert_eq!(sanitize_pdf_text("halo\ntab\there"), "halo\ntab\there");
        assert_eq!(sanitize_pdf_text("café ☃"), "café ?");
        // wrap: baris tidak melebihi lebar; kata panjang dipecah.
        let lines = wrap_pdf_lines("satu dua tiga empat lima", 9);
        assert!(lines.iter().all(|l| l.chars().count() <= 9), "{lines:?}");
        assert!(lines.join(" ").contains("satu dua"));
        let long = "x".repeat(200);
        let lines = wrap_pdf_lines(&long, 85);
        assert!(lines.len() > 2);
        assert!(lines.iter().all(|l| l.chars().count() <= 85));
        // build: PDF valid (header %PDF), tidak panic untuk teks kosong.
        let pdf = build_text_pdf("Halo dunia\nBaris kedua");
        assert!(
            pdf.starts_with(b"%PDF-"),
            "bukan PDF: {:?}",
            &pdf[..8.min(pdf.len())]
        );
        assert!(!pdf.is_empty());
        let empty = build_text_pdf("");
        assert!(empty.starts_with(b"%PDF-"));
        // 120 baris -> lebih dari 1 halaman (50 baris/halaman).
        let many = (0..120)
            .map(|i| format!("baris {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let pdf_many = build_text_pdf(&many);
        assert!(pdf_many.len() > pdf.len());
    }

    #[test]
    fn test_v36_multipart_file_body() {
        let body = multipart_file_body("B1", "file", "image.jpg", "image/jpeg", b"DATA");
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with("--B1\r\n"));
        assert!(
            text.contains("Content-Disposition: form-data; name=\"file\"; filename=\"image.jpg\"")
        );
        assert!(text.contains("Content-Type: image/jpeg\r\n\r\n"));
        assert!(text.contains("DATA"));
        assert!(text.ends_with("--B1--\r\n"));
    }

    #[tokio::test]
    async fn test_v36_cleanexif_strips_metadata() {
        // Bukti output tanpa EXIF (v36, no. 124). Catatan verifikasi:
        // ffprobe TIDAK bisa dipakai untuk EXIF JPEG — demuxer image2
        // tidak menampilkan tag EXIF (terbukti pada JPEG Canon 40D asli:
        // 11 entri EXIF, ffprobe menampilkan 0 tag). Verifikasi di sini
        // level segmen JPEG: segmen APP1 "Exif" harus hilang total.
        let ffmpeg = resolve_test_ffmpeg();
        let have_ffmpeg = std::process::Command::new(&ffmpeg)
            .arg("-version")
            .output()
            .is_ok();
        if !have_ffmpeg {
            return;
        }
        let tmp = std::env::temp_dir().join(format!(
            "omniget_v36_ce_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        // JPEG polos dari ffmpeg + segmen APP1 EXIF buatan tangan
        // (tag Make = "SECRET_MAKE", valid menurut PIL/Pillow).
        let src = tmp.join("plain.jpg");
        let st = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:d=1",
                "-frames:v",
                "1",
            ])
            .arg(&src)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("ffmpeg fixture");
        assert!(st.success());
        let plain = std::fs::read(&src).unwrap();
        assert_eq!(&plain[..2], b"\xff\xd8", "bukan JPEG");
        let with_exif = add_fake_exif_app1(&plain);
        assert!(
            contains_bytes(&with_exif, b"Exif\x00\x00")
                && contains_bytes(&with_exif, b"SECRET_MAKE"),
            "fixture harus membawa EXIF"
        );
        let cancel = CancellationToken::new();
        let clean = strip_exif_bytes(&ffmpeg, &tmp, &with_exif, "jpg", &cancel, Lang::Id)
            .await
            .expect("strip EXIF harus berhasil");
        assert!(!clean.is_empty());
        assert!(
            !contains_bytes(&clean, b"Exif\x00\x00") && !contains_bytes(&clean, b"SECRET_MAKE"),
            "EXIF masih ada setelah strip ({} byte)",
            clean.len()
        );
        // Hasil tetap JPEG valid (SOI + EOI).
        assert_eq!(&clean[..2], b"\xff\xd8");
        assert_eq!(&clean[clean.len() - 2..], b"\xff\xd9");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Sisipkan segmen APP1 EXIF (tag Make = "SECRET_MAKE") tepat setelah
    /// SOI JPEG. Struktur TIFF valid (little-endian, IFD 1 entri).
    fn add_fake_exif_app1(jpg: &[u8]) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II*\x00");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x010fu16.to_le_bytes()); // Make
        tiff.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        tiff.extend_from_slice(&12u32.to_le_bytes()); // "SECRET_MAKE\0"
        tiff.extend_from_slice(&26u32.to_le_bytes()); // offset nilai
        tiff.extend_from_slice(&0u32.to_le_bytes()); // IFD berikutnya
        tiff.extend_from_slice(b"SECRET_MAKE\x00");
        let mut seg = Vec::new();
        seg.extend_from_slice(b"Exif\x00\x00");
        seg.extend_from_slice(&tiff);
        let mut app1 = vec![0xFF, 0xE1];
        app1.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
        app1.extend_from_slice(&seg);
        let mut out = jpg[..2].to_vec();
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpg[2..]);
        out
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn test_v36_cleanexif_ffmpeg_args_reencode_not_copy() {
        // /cleanexif wajib re-encode (bukan `-c copy`) di semua format.
        let inp = std::path::Path::new("in.jpg");
        let outp = std::path::Path::new("out.jpg");
        for (ext, extra) in [("jpg", "2"), ("jpeg", "2"), ("png", ""), ("webp", "1")] {
            let args = media_ffmpeg_args(MediaToolKind::CleanExif, ext, inp, outp, false).unwrap();
            let joined = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                !joined.contains("-c copy") && !args.iter().any(|a| a == "copy"),
                "{ext}: masih memakai -c copy: {joined}"
            );
            assert!(joined.contains("-map_metadata -1"), "{ext}: {joined}");
            if !extra.is_empty() {
                assert!(joined.contains(extra), "{ext}: {joined}");
            }
        }
    }

    // --- v37 no. 153/154: kartu skin MLBB & detail Roblox ---

    fn sample_mlbb(source: &str) -> MlbbProfileResponse {
        MlbbProfileResponse {
            platform: "mlbb".into(),
            game_id: "12345678".into(),
            server_id: "2001".into(),
            nickname: "Pro Gamer".into(),
            avatar_url: None,
            country: None,
            region: None,
            country_code: None,
            location: None,
            rank_current: Some("Mythical Glory".into()),
            rank_highest: None,
            rank_points: None,
            highest_rank_points: None,
            level: Some(30),
            signature: None,
            credit_score: None,
            winrate: Some("56.32%".into()),
            verified: None,
            last_login_at: None,
            likes: None,
            battle_likes: None,
            followers: None,
            following: None,
            total_matches: None,
            total_wins: None,
            mvp: None,
            lose_mvp: None,
            kills_breakdown: None,
            avg_stats: None,
            skins_total: Some(3),
            skins: Some(vec![
                crate::tiiezhu_v14::MlbbSkin {
                    name: "Collector Skin".into(),
                    rarity: Some("Collector".into()),
                    series: Some("Collector".into()),
                },
                crate::tiiezhu_v14::MlbbSkin {
                    name: "Epic Skin".into(),
                    rarity: Some("Epic".into()),
                    series: None,
                },
            ]),
            skins_valuation: Some(crate::tiiezhu_v14::MlbbSkinsValuation {
                estimated_diamonds: Some(12999),
                topup_value_idr_min: Some(1_500_000),
                topup_value_idr_max: Some(2_100_000),
            }),
            heroes_owned: None,
            collection: None,
            hero_stats: vec![],
            match_history: vec![],
            first_recharge: vec![],
            checked_at: "2026-12-05T02:00:00+07:00".into(),
            cached: false,
            source: source.into(),
        }
    }

    fn sample_roblox() -> RobloxProfileResponse {
        serde_json::from_str(
            r#"{"platform":"roblox","user_id":1,"username":"builderman","display_name":"builderman","description":"Official account","created_at":"2006-02-27T00:00:00Z","is_banned":false,"has_verified_badge":true,"previous_usernames":["Builder"],"presence":{"presence_type":2,"presence_label":"in_game","last_location":"Baseplate"},"friends_count":200,"followers_count":1000000,"followings_count":5,"groups":[{"id":7,"name":"Roblox","member_count":5000000,"role_name":"Owner","role_rank":255}],"primary_group":null,"avatar":null,"currently_wearing":[],"outfits":[],"thumbnails":{"headshot":null,"bust":null,"full_body":"https://tr.rbxcdn.com/fullbody.png"},"games_created":[{"id":123,"name":"Baseplate","visits":100000,"playing":50}],"favorite_games":[],"inventory":[],"inventory_private":true,"collectibles":[{"name":"Dominus","recent_average_price":500000}],"game_passes":[{"id":9,"name":"VIP","price":100,"is_for_sale":true}],"checked_at":"2026-12-05T02:00:00+07:00","cached":false,"source":"roblox"}"#,
        )
        .unwrap()
    }

    #[test]
    fn ml_skins_card_stalker_lists_skins_and_valuation() {
        let card = format_ml_skins_card(Lang::Id, &sample_mlbb("mlbb-stalker"));
        assert!(card.contains("Pro Gamer"), "{card}");
        assert!(card.contains("Collector Skin"), "{card}");
        assert!(card.contains("Epic Skin"), "{card}");
        assert!(card.contains("12.999"), "{card}");
        assert!(card.contains("1.500.000"), "{card}");
        assert!(card.contains("2.100.000"), "{card}");
        assert!(card.chars().count() <= TELEGRAM_MAX_TEXT_CHARS, "{card}");
        let card_en = format_ml_skins_card(Lang::En, &sample_mlbb("mlbb-stalker"));
        assert!(card_en.contains("12,999"), "{card_en}");
        assert!(card_en.contains("1,500,000"), "{card_en}");
    }

    #[test]
    fn ml_skins_card_jere_never_shows_zero_as_fact() {
        let mut p = sample_mlbb("jere");
        p.skins = None;
        p.skins_valuation = None;
        p.skins_total = Some(250);
        let card = format_ml_skins_card(Lang::Id, &p);
        assert!(card.contains("250"), "{card}");
        assert!(!card.contains("tidak memiliki skin"), "{card}");
        assert!(card.contains("tidak tersedia"), "{card}");

        // skins_total None → "tidak diketahui", bukan angka 0.
        p.skins_total = None;
        let card = format_ml_skins_card(Lang::Id, &p);
        assert!(card.contains("tidak diketahui"), "{card}");
        assert!(!card.contains("Total skin: 0"), "{card}");
    }

    #[test]
    fn ml_skins_card_stalker_empty_list_means_no_skins() {
        let mut p = sample_mlbb("mlbb-stalker");
        p.skins = Some(vec![]);
        p.skins_total = Some(0);
        p.skins_valuation = None;
        let card = format_ml_skins_card(Lang::Id, &p);
        assert!(card.contains("belum memiliki skin"), "{card}");
    }

    #[test]
    fn roblox_detail_parts_mark_private_inventory_and_fit_limits() {
        let parts = format_roblox_detail_parts(Lang::Id, &sample_roblox());
        assert!(parts.len() >= 3, "harus bertingkat: {}", parts.len());
        for part in &parts {
            assert!(
                part.chars().count() <= TELEGRAM_MAX_TEXT_CHARS,
                "bagian kepanjangan: {}",
                part.chars().count()
            );
        }
        let joined = parts.join("\n");
        assert!(joined.contains("builderman"), "{joined}");
        assert!(joined.contains("Dalam game"), "{joined}");
        assert!(joined.contains("Baseplate"), "{joined}");
        assert!(joined.contains("1.000.000"), "{joined}");
        // Penanda privat WAJIB ada; jangan klaim inventory kosong.
        assert!(joined.contains("privat"), "{joined}");
        assert!(!joined.contains("Inventory kosong"), "{joined}");
        assert!(joined.contains("Dominus"), "{joined}");
        assert!(joined.contains("R$ 500.000"), "{joined}");
        let parts_en = format_roblox_detail_parts(Lang::En, &sample_roblox());
        let joined_en = parts_en.join("\n");
        assert!(joined_en.contains("In game"), "{joined_en}");
        assert!(joined_en.contains("1,000,000"), "{joined_en}");
    }

    #[test]
    fn parse_ml_ids_and_roblox_username_gate_buttons() {
        assert_eq!(
            parse_ml_ids("12345678 2001"),
            Some(("12345678".to_string(), "2001".to_string()))
        );
        assert_eq!(
            parse_ml_ids("12345678 (2001)"),
            Some(("12345678".to_string(), "2001".to_string()))
        );
        // Di luar validasi API → tombol tidak tampil.
        assert_eq!(parse_ml_ids("12345 2001"), None);
        assert_eq!(parse_ml_ids("12345678 200100"), None);
        assert_eq!(parse_ml_ids("12345678"), None);
        assert_eq!(
            parse_roblox_username("@builderman"),
            Some("builderman".into())
        );
        assert_eq!(parse_roblox_username("_builderman"), None);
        assert_eq!(parse_roblox_username("ab"), None);
    }

    #[test]
    fn ml_skins_callback_carries_source_and_short_circuits_non_stalker() {
        // v39: sumber lookup dasar di-encode ke callback data; tombol skin
        // short-circuit bila sumber bukan Stalker (tanpa panggilan API).
        use teloxide::types::InlineKeyboardButtonKind;

        // Parser: bentuk baru (dengan sumber) + bentuk lama (tanpa sumber).
        assert_eq!(
            parse_ml_skins_rest("963567685:12841:zapi"),
            Some((
                "963567685".to_string(),
                "12841".to_string(),
                Some("zapi".to_string())
            ))
        );
        assert_eq!(
            parse_ml_skins_rest("963567685:12841"),
            Some(("963567685".to_string(), "12841".to_string(), None))
        );
        assert_eq!(
            parse_ml_skins_rest("963567685:12841:mlbb-stalker"),
            Some((
                "963567685".to_string(),
                "12841".to_string(),
                Some("mlbb-stalker".to_string())
            ))
        );
        // Format tidak valid → None (bagian kosong / terlalu banyak bagian).
        assert_eq!(parse_ml_skins_rest("963567685:"), None);
        assert_eq!(parse_ml_skins_rest(":12841"), None);
        assert_eq!(parse_ml_skins_rest("963567685"), None);
        assert_eq!(parse_ml_skins_rest("963567685:12841:zapi:extra"), None);
        assert_eq!(parse_ml_skins_rest(""), None);

        // Short-circuit hanya untuk sumber yang diketahui bukan Stalker.
        for src in ["jere", "com1", "zapi", "isan-direct"] {
            assert!(
                ml_skins_source_skippable(Some(src)),
                "sumber {src} harus short-circuit"
            );
        }
        assert!(!ml_skins_source_skippable(Some("mlbb-stalker")));
        assert!(!ml_skins_source_skippable(None));
        assert!(!ml_skins_source_skippable(Some("")));
        assert!(!ml_skins_source_skippable(Some("provider-baru")));

        // Keyboard: callback data membawa sumber; tanpa sumber → format lama.
        let kb = stalk_ml_result_kb(Lang::Id, "963567685", "12841", Some("zapi"));
        assert_eq!(
            kb.inline_keyboard[0][0].kind,
            InlineKeyboardButtonKind::CallbackData("ml:skins:963567685:12841:zapi".into())
        );
        let kb_old = stalk_ml_result_kb(Lang::Id, "963567685", "12841", None);
        assert_eq!(
            kb_old.inline_keyboard[0][0].kind,
            InlineKeyboardButtonKind::CallbackData("ml:skins:963567685:12841".into())
        );
        // Kasus terpanjang (gid 11 digit + sumber mlbb-stalker) tetap < 64 byte.
        let kb_max = stalk_ml_result_kb(Lang::Id, "12345678901", "12345", Some("mlbb-stalker"));
        let InlineKeyboardButtonKind::CallbackData(data) = &kb_max.inline_keyboard[0][0].kind
        else {
            panic!("tombol skin harus callback");
        };
        assert!(data.len() <= 64, "callback data kepanjangan: {data}");
        assert_eq!(data, "ml:skins:12345678901:12345:mlbb-stalker");

        // Teks fetching skin menyebut waktu tunggu (ID+EN).
        let fetching_id = tf(Lang::Id, "tool.ml_skins_fetching", &["963567685", "12841"]);
        assert!(fetching_id.contains("~1 menit"), "{fetching_id}");
        let fetching_en = tf(Lang::En, "tool.ml_skins_fetching", &["963567685", "12841"]);
        assert!(fetching_en.contains("~1 minute"), "{fetching_en}");

        // Pesan short-circuit: jujur (tidak mengklaim akun tak punya skin),
        // bisa dicoba lagi nanti, dan TIDAK menyebut nama penyedia apa pun
        // (v40; aturan i18n.rs:10). ID+EN.
        let unav_id = tf(
            Lang::Id,
            "tool.ml_skins_unavailable_source",
            &["963567685", "12841"],
        );
        assert!(unav_id.contains("tidak tersedia saat ini"), "{unav_id}");
        assert!(!unav_id.contains("tidak punya skin"), "{unav_id}");
        for banned in ["zapi", "jere", "com1", "isan", "Stalker", "penyedia"] {
            assert!(!unav_id.contains(banned), "{unav_id}");
        }
        let unav_en = tf(
            Lang::En,
            "tool.ml_skins_unavailable_source",
            &["963567685", "12841"],
        );
        assert!(unav_en.contains("isn't available right now"), "{unav_en}");
        for banned in ["zapi", "jere", "com1", "isan", "Stalker", "provider"] {
            assert!(!unav_en.contains(banned), "{unav_en}");
        }

        // Kartu skin: baris ID tidak lagi menampilkan penyedia (v40).
        let id_line_id = tf(Lang::Id, "tool.ml_skins_id_line", &["963567685", "12841"]);
        assert_eq!(id_line_id, "🆔 963567685 (12841)");
        for banned in ["zapi", "Penyedia"] {
            assert!(!id_line_id.contains(banned), "{id_line_id}");
        }
        let id_line_en = tf(Lang::En, "tool.ml_skins_id_line", &["963567685", "12841"]);
        assert_eq!(id_line_en, "🆔 963567685 (12841)");
        assert!(!id_line_en.contains("Provider"), "{id_line_en}");

        // Baris "daftar tidak tersedia" / "jumlah tidak diketahui" juga
        // tidak lagi menyebut penyedia (v40). ID+EN.
        let list_unav_id = t(Lang::Id, "tool.ml_skins_list_unavailable");
        assert!(!list_unav_id.contains("penyedia"), "{list_unav_id}");
        let list_unav_en = t(Lang::En, "tool.ml_skins_list_unavailable");
        assert!(!list_unav_en.contains("provider"), "{list_unav_en}");
        let unknown_id = t(Lang::Id, "tool.ml_skins_unknown");
        assert!(!unknown_id.contains("penyedia"), "{unknown_id}");
        let unknown_en = t(Lang::En, "tool.ml_skins_unknown");
        assert!(!unknown_en.contains("provider"), "{unknown_en}");
    }

    #[test]
    fn mlbb_error_text_distinguishes_not_found_from_upstream_down() {
        // v38: 404 player_not_found → "tidak ditemukan"; 502 upstream_error
        // / 503 mlbb_provider_unavailable → "server game tidak merespons".
        // Kode lain / error biasa → None (caller memakai safe_err).
        let mk = |status: u16, code: &str| -> anyhow::Error {
            tiiezhu::TiiezhuClientError {
                status,
                code: Some(code.into()),
                message: "msg api".into(),
            }
            .into()
        };
        assert_eq!(
            mlbb_error_text(&mk(404, "player_not_found"), Lang::Id).as_deref(),
            Some("Akun MLBB tidak ditemukan. Periksa lagi User ID dan Zone ID-nya.")
        );
        assert_eq!(
            mlbb_error_text(&mk(404, "player_not_found"), Lang::En).as_deref(),
            Some("MLBB account not found. Double-check the User ID and Zone ID.")
        );
        assert_eq!(
            mlbb_error_text(&mk(502, "upstream_error"), Lang::Id).as_deref(),
            Some("Server game tidak merespons sekarang. Coba lagi beberapa saat.")
        );
        assert_eq!(
            mlbb_error_text(&mk(503, "mlbb_provider_unavailable"), Lang::En).as_deref(),
            Some("The game servers are not responding right now. Try again in a bit.")
        );
        assert!(mlbb_error_text(&mk(400, "invalid_input"), Lang::Id).is_none());
        assert!(mlbb_error_text(&mk(429, "upstream_rate_limited"), Lang::Id).is_none());
        assert!(mlbb_error_text(&anyhow::anyhow!("boom"), Lang::Id).is_none());
    }

    #[test]
    fn enka_error_text_distinguishes_not_found_from_upstream_down() {
        // v44: 404 player_not_found → "tidak ditemukan"; 502
        // upstream_error / 504 upstream_timeout → "server game tidak
        // merespons". Kode lain / error biasa → None (caller memakai
        // safe_err). Pesan tidak menyebut penyedia.
        let mk = |status: u16, code: &str| -> anyhow::Error {
            tiiezhu::TiiezhuClientError {
                status,
                code: Some(code.into()),
                message: "msg api".into(),
            }
            .into()
        };
        assert_eq!(
            enka_error_text(&mk(404, "player_not_found"), Lang::Id).as_deref(),
            Some("Akun game tidak ditemukan. Periksa lagi UID-nya.")
        );
        assert_eq!(
            enka_error_text(&mk(404, "player_not_found"), Lang::En).as_deref(),
            Some("Game account not found. Double-check the UID.")
        );
        assert_eq!(
            enka_error_text(&mk(502, "upstream_error"), Lang::Id).as_deref(),
            Some("Server game tidak merespons sekarang. Coba lagi beberapa saat.")
        );
        assert_eq!(
            enka_error_text(&mk(504, "upstream_timeout"), Lang::En).as_deref(),
            Some("The game servers are not responding right now. Try again in a bit.")
        );
        assert!(enka_error_text(&mk(400, "invalid_input"), Lang::Id).is_none());
        assert!(enka_error_text(&mk(429, "upstream_rate_limited"), Lang::Id).is_none());
        assert!(enka_error_text(&anyhow::anyhow!("boom"), Lang::Id).is_none());
        for banned in ["Enka", "enka"] {
            let msg = enka_error_text(&mk(404, "player_not_found"), Lang::Id).unwrap();
            assert!(!msg.contains(banned), "{msg}");
        }
    }

    #[test]
    fn tempmail_addr_prefix_shows_only_first_four_chars() {
        // v44 §2: log hanya boleh membawa 4 karakter pertama alamat.
        assert_eq!(
            tempmail_addr_prefix("a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id"),
            "a1b2…"
        );
        assert_eq!(tempmail_addr_prefix(""), "…");
        let p = tempmail_addr_prefix("a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id");
        assert!(!p.contains("temp.tiiezhu.my.id"), "{p}");
        assert!(!p.contains("a1b2c3d4"), "{p}");
    }

    #[test]
    fn ml_roblox_result_keyboards_carry_detail_buttons_within_64_bytes() {
        // v39: callback skin membawa sumber lookup dasar.
        let kb = stalk_ml_result_kb(Lang::Id, "12345678", "2001", Some("mlbb-stalker"));
        let data: Vec<String> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        assert!(
            data.iter()
                .any(|d| d == "ml:skins:12345678:2001:mlbb-stalker"),
            "{data:?}"
        );
        let kb = stalk_roblox_result_kb(Lang::Id, "builderman");
        let data: Vec<String> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        assert!(
            data.iter().any(|d| d == "rbx:detail:builderman"),
            "{data:?}"
        );
        for d in data {
            assert!(d.len() <= 64, "callback kepanjangan: {d}");
        }
    }

    #[test]
    fn fmt_num_groups_thousands_per_language() {
        assert_eq!(fmt_num(Lang::Id, 1_500_000), "1.500.000");
        assert_eq!(fmt_num(Lang::En, 1_500_000), "1,500,000");
        assert_eq!(fmt_num(Lang::Id, 999), "999");
        assert_eq!(fmt_num(Lang::Id, 0), "0");
    }

    // --- v41: temp mail -----------------------------------------------------

    fn tempmail_test_inbox() -> TempMailInboxResponse {
        TempMailInboxResponse {
            address: "a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id".into(),
            provider: "cloudflare".into(),
            expires_at_wib: "2026-12-10T19:00:00+07:00".into(),
            messages: vec![
                crate::tiiezhu_v14::TempMailMessage {
                    id: "msg-1".into(),
                    from: "noreply@example.com".into(),
                    subject: "Kode verifikasi".into(),
                    date: "2026-12-05T12:00:00+00:00".into(),
                    seen: false,
                    snippet: "Kode verifikasi Anda adalah 482913.".into(),
                    otp: Some("482913".into()),
                    verification_links: vec!["https://example.com/verify?token=abc".into()],
                },
                crate::tiiezhu_v14::TempMailMessage {
                    id: "msg-2".into(),
                    from: "promo@example.com".into(),
                    subject: "Promo akhir tahun".into(),
                    date: "2026-12-05T11:00:00+00:00".into(),
                    seen: true,
                    snippet: "Diskon besar-besaran!".into(),
                    otp: None,
                    verification_links: vec![],
                },
            ],
            cached: false,
        }
    }

    fn tempmail_test_mailbox() -> TempMailbox {
        TempMailbox {
            id: "0123456789abcdef".into(),
            address: "a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id".into(),
            expires_at_wib: "2026-12-10T19:00:00+07:00".into(),
            token: "tm_RAHASIA_TOKEN_JANGAN_TAMPIL".into(),
            created_unix: 1_765_000_000,
        }
    }

    #[test]
    fn tempmail_inbox_format_shows_otp_and_links_as_plain_text() {
        for lang in [Lang::Id, Lang::En] {
            let txt = format_tempmail_inbox(lang, &tempmail_test_inbox());
            // OTP + tautan verifikasi tampil sebagai TEKS (bot tidak mengikutinya).
            assert!(txt.contains("482913"), "{txt}");
            assert!(
                txt.contains("https://example.com/verify?token=abc"),
                "{txt}"
            );
            assert!(txt.contains("Kode verifikasi"), "{txt}");
            assert!(txt.contains("Promo akhir tahun"), "{txt}");
            // Batas aman Telegram.
            assert!(
                txt.chars().count() <= crate::tiiezhu::TELEGRAM_MAX_TEXT_CHARS,
                "{txt}"
            );
        }
    }

    #[test]
    fn tempmail_list_and_created_never_show_the_token() {
        let mb = tempmail_test_mailbox();
        for lang in [Lang::Id, Lang::En] {
            let list = format_tempmail_list(lang, std::slice::from_ref(&mb));
            assert!(list.contains(&mb.address), "{list}");
            assert!(list.contains(&mb.expires_at_wib), "{list}");
            assert!(
                !list.contains(&mb.token),
                "daftar menampilkan token: {list}"
            );

            let created = format_tempmail_created(lang, &mb);
            assert!(created.contains(&mb.address), "{created}");
            assert!(
                !created.contains(&mb.token),
                "kartu baru menampilkan token: {created}"
            );
            // Nama penyedia TIDAK tampil di teks publik (aturan i18n.rs:10).
            for banned in ["mail.tm", "euploading.com", "cloudflare"] {
                assert!(!created.to_ascii_lowercase().contains(banned), "{created}");
                assert!(!list.to_ascii_lowercase().contains(banned), "{list}");
            }
        }
        // v46: teks publik temp-mail menyebut TTL 3 hari (bukan 1 hari) di ID & EN.
        let usage_id = tf(Lang::Id, "tool.tempmail_usage", &["3"]);
        let empty_id = t(Lang::Id, "tool.tempmail_list_empty");
        assert!(
            usage_id.contains("3 hari") && !usage_id.contains("1 hari"),
            "{usage_id}"
        );
        assert!(
            empty_id.contains("3 hari") && !empty_id.contains("1 hari"),
            "{empty_id}"
        );
        let usage_en = tf(Lang::En, "tool.tempmail_usage", &["3"]);
        let empty_en = t(Lang::En, "tool.tempmail_list_empty");
        assert!(
            usage_en.contains("3 days") && !usage_en.contains("1 day"),
            "{usage_en}"
        );
        assert!(
            empty_en.contains("3 days") && !empty_en.contains("1 day"),
            "{empty_en}"
        );
        let upd_id = tf(Lang::Id, "tool.update_text", &["v78"]);
        let upd_en = tf(Lang::En, "tool.update_text", &["v78"]);
        assert!(
            upd_id.contains("v78")
                && upd_id.contains("/tools")
                && upd_id.contains("/email")
                && upd_id.contains("https://t.me/freetools_app_bot")
                && upd_id.contains("91")
                && !upd_id.contains("v68")
                && !upd_id.contains("GRAM")
                && !upd_id.to_ascii_lowercase().contains("stars")
                && !upd_id.to_ascii_lowercase().contains("kristal")
                && !upd_id.to_ascii_lowercase().contains("funstat"),
            "{upd_id}"
        );
        assert!(
            upd_en.contains("v78")
                && upd_en.contains("/tools")
                && upd_en.contains("/email")
                && upd_en.contains("https://t.me/freetools_app_bot")
                && upd_en.contains("91")
                && !upd_en.contains("v68")
                && !upd_en.contains("GRAM")
                && !upd_en.to_ascii_lowercase().contains("stars")
                && !upd_en.to_ascii_lowercase().contains("crystal")
                && !upd_en.to_ascii_lowercase().contains("funstat"),
            "{upd_en}"
        );
    }

    #[test]
    fn tempmail_restore_error_mapping_honest_id_en_and_unknown_generic() {
        let mk = |status: u16, code: &str| -> anyhow::Error {
            tiiezhu::TiiezhuClientError {
                status,
                code: Some(code.into()),
                message: "msg api".into(),
            }
            .into()
        };
        for lang in [Lang::Id, Lang::En] {
            let m400 = tempmail_restore_error_text(&mk(400, "invalid_input"), lang)
                .expect("400 harus dipetakan");
            let m403 = tempmail_restore_error_text(&mk(403, "mailbox_restore_forbidden"), lang)
                .expect("403 mailbox_restore_forbidden harus dipetakan");
            let m409 = tempmail_restore_error_text(&mk(409, "mailbox_still_active"), lang)
                .expect("409 mailbox_still_active harus dipetakan");
            let m429 = tempmail_restore_error_text(&mk(429, "tempmail_rate_limit_exceeded"), lang)
                .expect("429 harus dipetakan");
            assert_ne!(m400, m403);
            assert_ne!(m403, m409);
            assert_ne!(m409, m429);
            // Error tak dikenal / kode lain tetap None (fallback generik safe_err).
            assert!(tempmail_restore_error_text(&mk(403, "other_forbidden"), lang).is_none());
            assert!(tempmail_restore_error_text(&mk(409, "other_conflict"), lang).is_none());
            assert!(tempmail_restore_error_text(&mk(500, "internal_error"), lang).is_none());
            assert!(tempmail_restore_error_text(&mk(404, "mailbox_not_found"), lang).is_none());
            assert!(tempmail_restore_error_text(&anyhow::anyhow!("boom"), lang).is_none());
        }
        // ID dan EN berbeda (terjemahan penuh).
        assert_ne!(
            tempmail_restore_error_text(&mk(400, "invalid_input"), Lang::Id),
            tempmail_restore_error_text(&mk(400, "invalid_input"), Lang::En)
        );
        assert_ne!(
            tempmail_restore_error_text(&mk(403, "mailbox_restore_forbidden"), Lang::Id),
            tempmail_restore_error_text(&mk(403, "mailbox_restore_forbidden"), Lang::En)
        );
        assert_ne!(
            tempmail_restore_error_text(&mk(409, "mailbox_still_active"), Lang::Id),
            tempmail_restore_error_text(&mk(409, "mailbox_still_active"), Lang::En)
        );
    }

    #[test]
    fn tempmail_restore_flow_stores_new_token_for_inbox_delete_and_hides_token() {
        let mut store = crate::tempmail::TempMailStore::in_memory();
        let resp = crate::tiiezhu_v14::TempMailRestoreResponse {
            restored: true,
            address: "a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id".to_string(),
            provider: "cloudflare".to_string(),
            expires_at_wib: "2026-12-17T19:00:00+07:00".to_string(),
            mailbox_token: "tm_restored_secret_token_xyz".to_string(),
            previous_messages_restored: false,
            note: "Mailbox dipulihkan.".to_string(),
        };
        let mb = store_restored_tempmail(&mut store, 42, resp).expect("simpan restore harus ok");
        // Token baru tersimpan di store dan bisa diambil oleh flow inbox & hapus.
        let fetched = store
            .get(42, &mb.id)
            .expect("mailbox hasil restore harus ditemukan lewat id");
        assert_eq!(fetched.address, "a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id");
        assert_eq!(fetched.expires_at_wib, "2026-12-17T19:00:00+07:00");
        assert_eq!(fetched.token, "tm_restored_secret_token_xyz");

        // Pesan sukses ID+EN tampilkan alamat + masa aktif + catatan email lama tidak kembali,
        // tanpa token dan tanpa nama vendor.
        let id_card = format_tempmail_restored(Lang::Id, &mb);
        assert!(id_card.contains(&mb.address), "{id_card}");
        assert!(id_card.contains(&mb.expires_at_wib), "{id_card}");
        assert!(
            id_card.to_ascii_lowercase().contains("tidak kembali"),
            "{id_card}"
        );
        assert!(!id_card.contains(&mb.token), "{id_card}");
        assert!(
            !id_card.to_ascii_lowercase().contains("cloudflare"),
            "{id_card}"
        );

        let en_card = format_tempmail_restored(Lang::En, &mb);
        assert!(en_card.contains(&mb.address), "{en_card}");
        assert!(en_card.contains(&mb.expires_at_wib), "{en_card}");
        assert!(
            en_card.to_ascii_lowercase().contains("do not come back"),
            "{en_card}"
        );
        assert!(!en_card.contains(&mb.token), "{en_card}");
        assert!(
            !en_card.to_ascii_lowercase().contains("cloudflare"),
            "{en_card}"
        );

        // Flow hapus memakai id yang sama dan membersihkan store.
        assert!(store.remove(42, &mb.id).is_some());
        assert!(store.get(42, &mb.id).is_none());
    }

    #[test]
    fn tempmail_error_text_maps_404_and_429() {
        let mk = |status: u16, code: &str| -> anyhow::Error {
            tiiezhu::TiiezhuClientError {
                status,
                code: Some(code.into()),
                message: "msg api".into(),
            }
            .into()
        };
        assert!(tempmail_error_text(&mk(404, "mailbox_not_found"), Lang::Id).is_some());
        assert!(tempmail_error_text(&mk(429, "tempmail_rate_limit_exceeded"), Lang::Id).is_some());
        assert!(tempmail_error_text(&mk(400, "invalid_input"), Lang::Id).is_none());
        assert!(tempmail_error_text(&anyhow::anyhow!("boom"), Lang::Id).is_none());
    }

    #[test]
    fn tempmail_keyboards_use_short_callback_data_within_64_bytes() {
        let mb = tempmail_test_mailbox();
        let kbs = [
            tempmail_list_kb(Lang::Id, std::slice::from_ref(&mb)),
            tempmail_domain_kb(Lang::Id),
            tempmail_card_kb(Lang::Id, &mb.id),
            tempmail_inbox_kb(Lang::Id, &mb.id),
            tempmail_delete_confirm_kb(Lang::Id, &mb.id),
            tempmail_restore_prompt_kb(Lang::Id),
        ];
        for kb in kbs {
            for btn in kb.inline_keyboard.iter().flatten() {
                let teloxide::types::InlineKeyboardButtonKind::CallbackData(d) = &btn.kind else {
                    continue;
                };
                assert!(d.len() <= 64, "callback temp mail kepanjangan: {d}");
                assert!(
                    !d.contains(&mb.token),
                    "callback temp mail memuat token: {d}"
                );
            }
        }
        // Keyboard daftar menyertakan tombol pulihkan (`tm:r`).
        let list_data: Vec<String> = tempmail_list_kb(Lang::Id, std::slice::from_ref(&mb))
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        assert!(list_data.iter().any(|d| d == "tm:r"), "{list_data:?}");
        // Callback inbox/delete memakai id pendek, bukan alamat/token.
        let inbox_kb = tempmail_inbox_kb(Lang::Id, &mb.id);
        let data: Vec<String> = inbox_kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        assert!(
            data.iter().any(|d| d == "tm:i:0123456789abcdef"),
            "{data:?}"
        );
        assert!(
            data.iter().any(|d| d == "tm:d:0123456789abcdef"),
            "{data:?}"
        );
    }

    #[test]
    fn tempmail_domain_picker_callbacks_and_restore_texts_cover_both_domains() {
        assert_eq!(
            parse_tempmail_domain_callback("n:temp.tiiezhu.my.id"),
            Some("temp.tiiezhu.my.id")
        );
        assert_eq!(
            parse_tempmail_domain_callback("n:tiiezhu.web.id"),
            Some("tiiezhu.web.id")
        );
        for bad in [
            "n",
            "n:",
            "n:example.com",
            "n:sub.tiiezhu.web.id",
            "x:tiiezhu.web.id",
        ] {
            assert_eq!(parse_tempmail_domain_callback(bad), None, "bad={bad}");
        }

        let kb = tempmail_domain_kb(Lang::Id);
        let buttons: Vec<(String, String)> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => {
                    Some((b.text.clone(), d.clone()))
                }
                _ => None,
            })
            .collect();
        assert!(buttons.iter().any(
            |(lbl, cb)| lbl.contains("@temp.tiiezhu.my.id") && cb == "tm:n:temp.tiiezhu.my.id"
        ));
        assert!(buttons
            .iter()
            .any(|(lbl, cb)| lbl.contains("@tiiezhu.web.id") && cb == "tm:n:tiiezhu.web.id"));

        for lang in [Lang::Id, Lang::En] {
            for key in [
                "tool.tempmail_restore_prompt",
                "tool.tempmail_restore_invalid",
            ] {
                let text = t(lang, key);
                assert!(text.contains("@temp.tiiezhu.my.id"), "{key}: {text}");
                assert!(text.contains("@tiiezhu.web.id"), "{key}: {text}");
                assert!(
                    !text.to_ascii_lowercase().contains("cloudflare"),
                    "{key}: {text}"
                );
            }
        }
    }

    #[test]
    fn v45_arg_parsers_timpateks_welcome_audiosticker() {
        // TimpaTeks: URL + teks atas|bawah; balas foto hanya teks atas|bawah.
        let (bg, txt) =
            parse_timpateks_args("https://example.com/bg.png HALO|DUNIA", false).unwrap();
        assert_eq!(bg.as_deref(), Some("https://example.com/bg.png"));
        assert_eq!(txt, "HALO|DUNIA");
        assert!(parse_timpateks_args("https://example.com/bg.png TANPA_PIPA", false).is_err());
        let (bg_photo, txt_photo) = parse_timpateks_args("ATAS|BAWAH", true).unwrap();
        assert!(bg_photo.is_none());
        assert_eq!(txt_photo, "ATAS|BAWAH");
        assert!(parse_timpateks_args("ATAS", true).is_err());

        // Welcome: nama | grup | url-avatar; balas foto: nama | grup.
        let (u, g, a) =
            parse_welcome_args("Budi | Grup Coding | https://example.com/a.png", false).unwrap();
        assert_eq!(u, "Budi");
        assert_eq!(g, "Grup Coding");
        assert_eq!(a.as_deref(), Some("https://example.com/a.png"));
        assert!(parse_welcome_args("Budi | Grup", false).is_err());
        let (u2, g2, a2) = parse_welcome_args("Budi | Grup Coding", true).unwrap();
        assert_eq!(u2, "Budi");
        assert_eq!(g2, "Grup Coding");
        assert!(a2.is_none());

        // AudioSticker: pemisah pipa & spasi, dengan default pack/author.
        let (m, au, p, auth) = parse_audiosticker_args(
            "https://example.com/i.png | https://example.com/a.mp3 | MyPack | Budi",
        )
        .unwrap();
        assert_eq!(m, "https://example.com/i.png");
        assert_eq!(au, "https://example.com/a.mp3");
        assert_eq!(p, "MyPack");
        assert_eq!(auth, "Budi");
        let (_, _, p_def, auth_def) =
            parse_audiosticker_args("https://example.com/i.png https://example.com/a.mp3").unwrap();
        assert_eq!(p_def, "Free Tools");
        assert_eq!(auth_def, "Free Tools");
        assert!(parse_audiosticker_args("https://example.com/only-one.png").is_err());
    }

    #[test]
    fn v45_error_mapper_scrubs_vendor_names_and_env_vars() {
        let vendor_err =
            anyhow::anyhow!("Jere: PicsArt gagal membaca SniffSlop dari jerexd.my.id (WeAreDevs)");
        for lang in [Lang::Id, Lang::En] {
            let mapped = map_v131_err(lang, &vendor_err).to_ascii_lowercase();
            for bad in ["jere", "jerexd", "picsart", "sniffslop", "wearedevs"] {
                assert!(!mapped.contains(bad), "vendor bocor ({bad}): {mapped}");
            }
            let env_err = anyhow::anyhow!("TIIEZHU_API_KEY belum dikonfigurasi");
            let env_mapped = map_v131_err(lang, &env_err).to_ascii_lowercase();
            assert!(!env_mapped.contains("tiiezhu_api_key"), "{env_mapped}");
        }
    }

    #[test]
    fn v45_card_formatters_respect_telegram_4096_limit() {
        let huge = "A".repeat(6000);
        let slop = CekAiSlopResult {
            url: "https://example.com".into(),
            title: Some(huge.clone()),
            score_text: Some("88".into()),
            verdict: Some(huge.clone()),
            details: vec![huge.clone(), huge.clone()],
        };
        let gs = GoogleSearchResult {
            summary: Some(huge.clone()),
            items: (0..8)
                .map(|i| tiiezhu_v14::GoogleSearchItem {
                    title: format!("Result {i} {huge}"),
                    url: format!("https://example.com/{i}"),
                    snippet: Some(huge.clone()),
                })
                .collect(),
        };
        for lang in [Lang::Id, Lang::En] {
            assert!(format_cekaislop_card(lang, &slop).chars().count() <= 4096);
            assert!(format_google_search_card(lang, "test", &gs).chars().count() <= 4096);
        }
    }

    fn test_chat_full_info(json: &str) -> ChatFullInfo {
        serde_json::from_str(json).expect("valid ChatFullInfo fixture JSON")
    }

    #[test]
    fn v47_cekid_parse_arg_accepts_valid_and_rejects_invalid() {
        assert_eq!(parse_cekid_arg("123456789"), Some(ChatId(123456789)));
        assert_eq!(parse_cekid_arg("12345"), Some(ChatId(12345)));
        assert_eq!(
            parse_cekid_arg("-1001234567890"),
            Some(ChatId(-1001234567890))
        );
        assert_eq!(parse_cekid_arg("-12345"), Some(ChatId(-12345)));
        assert_eq!(
            parse_cekid_arg("9223372036854775807"),
            Some(ChatId(i64::MAX))
        );
        assert_eq!(
            parse_cekid_arg("-9223372036854775808"),
            Some(ChatId(i64::MIN))
        );

        for bad in [
            "",
            "   ",
            "1234",
            "-1234",
            "00000",
            "-00000",
            "12345678901234567890",
            "9999999999999999999",
            "@username",
            "t.me/username",
            "https://t.me/username",
            "abc12345",
            "12345abc",
            "+123456789",
            "--1001234567890",
            "123456789 12345",
            "123456789  12345",
        ] {
            assert_eq!(parse_cekid_arg(bad), None, "harus ditolak: {bad:?}");
        }
    }

    #[test]
    fn v47_cekid_format_all_four_entity_types_with_and_without_username() {
        let base_tail = r#","max_reaction_count":11,"accepted_gift_types":{"unlimited_gifts":false,"limited_gifts":false,"unique_gifts":false,"premium_subscription":false}}"#;

        let user_with = test_chat_full_info(&format!(
            r#"{{"id":123456789,"type":"private","first_name":"Budi","last_name":"Santoso","username":"budisantoso"{base_tail}"#
        ));
        let user_without = test_chat_full_info(&format!(
            r#"{{"id":5099886833,"type":"private","first_name":"Ani"{base_tail}"#
        ));
        let group = test_chat_full_info(&format!(
            r#"{{"id":-987654321,"type":"group","title":"Grup Lama"{base_tail}"#
        ));
        let supergroup_with = test_chat_full_info(&format!(
            r#"{{"id":-1001112223334,"type":"supergroup","title":"Diskusi Publik","username":"diskusipublik"{base_tail}"#
        ));
        let supergroup_without = test_chat_full_info(&format!(
            r#"{{"id":-1001112223335,"type":"supergroup","title":"Diskusi Privat"{base_tail}"#
        ));
        let channel_with = test_chat_full_info(&format!(
            r#"{{"id":-1002223334445,"type":"channel","title":"Info Resmi","username":"inforesmi"{base_tail}"#
        ));
        let channel_without = test_chat_full_info(&format!(
            r#"{{"id":-1002223334446,"type":"channel","title":"Catatan Privat"{base_tail}"#
        ));

        for lang in [Lang::Id, Lang::En] {
            let u_with = format_cekid_result(&user_with, lang);
            assert!(
                u_with.contains(if lang == Lang::Id { "Pengguna" } else { "User" }),
                "{u_with}"
            );
            assert!(u_with.contains("Budi Santoso"), "{u_with}");
            assert!(u_with.contains("@budisantoso"), "{u_with}");
            assert!(u_with.contains("t.me/budisantoso"), "{u_with}");
            assert!(u_with.contains("123456789"), "{u_with}");

            let u_no = format_cekid_result(&user_without, lang);
            assert!(u_no.contains("Ani"), "{u_no}");
            assert!(u_no.contains("5099886833"), "{u_no}");
            assert!(!u_no.contains("t.me/"), "jangan mengarang tautan: {u_no}");
            assert!(!u_no.contains('@'), "{u_no}");

            let g = format_cekid_result(&group, lang);
            assert!(
                g.contains(if lang == Lang::Id { "Grup" } else { "Group" }),
                "{g}"
            );
            assert!(g.contains("Grup Lama"), "{g}");
            assert!(g.contains("-987654321"), "{g}");
            assert!(!g.contains("t.me/"), "{g}");

            let sg_w = format_cekid_result(&supergroup_with, lang);
            assert!(
                sg_w.contains(if lang == Lang::Id {
                    "Supergrup"
                } else {
                    "Supergroup"
                }),
                "{sg_w}"
            );
            assert!(sg_w.contains("Diskusi Publik"), "{sg_w}");
            assert!(sg_w.contains("@diskusipublik"), "{sg_w}");
            assert!(sg_w.contains("t.me/diskusipublik"), "{sg_w}");
            assert!(sg_w.contains("-1001112223334"), "{sg_w}");

            let sg_no = format_cekid_result(&supergroup_without, lang);
            assert!(sg_no.contains("Diskusi Privat"), "{sg_no}");
            assert!(sg_no.contains("-1001112223335"), "{sg_no}");
            assert!(!sg_no.contains("t.me/"), "{sg_no}");

            let ch_w = format_cekid_result(&channel_with, lang);
            assert!(ch_w.contains("Channel"), "{ch_w}");
            assert!(ch_w.contains("Info Resmi"), "{ch_w}");
            assert!(ch_w.contains("@inforesmi"), "{ch_w}");
            assert!(ch_w.contains("t.me/inforesmi"), "{ch_w}");
            assert!(ch_w.contains("-1002223334445"), "{ch_w}");

            let ch_no = format_cekid_result(&channel_without, lang);
            assert!(ch_no.contains("Channel"), "{ch_no}");
            assert!(ch_no.contains("Catatan Privat"), "{ch_no}");
            assert!(ch_no.contains("-1002223334446"), "{ch_no}");
            assert!(!ch_no.contains("t.me/"), "{ch_no}");
        }

        // Nama/judul panjang dipotong wajar (<= 4096 batas Telegram).
        let huge = "X".repeat(500);
        let long_ch = test_chat_full_info(&format!(
            r#"{{"id":-1003334445556,"type":"channel","title":"{huge}"{base_tail}"#
        ));
        let rendered = format_cekid_result(&long_ch, Lang::Id);
        assert!(rendered.chars().count() <= 4096);
        assert!(!rendered.contains(&huge));
    }

    #[test]
    fn v47_cekid_error_path_is_honest_and_hides_raw_telegram_error() {
        for lang in [Lang::Id, Lang::En] {
            let reply = format_cekid_outcome::<&str>(
                Err("ApiError::ChatNotFound (400 Bad Request: chat not found)"),
                lang,
            );
            let lower = reply.to_ascii_lowercase();
            assert!(
                lower.contains("berinteraksi") || lower.contains("interacted"),
                "pesan gagal harus jujur menjelaskan batas Telegram: {reply}"
            );
            for raw in ["400", "bad request", "apierror", "chat not found"] {
                assert!(
                    !lower.contains(raw),
                    "detail error mentah Telegram bocor ({raw}): {reply}"
                );
            }
        }
    }

    #[test]
    fn v48_cekid_picker_button_placement_labels_and_back_row() {
        use teloxide::types::InlineKeyboardButtonKind;

        for (lang, expected_label) in [
            (Lang::Id, "🆔 Cari ID Telegram"),
            (Lang::En, "🆔 Find Telegram ID"),
        ] {
            let kb = stalk_social_picker_kb(lang);
            let rows = &kb.inline_keyboard;
            // Baris ketiga dari belakang adalah tombol cekid (di bawah IG
            // Story, di atas tombol grup Telegram Checker, sebelum navigasi
            // kembali). v50 menambah baris Checker di bawah cekid.
            assert!(rows.len() >= 4, "picker minimal 4 baris: {}", rows.len());
            let igstory_row = &rows[rows.len() - 4];
            let cekid_row = &rows[rows.len() - 3];
            let checker_row = &rows[rows.len() - 2];
            let nav_row = &rows[rows.len() - 1];

            assert_eq!(igstory_row.len(), 1);
            assert_eq!(
                igstory_row[0].kind,
                InlineKeyboardButtonKind::CallbackData("menu:igstory".into())
            );

            assert_eq!(cekid_row.len(), 1);
            assert_eq!(cekid_row[0].text, expected_label);
            assert_eq!(
                cekid_row[0].kind,
                InlineKeyboardButtonKind::CallbackData("menu:cekid".into())
            );
            assert!("menu:cekid".len() <= 64);

            // Baris grup Telegram Checker (v50) tepat di bawah cekid.
            assert_eq!(checker_row.len(), 1);
            assert_eq!(checker_row[0].text, "🔎 Telegram Checker");
            assert_eq!(
                checker_row[0].kind,
                InlineKeyboardButtonKind::CallbackData("menu:checker".into())
            );

            // Baris navigasi kembali ke grup Game & Profil (v51 — dulu
            // "Halaman 2") + beranda tetap utuh di paling bawah.
            assert_eq!(nav_row.len(), 2);
            assert_eq!(
                nav_row[0].kind,
                InlineKeyboardButtonKind::CallbackData("menu:g:game".into())
            );
            assert_eq!(
                nav_row[1].kind,
                InlineKeyboardButtonKind::CallbackData("menu:p1".into())
            );
        }
    }

    #[tokio::test]
    async fn v48_cekid_shared_lookup_valid_invalid_and_unknown_paths() {
        let base_tail = r#","max_reaction_count":11,"accepted_gift_types":{"unlimited_gifts":false,"limited_gifts":false,"unique_gifts":false,"premium_subscription":false}}"#;
        let user_info = test_chat_full_info(&format!(
            r#"{{"id":123456789,"type":"private","first_name":"Budi","username":"budisantoso"{base_tail}"#
        ));

        for lang in [Lang::Id, Lang::En] {
            // 1. ID valid -> lookup dipanggil dengan ChatId yang tepat & hasil dirender.
            let mut seen_id = None;
            let info_clone = user_info.clone();
            let ok_reply = resolve_cekid_reply(" 123456789 ", lang, |id| {
                seen_id = Some(id);
                async move { Ok::<ChatFullInfo, &'static str>(info_clone) }
            })
            .await;
            assert_eq!(seen_id, Some(ChatId(123456789)));
            assert!(ok_reply.contains("@budisantoso"), "{ok_reply}");
            assert!(ok_reply.contains("123456789"), "{ok_reply}");

            // 2. Input tidak valid -> teks cara pakai cekid.usage & lookup TIDAK dipanggil.
            let mut called = false;
            let bad_reply = resolve_cekid_reply("@bukan_angka", lang, |_id| {
                called = true;
                async { Err::<ChatFullInfo, &'static str>("should not run") }
            })
            .await;
            assert!(!called, "input tidak valid tidak boleh memanggil getChat");
            assert_eq!(bad_reply, t(lang, "cekid.usage"));

            // 3. ID asing / error Telegram -> pesan gagal jujur tanpa detail error mentah.
            let err_reply = resolve_cekid_reply("-1001234567890", lang, |id| async move {
                assert_eq!(id, ChatId(-1001234567890));
                Err::<ChatFullInfo, &'static str>("400 Bad Request: chat not found")
            })
            .await;
            assert_eq!(err_reply, t(lang, "cekid.not_found"));
            assert!(!err_reply.to_ascii_lowercase().contains("bad request"));
        }
    }

    #[test]
    fn v48_cekid_short_descriptions_are_consistent_id_and_en() {
        assert!(t(Lang::Id, "help.p2")
            .contains("• /cekid <id> — Cari username/grup/channel dari ID Telegram"));
        assert!(t(Lang::En, "help.p2")
            .contains("• /cekid <id> — Look up a username/group/channel from a Telegram ID"));
    }

    #[test]
    fn v49_is_yandex_result_url_rejects_empty_and_captcha_and_accepts_real_results() {
        // Ditolak: halaman kosong (bug v48 screenshot), query kosong/pelacakan, captcha, host asing, non-HTTPS.
        for bad in [
            "https://yandex.com/images/search",
            "https://yandex.com/images/search?",
            "https://yandex.com/images/search/",
            "https://yandex.com/images/search?from=tabbar&source=collections",
            "https://yandex.com/images/search?text=",
            "https://yandex.com/images/search?text=kucing",
            "https://yandex.com/images/search?cbir_id=",
            "https://yandex.com/images/search?cbir_id=%20%20",
            "https://yandex.com/images/search?rpt=imageview",
            "https://yandex.com/images/search?rpt=imageview&url=",
            "https://yandex.com/images/search?rpt=imageview&url=not-a-url",
            "https://yandex.com/showcaptcha?cc=1&retpath=https%3A%2F%2Fyandex.com%2Fimages%2Fsearch%3Fcbir_id%3D123%2Fabc",
            "https://yandex.com/images/search?showcaptcha=1&cbir_id=123/abc",
            "https://yandex.com/images/search?checkcaptcha=1&cbir_id=123/abc",
            "https://yandex.com/images/search?SHOWCAPTCHA=1&cbir_id=123/abc",
            "https://evil.example/yandex.com/images/search?cbir_id=123/abc&rpt=imageview",
            "http://yandex.com/images/search?cbir_id=123/abc&rpt=imageview",
            "not a url",
            "",
        ] {
            assert!(
                !is_yandex_result_url(bad),
                "URL Yandex palsu/kosong/captcha wajib ditolak: {bad}"
            );
        }

        // Diterima: URL hasil pencarian gambar balik Yandex CBIR asli.
        for good in [
            "https://yandex.com/images/search?rpt=imageview&cbir_id=4866601%2FhtdoPPMQSTkw5k0YCrsyYw9454&cbir_page=similar",
            "https://yandex.com/images/search?cbir_id=4866601/abc123XYZ",
            "https://yandex.com/images/search?rpt=imageview&url=https%3A%2F%2Favatars.mds.yandex.net%2Fget-images-cbir%2F123%2Fabc%2Forig",
            "https://yandex.ru/images/search?rpt=imageview&img_url=https%3A%2F%2Fexample.com%2Fpic.jpg",
            "https://www.yandex.com/images/search?rpt=imageview&cbir_id=99/token",
        ] {
            assert!(
                is_yandex_result_url(good),
                "URL hasil Yandex CBIR yang sah wajib diterima: {good}"
            );
        }
    }

    #[tokio::test]
    async fn v49_yandex_search_mock_rejects_empty_redirect_captcha_and_http_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let resp = if first.contains("/empty") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    } else if first.contains("/captcha") {
                        "HTTP/1.1 302 Found\r\nLocation: /showcaptcha?cc=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else if first.contains("/showcaptcha") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ncaptcha"
                    } else {
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 3\r\nConnection: close\r\n\r\nerr"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let http = crate::tools::build_http_client().unwrap();
        let sample = b"\xFF\xD8\xFF\xE0dummyjpg";

        assert_eq!(
            yandex_search_at(&http, &format!("http://{addr}/empty"), sample, "image/jpeg").await,
            None,
            "HTTP 200 tanpa URL hasil Yandex valid wajib jadi None"
        );
        assert_eq!(
            yandex_search_at(
                &http,
                &format!("http://{addr}/captcha"),
                sample,
                "image/jpeg"
            )
            .await,
            None,
            "Redirect ke showcaptcha wajib jadi None"
        );
        assert_eq!(
            yandex_search_at(
                &http,
                &format!("http://{addr}/err503"),
                sample,
                "image/jpeg"
            )
            .await,
            None,
            "HTTP error status wajib jadi None"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn v49_saucenao_search_mock_covers_filtering_limits_errors_and_invalid_json() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.contains("/ok-mixed") {
                        // Pastikan parameter query & field multipart terkirim benar.
                        assert!(first.contains("output_type=2"), "{first}");
                        assert!(first.contains("api_key=dummy_test_key"), "{first}");
                        assert!(first.contains("db=999"), "{first}");
                        assert!(first.contains("numres=5"), "{first}");
                        assert!(req.contains("name=\"file\""), "{req}");
                        (
                            "200 OK",
                            r#"{
                                "header": {"status": 0, "results_returned": 5},
                                "results": [
                                    {"header": {"similarity": "94.60"}, "data": {"title": "Artwork Satu", "ext_urls": ["https://pixiv.net/artworks/111"]}},
                                    {"header": {"similarity": "81.20"}, "data": {"creator": "Artist Dua", "ext_urls": []}},
                                    {"header": {"similarity": "60.00"}, "data": {"title": "", "ext_urls": ["https://danbooru.donmai.us/posts/333"]}},
                                    {"header": {"similarity": "75.00"}, "data": {"title": "Keempat Terpotong", "ext_urls": ["https://example.com/4"]}},
                                    {"header": {"similarity": "59.99"}, "data": {"title": "Di Bawah Batas", "ext_urls": ["https://example.com/5"]}}
                                ]
                            }"#,
                        )
                    } else if first.contains("/below-threshold") {
                        (
                            "200 OK",
                            r#"{
                                "header": {"status": 0, "results_returned": 1},
                                "results": [
                                    {"header": {"similarity": "42.10"}, "data": {"title": "Lemah", "ext_urls": ["https://example.com/weak"]}}
                                ]
                            }"#,
                        )
                    } else if first.contains("/api-status-err") {
                        (
                            "200 OK",
                            r#"{"header": {"status": -1, "message": "Invalid API Key"}, "results": []}"#,
                        )
                    } else if first.contains("/invalid-json") {
                        ("200 OK", "<html>not json</html>")
                    } else if first.contains("/missing-results") {
                        ("200 OK", r#"{"header": {"status": 0}}"#)
                    } else {
                        (
                            "403 Forbidden",
                            r#"{"header": {"status": -1, "message": "The anonymous account type does not permit API usage."}}"#,
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let http = crate::tools::build_http_client().unwrap();
        let sample = b"\xFF\xD8\xFF\xE0dummyjpg";

        // 1. Sukses: saring <60%, maks 3 hasil, ext_urls kosong tanpa " - ", fallback title -> creator -> "tanpa judul".
        let hits = saucenao_search_at(
            &http,
            &format!("http://{addr}/ok-mixed"),
            "dummy_test_key",
            sample,
            "image/jpeg",
        )
        .await
        .expect("respons sukses harus mengembalikan Some");
        assert_eq!(
            hits,
            vec![
                "Artwork Satu (95%) - https://pixiv.net/artworks/111",
                "Artist Dua (81%)",
                "tanpa judul (60%) - https://danbooru.donmai.us/posts/333",
            ]
        );

        // 2. Semua hasil <60% -> Some(vec![]) (memicu tool.cekgambar_not_found).
        let empty = saucenao_search_at(
            &http,
            &format!("http://{addr}/below-threshold"),
            "dummy_test_key",
            sample,
            "image/jpeg",
        )
        .await;
        assert_eq!(empty, Some(vec![]));

        // 3. HTTP 200 dengan header.status < 0 -> None (memicu fallback Yandex).
        let api_err = saucenao_search_at(
            &http,
            &format!("http://{addr}/api-status-err"),
            "dummy_test_key",
            sample,
            "image/jpeg",
        )
        .await;
        assert_eq!(api_err, None);

        // 4. HTTP status error (403) -> None.
        let http_err = saucenao_search_at(
            &http,
            &format!("http://{addr}/http-403"),
            "dummy_test_key",
            sample,
            "image/jpeg",
        )
        .await;
        assert_eq!(http_err, None);

        // 5. JSON tidak valid -> None.
        let bad_json = saucenao_search_at(
            &http,
            &format!("http://{addr}/invalid-json"),
            "dummy_test_key",
            sample,
            "image/jpeg",
        )
        .await;
        assert_eq!(bad_json, None);

        // 6. Array results hilang -> None.
        let missing_results = saucenao_search_at(
            &http,
            &format!("http://{addr}/missing-results"),
            "dummy_test_key",
            sample,
            "image/jpeg",
        )
        .await;
        assert_eq!(missing_results, None);

        srv.abort();
    }

    #[tokio::test]
    async fn v67_cekgambar_saucenao_fallback_and_safe_warn_logging() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tracing::instrument::WithSubscriber as _;

        #[derive(Clone, Default)]
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
            type Writer = BufWriter;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, body) = if first.contains("/saucenao-403") {
                        (
                            "403 Forbidden",
                            r#"{"header":{"status":-1,"message":"The anonymous account type does not permit API usage."}}"#,
                        )
                    } else if first.contains("/saucenao-empty") {
                        ("200 OK", r#"{"header":{"status":0},"results":[]}"#)
                    } else {
                        ("503 Service Unavailable", "err")
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let http = crate::tools::build_http_client().unwrap();
        let sample = b"\xFF\xD8\xFF\xE0dummyjpg";
        let secret_key = "saucenao_secret_key_never_logged_0123456789";
        let endpoint_403 = format!("http://{addr}/saucenao-403");
        let yandex_url = "https://yandex.com/images/search?rpt=imageview&cbir_id=4866601/abc";

        let log_buf = BufWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(log_buf.clone())
            .finish();

        // SauceNAO 403 + Yandex succeeds -> fallback link returned and failure logged without secret/URL.
        let calls_ok = Arc::new(AtomicUsize::new(0));
        let calls_ok_cb = calls_ok.clone();
        let out_fallback = resolve_cekgambar(
            &http,
            &endpoint_403,
            Some(secret_key),
            sample,
            "image/jpeg",
            Lang::Id,
            || async move {
                calls_ok_cb.fetch_add(1, Ordering::SeqCst);
                Some(yandex_url.to_string())
            },
        )
        .with_subscriber(subscriber)
        .await;
        assert_eq!(calls_ok.load(Ordering::SeqCst), 1);
        assert_eq!(
            out_fallback,
            tf(Lang::Id, "tool.cekgambar_fallback", &[yandex_url])
        );

        let logs = String::from_utf8_lossy(&log_buf.0.lock().unwrap()).to_string();
        assert!(logs.contains("403"), "{logs}");
        assert!(logs.contains("-1"), "{logs}");
        assert!(
            logs.contains("The anonymous account type does not permit API usage."),
            "{logs}"
        );
        assert!(!logs.contains(secret_key), "api_key leaked in logs: {logs}");
        assert!(!logs.contains("api_key="), "query param leaked: {logs}");
        assert!(!logs.contains(&endpoint_403), "URL leaked in logs: {logs}");

        // SauceNAO 403 + Yandex fails -> unavailable.
        let calls_fail = Arc::new(AtomicUsize::new(0));
        let calls_fail_cb = calls_fail.clone();
        let http_yandex = http.clone();
        let yandex_err_ep = format!("http://{addr}/yandex-503");
        let out_unavail = resolve_cekgambar(
            &http,
            &endpoint_403,
            Some(secret_key),
            sample,
            "image/jpeg",
            Lang::En,
            || async move {
                calls_fail_cb.fetch_add(1, Ordering::SeqCst);
                yandex_search_at(&http_yandex, &yandex_err_ep, sample, "image/jpeg").await
            },
        )
        .await;
        assert_eq!(calls_fail.load(Ordering::SeqCst), 1);
        assert_eq!(out_unavail, t(Lang::En, "tool.cekgambar_unavailable"));

        // SauceNAO 200 with empty results -> not_found without calling Yandex.
        let calls_empty = Arc::new(AtomicUsize::new(0));
        let calls_empty_cb = calls_empty.clone();
        let out_not_found = resolve_cekgambar(
            &http,
            &format!("http://{addr}/saucenao-empty"),
            Some(secret_key),
            sample,
            "image/jpeg",
            Lang::Id,
            || async move {
                calls_empty_cb.fetch_add(1, Ordering::SeqCst);
                Some(yandex_url.to_string())
            },
        )
        .await;
        assert_eq!(calls_empty.load(Ordering::SeqCst), 0);
        assert_eq!(out_not_found, t(Lang::Id, "tool.cekgambar_not_found"));

        srv.abort();
    }

    #[test]
    fn tools_parse_all_subcommands_and_errors() {
        assert_eq!(parse_tools_args(""), Ok(ToolsCmd::Help));
        assert_eq!(parse_tools_args("   "), Ok(ToolsCmd::Help));
        assert_eq!(parse_tools_args("help"), Ok(ToolsCmd::Help));

        assert_eq!(parse_tools_args("uuid"), Ok(ToolsCmd::Uuid { count: None }));
        assert_eq!(
            parse_tools_args("uuid 5"),
            Ok(ToolsCmd::Uuid { count: Some(5) })
        );
        assert_eq!(parse_tools_args("uuid 0"), Err("tools.usage_uuid"));
        assert_eq!(parse_tools_args("uuid 21"), Err("tools.usage_uuid"));
        assert_eq!(parse_tools_args("uuid abc"), Err("tools.usage_uuid"));

        assert_eq!(
            parse_tools_args("password"),
            Ok(ToolsCmd::Password {
                length: None,
                symbols: None
            })
        );
        assert_eq!(
            parse_tools_args("password 24 nosimbol"),
            Ok(ToolsCmd::Password {
                length: Some(24),
                symbols: Some(false)
            })
        );
        assert_eq!(
            parse_tools_args("password 16 symbols"),
            Ok(ToolsCmd::Password {
                length: Some(16),
                symbols: Some(true)
            })
        );
        assert_eq!(
            parse_tools_args("password nosymbols"),
            Ok(ToolsCmd::Password {
                length: None,
                symbols: Some(false)
            })
        );
        assert_eq!(parse_tools_args("password 4"), Err("tools.usage_password"));
        assert_eq!(
            parse_tools_args("password 129"),
            Err("tools.usage_password")
        );
        assert_eq!(
            parse_tools_args("password 16 maybe"),
            Err("tools.usage_password")
        );

        assert_eq!(
            parse_tools_args("hash halo dunia"),
            Ok(ToolsCmd::Hash {
                text: "halo dunia".into()
            })
        );
        assert_eq!(parse_tools_args("hash"), Err("tools.usage_hash"));

        assert_eq!(
            parse_tools_args("encode BASE64 Halo dunia"),
            Ok(ToolsCmd::Encode {
                mode: "base64",
                text: "Halo dunia".into()
            })
        );
        assert_eq!(
            parse_tools_args("decode hex 68616c6f"),
            Ok(ToolsCmd::Decode {
                mode: "hex",
                text: "68616c6f".into()
            })
        );
        assert_eq!(
            parse_tools_args("encode rot13 abc"),
            Err("tools.usage_encode")
        );
        assert_eq!(parse_tools_args("decode url"), Err("tools.usage_decode"));

        assert_eq!(
            parse_tools_args("timestamp"),
            Ok(ToolsCmd::Timestamp {
                unix: None,
                iso: None
            })
        );
        assert_eq!(
            parse_tools_args("timestamp 1797768000"),
            Ok(ToolsCmd::Timestamp {
                unix: Some("1797768000".into()),
                iso: None
            })
        );
        assert_eq!(
            parse_tools_args("timestamp 2026-12-20T12:00:00Z"),
            Ok(ToolsCmd::Timestamp {
                unix: None,
                iso: Some("2026-12-20T12:00:00Z".into())
            })
        );

        assert_eq!(
            parse_tools_args("text slug Halo Dunia!"),
            Ok(ToolsCmd::Text {
                mode: "slug",
                text: "Halo Dunia!".into()
            })
        );
        assert_eq!(parse_tools_args("text bad hi"), Err("tools.usage_text"));
        assert_eq!(parse_tools_args("text camel"), Err("tools.usage_text"));

        assert_eq!(
            parse_tools_args("json {\n  \"id\": 123456789\n}"),
            Ok(ToolsCmd::Json {
                text: "{\n  \"id\": 123456789\n}".into()
            })
        );
        assert_eq!(parse_tools_args("json"), Err("tools.usage_json"));

        assert_eq!(
            parse_tools_args("color #0F766E"),
            Ok(ToolsCmd::Color {
                hex: "#0F766E".into()
            })
        );
        assert_eq!(parse_tools_args("color"), Err("tools.usage_color"));
        assert_eq!(
            parse_tools_args("color #0F766E extra"),
            Err("tools.usage_color")
        );

        assert_eq!(parse_tools_args("unknown foo"), Err("tools.unknown_sub"));
    }

    #[test]
    fn tools_format_all_subcommands_from_contract_json() {
        let uuid_res: UtilUuidResponse = serde_json::from_value(serde_json::json!({
            "version": 4,
            "count": 2,
            "uuids": [
                "550e8400-e29b-41d4-a716-446655440000",
                "6ba7b810-9dad-11d1-80b4-00c04fd430c8"
            ]
        }))
        .unwrap();
        let uuid_out = format_tools_uuid(Lang::Id, &uuid_res);
        assert!(uuid_out.contains("UUID v4 (2)"));
        assert!(uuid_out.contains("550e8400-e29b-41d4-a716-446655440000"));
        assert!(uuid_out.contains("6ba7b810-9dad-11d1-80b4-00c04fd430c8"));

        let pw_res: UtilPasswordResponse = serde_json::from_value(serde_json::json!({
            "password": "K9!mP2@xQ7#vL4$n",
            "length": 16,
            "symbols": true,
            "charset_size": 85,
            "entropy_bits": 102.55,
            "strength": "very_strong"
        }))
        .unwrap();
        assert!(!format!("{pw_res:?}").contains("K9!mP2@xQ7#vL4$n"));
        let pw_id = format_tools_password(Lang::Id, &pw_res);
        let pw_en = format_tools_password(Lang::En, &pw_res);
        assert!(pw_id.contains("K9!mP2@xQ7#vL4$n") && pw_id.contains("102.55"));
        assert!(pw_id.contains("Sangat kuat") && pw_en.contains("Very strong"));

        let hash_res: UtilHashResponse = serde_json::from_value(serde_json::json!({
            "input_bytes": 5,
            "sha256": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
            "sha512": "9b71d224bd62f3785d96d46ad3ea3d73319bfbc2890caadae2dff72519673ca7"
        }))
        .unwrap();
        let hash_out = format_tools_hash(Lang::Id, &hash_res);
        assert!(
            hash_out.contains("5 byte")
                && hash_out.contains("SHA-256:")
                && hash_out.contains(&hash_res.sha256)
        );

        let enc_res: UtilCodecResponse = serde_json::from_value(serde_json::json!({
            "mode": "base64",
            "input_bytes": 10,
            "output_bytes": 16,
            "result": "SGFsbyBkdW5pYQ=="
        }))
        .unwrap();
        let enc_out = format_tools_codec(Lang::Id, false, &enc_res);
        let dec_out = format_tools_codec(Lang::En, true, &enc_res);
        assert!(enc_out.contains("Encode (base64)") && enc_out.contains("SGFsbyBkdW5pYQ=="));
        assert!(dec_out.contains("Decode (base64)") && dec_out.contains("10 -> 16"));

        let ts_res: UtilTimestampResponse = serde_json::from_value(serde_json::json!({
            "unix": 1797768000,
            "unix_ms": 1797768000000_i64,
            "iso_utc": "2026-12-20T12:00:00Z",
            "iso_wib": "2026-12-20T19:00:00+07:00",
            "wib_human": "2026-12-20 19:00:00 WIB",
            "source": "unix",
            "unit_detected": "seconds"
        }))
        .unwrap();
        let ts_out = format_tools_timestamp(Lang::Id, &ts_res);
        assert!(ts_out.contains("1797768000") && ts_out.contains("2026-12-20 19:00:00 WIB"));
        assert!(ts_out.contains("seconds"));

        let txt_res: UtilTextResponse = serde_json::from_value(serde_json::json!({
            "mode": "slug",
            "input_chars": 11,
            "output_chars": 10,
            "result": "halo-dunia"
        }))
        .unwrap();
        let txt_out = format_tools_text(Lang::En, &txt_res);
        assert!(txt_out.contains("slug") && txt_out.contains("halo-dunia"));

        let json_res: UtilJsonResponse = serde_json::from_value(serde_json::json!({
            "valid": true,
            "root_type": "object",
            "pretty": "{\n  \"id\": 123456789,\n  \"user\": \"@contohuser\"\n}",
            "minified": "{\"id\":123456789,\"user\":\"@contohuser\"}"
        }))
        .unwrap();
        let json_out = format_tools_json(Lang::Id, &json_res);
        assert!(json_out.contains("object") && json_out.contains("@contohuser"));

        let color_res: UtilColorResponse = serde_json::from_value(serde_json::json!({
            "hex": "#0F766E",
            "rgb": { "r": 15, "g": 118, "b": 110, "css": "rgb(15, 118, 110)" },
            "hsl": { "h": 175, "s": 77, "l": 26, "css": "hsl(175, 77%, 26%)" },
            "luminance": 0.1494,
            "contrast": {
                "on_white": 5.27,
                "on_black": 3.99,
                "recommended_text": "#FFFFFF",
                "recommended_label": "white",
                "wcag_aa_normal": true,
                "wcag_aaa_normal": false
            }
        }))
        .unwrap();
        let color_id = format_tools_color(Lang::Id, &color_res);
        let color_en = format_tools_color(Lang::En, &color_res);
        assert!(
            color_id.contains("#0F766E")
                && color_id.contains("5.27:1")
                && color_id.contains("putih")
        );
        assert!(color_en.contains("hsl(175, 77%, 26%)") && color_en.contains("white"));
    }

    #[test]
    fn tools_long_output_truncates_safely_with_note() {
        let huge = "a".repeat(TELEGRAM_MAX_TEXT_CHARS + 500);
        for lang in [Lang::Id, Lang::En] {
            let cut = truncate_tools_output(lang, &huge);
            assert!(cut.chars().count() <= TELEGRAM_MAX_TEXT_CHARS);
            assert!(cut.ends_with(t(lang, "tools.truncated_note")));
        }
    }

    #[test]
    fn tools_400_errors_and_help_are_honest() {
        let invalid_json: anyhow::Error = tiiezhu::TiiezhuClientError {
            status: 400,
            code: Some("invalid_json".into()),
            message: "JSON tidak valid pada baris 1, kolom 10: expected value.".into(),
        }
        .into();
        let mapped_json = map_v131_err(Lang::Id, &invalid_json);
        assert!(mapped_json.contains("baris 1, kolom 10"), "{mapped_json}");

        let invalid_b64: anyhow::Error = tiiezhu::TiiezhuClientError {
            status: 400,
            code: Some("invalid_encoded_input".into()),
            message: "Input base64 tidak valid atau rusak.".into(),
        }
        .into();
        assert!(map_v131_err(Lang::En, &invalid_b64).contains("base64"));

        for lang in [Lang::Id, Lang::En] {
            let help = t(lang, "tools.help");
            for sub in [
                "uuid",
                "password",
                "hash",
                "encode",
                "decode",
                "timestamp",
                "text",
                "json",
                "color",
            ] {
                assert!(help.contains(sub), "help ({lang:?}) missing {sub}");
            }
            assert!(help.contains("@contohuser") && help.contains("123456789"));
        }
    }
}
