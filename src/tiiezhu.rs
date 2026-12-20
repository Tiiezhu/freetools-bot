//! Klien Tiiezhu API v1 (`TIIEZHU_API_URL` + `TIIEZHU_API_KEY`) dan helper
//! layanan publik langsung yang dijaga SSRF guard (tanpa ketergantungan Nexa).
//!
//! Arsitektur keamanan:
//! - `api_http`: khusus menghubungi server `TIIEZHU_API_URL` (boleh `127.0.0.1` / host
//!   internal milik admin), memakai `Policy::none()` agar header `Authorization: Bearer`
//!   tidak pernah terbawa redirect, serta timeout + retry terbatas untuk error transien.
//! - `public_http`: khusus URL publik (avatar, media, Terabox, GitHub, Discord, Clooud),
//!   memakai `ssrf::redirect_policy()` dan wajib lolos `ssrf::validate_public_url` terlebih
//!   dahulu. Tidak pernah mengirim `TIIEZHU_API_KEY`.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, USER_AGENT};
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::Instant;

use crate::errsafe;
use crate::omniget::{self, CancellationToken, OmnigetError};

pub const TELEGRAM_MAX_TEXT_CHARS: usize = 4096;

const BOT_USER_AGENT: &str = "FreeToolsBot/20.0 (+https://t.me)";
pub(crate) const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const INSTAGRAM_CRAWLER_UA: &str =
    "facebookexternalhit/1.1 (+http://www.facebook.com/externalhit_uatext.php)";
const CLOOUD_UPLOAD_URL: &str = "https://clooud.my.id/uploder/";
const UTILITYHUB_ORIGIN: &str = "https://utility-seven-chi.vercel.app";
const UTILITYHUB_TIKTOK_STALK_URL: &str = "https://utility-seven-chi.vercel.app/api/stalk/tiktok";
const TIKWM_USER_INFO_URL: &str = "https://www.tikwm.com/api/user/info";

const STALK_TIKTOK_CACHE_TTL: Duration = Duration::from_secs(120);
const STALK_IG_CACHE_TTL: Duration = Duration::from_secs(300);
const SCRAPERAPI_STORIES_URL: &str = "https://scraperapi.to/scrape/instagram-scraper/stories";
const SCRAPERAPI_USER_INFO_URL: &str = "https://scraperapi.to/scrape/instagram-scraper/userInfo";
const IG_STORIES_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
const IG_STORIES_MAX_DAILY_CALLS: u32 = 20;
const MAX_IG_STORIES_CACHE_ENTRIES: usize = 200;
/// (nomor hari UTC sejak epoch, jumlah percobaan panggilan upstream scraperapi.to),
/// dibagi seluruh client untuk `/igstory` & fallback `/stalk ig` (hemat jatah 1.000/bln).
static IG_STORIES_DAILY_CALLS: std::sync::Mutex<(u64, u32)> = std::sync::Mutex::new((0, 0));

/// Reservasi 1 panggilan upstream IG Story untuk hari UTC ini; false bila batas
/// harian tercapai. Reservasi dilakukan sebelum request dikirim, dalam satu lock,
/// supaya panggilan bersamaan tidak melebihi batas.
fn ig_stories_reserve_daily_call() -> bool {
    let mut daily = IG_STORIES_DAILY_CALLS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let today = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0);
    if daily.0 != today {
        *daily = (today, 0);
    }
    if daily.1 >= IG_STORIES_MAX_DAILY_CALLS {
        return false;
    }
    daily.1 += 1;
    true
}
const STALK_IG_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_STALK_CACHE_ENTRIES: usize = 200;

#[derive(Default)]
struct StalkCacheState {
    tiktok: HashMap<String, (PublicProfile, Instant)>,
    instagram: HashMap<String, (PublicProfile, Instant)>,
    instagram_429_until: Option<Instant>,
    ig_stories: HashMap<String, (Vec<InstagramStory>, Instant)>,
    telegram_phone_last_call: Option<Instant>,
}

const TELEGRAM_PHONE_MIN_INTERVAL: Duration = Duration::from_secs(3);

impl StalkCacheState {
    fn get_tiktok(&mut self, key: &str, now: Instant) -> Option<PublicProfile> {
        self.tiktok.retain(|_, (_, exp)| *exp > now);
        self.tiktok.get(key).map(|(p, _)| p.clone())
    }

    fn put_tiktok(&mut self, key: String, prof: PublicProfile, now: Instant) {
        self.tiktok.retain(|_, (_, exp)| *exp > now);
        if self.tiktok.len() >= MAX_STALK_CACHE_ENTRIES && !self.tiktok.contains_key(&key) {
            self.tiktok.clear();
        }
        self.tiktok
            .insert(key, (prof, now + STALK_TIKTOK_CACHE_TTL));
    }

    fn get_instagram(&mut self, key: &str, now: Instant) -> Option<PublicProfile> {
        self.instagram.retain(|_, (_, exp)| *exp > now);
        self.instagram.get(key).map(|(p, _)| p.clone())
    }

    fn put_instagram(&mut self, key: String, prof: PublicProfile, now: Instant) {
        self.put_instagram_with_ttl(key, prof, now, STALK_IG_CACHE_TTL);
    }

    fn put_instagram_with_ttl(
        &mut self,
        key: String,
        prof: PublicProfile,
        now: Instant,
        ttl: Duration,
    ) {
        self.instagram.retain(|_, (_, exp)| *exp > now);
        if self.instagram.len() >= MAX_STALK_CACHE_ENTRIES && !self.instagram.contains_key(&key) {
            self.instagram.clear();
        }
        self.instagram.insert(key, (prof, now + ttl));
    }

    fn get_ig_stories(&mut self, key: &str, now: Instant) -> Option<Vec<InstagramStory>> {
        self.ig_stories.retain(|_, (_, exp)| *exp > now);
        self.ig_stories.get(key).map(|(stories, _)| stories.clone())
    }

    fn put_ig_stories(&mut self, key: String, stories: Vec<InstagramStory>, now: Instant) {
        self.ig_stories.retain(|_, (_, exp)| *exp > now);
        if self.ig_stories.len() >= MAX_IG_STORIES_CACHE_ENTRIES
            && !self.ig_stories.contains_key(&key)
        {
            self.ig_stories.clear();
        }
        self.ig_stories
            .insert(key, (stories, now + IG_STORIES_CACHE_TTL));
    }

    fn is_instagram_rate_limited(&mut self, now: Instant) -> bool {
        match self.instagram_429_until {
            Some(until) if until > now => true,
            Some(_) => {
                self.instagram_429_until = None;
                false
            }
            None => false,
        }
    }

    fn mark_instagram_rate_limited(&mut self, now: Instant) {
        self.instagram_429_until = Some(now + STALK_IG_RATE_LIMIT_COOLDOWN);
    }

    fn try_reserve_telegram_phone(&mut self, now: Instant) -> std::result::Result<(), u64> {
        if let Some(last) = self.telegram_phone_last_call {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < TELEGRAM_PHONE_MIN_INTERVAL {
                let rem = TELEGRAM_PHONE_MIN_INTERVAL.saturating_sub(elapsed);
                let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
                return Err(secs.max(1));
            }
        }
        self.telegram_phone_last_call = Some(now);
        Ok(())
    }
}

const API_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const API_REQUEST_TIMEOUT: Duration = Duration::from_secs(50);
const PUBLIC_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PUBLIC_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const MAX_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;
/// v45: batas body JSON untuk endpoint v1.31 yang mengembalikan gambar/audio
/// base64 hingga 10 MB (~14 MB base64 dalam envelope JSON).
pub(crate) const MAX_V131_JSON_BODY_BYTES: u64 = 16 * 1024 * 1024;
const V131_REQUEST_TIMEOUT: Duration = Duration::from_secs(65);
const MAX_YTDLP_STDOUT_BYTES: usize = 2 * 1024 * 1024;

const API_MAX_ATTEMPTS: usize = 3;
const API_RETRY_BACKOFFS_MS: [u64; 2] = [300, 800];

/// Error khusus saat Tiiezhu API menolak permintaan (4xx/401/403/429) sehingga
/// caller tahu tidak perlu fallback diam-diam bila masalahnya adalah input/key/kuota.
#[derive(Debug)]
pub struct TiiezhuClientError {
    pub status: u16,
    pub code: Option<String>,
    pub message: String,
}

impl TiiezhuClientError {
    pub fn should_fallback(&self) -> bool {
        if is_non_fallback_503_code(self.code.as_deref()) {
            return false;
        }
        if self.status == 403
            && matches!(
                self.code.as_deref(),
                Some(
                    "member_blocked"
                        | "member_deactivated"
                        | "member_blacklisted"
                        | "bypass_key_forbidden"
                )
            )
        {
            return false;
        }
        self.status == 403
            || self.status >= 500
            || (self.status == 404 && self.code.as_deref() == Some("not_found"))
    }
}

fn is_non_fallback_503_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "terabox_cookie_required"
                | "telegram_mtproto_not_configured"
                | "telegram_session_revoked"
                // v34: upstream AM belum dikonfigurasi di server API — bukan
                // gangguan transien, jangan retry/fallback diam-diam.
                | "am_upstream_not_configured"
                // v45: provider v1.31 belum dikonfigurasi di server API.
                | "provider_not_configured"
                | "email_not_configured"
        )
    )
}

impl fmt::Display for TiiezhuClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TiiezhuClientError {}

#[derive(Clone)]
pub struct TiiezhuApiClient {
    pub(crate) api_http: Client,
    pub(crate) public_http: Client,
    base_url: Option<String>,
    api_key: Option<String>,
    discord_bot_token: Option<String>,
    scraperapi_to_key: Option<String>,
    ytdlp_bin: String,
    ffmpeg_bin: String,
    stalk_cache: Arc<Mutex<StalkCacheState>>,
}

impl fmt::Debug for TiiezhuApiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TiiezhuApiClient")
            .field(
                "base_url",
                &if self.base_url.is_some() {
                    "[REDACTED]"
                } else {
                    "<not set>"
                },
            )
            .field(
                "api_key",
                &if self.api_key.is_some() {
                    "[REDACTED]"
                } else {
                    "<not set>"
                },
            )
            .field(
                "discord_bot_token",
                &if self.discord_bot_token.is_some() {
                    "[REDACTED]"
                } else {
                    "<not set>"
                },
            )
            .field(
                "scraperapi_to_key",
                &if self.scraperapi_to_key.is_some() {
                    "[REDACTED]"
                } else {
                    "<not set>"
                },
            )
            .field("ytdlp_bin", &self.ytdlp_bin)
            .field("ffmpeg_bin", &self.ffmpeg_bin)
            .finish()
    }
}

// ============================================================================
// Tiiezhu API v1 DTOs (kontrak persis dengan ~/workspace/tiiezhu-api)
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub service: String,
    pub version: String,
    #[allow(dead_code)]
    pub time_wib: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UsageQuotaSnapshot {
    pub date_wib: String,
    pub daily_limit: u32,
    pub requests_today: u32,
    pub remaining_today: u32,
    #[serde(default)]
    pub quota_mode: Option<String>,
    #[serde(default)]
    pub total_limit: Option<u32>,
    #[serde(default)]
    pub total_used: Option<u32>,
    #[serde(default)]
    pub total_remaining: Option<u32>,
    pub reset_at_wib: String,
    pub burst_limit_per_minute: u32,
    pub burst_used_last_minute: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UsageKeyMeta {
    pub name: String,
    pub masked_key: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub revoked: bool,
    #[serde(default)]
    pub expires_at_wib: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub quota_mode: Option<String>,
    #[serde(default)]
    pub total_limit: Option<u32>,
    #[serde(default)]
    pub total_used: Option<u32>,
    #[serde(default)]
    pub total_remaining: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UsageMeResponse {
    pub key: UsageKeyMeta,
    pub quota: UsageQuotaSnapshot,
    pub total_requests: u64,
}

// --- Tiiezhu API DTOs ---

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct PublicInfoResponse {
    pub service: String,
    pub version: String,
    #[serde(default)]
    pub owner_telegram_username: Option<String>,
    #[serde(default)]
    pub bot_username: Option<String>,
    /// Batas harian publik (guest tanpa key) — baru dihitung bot sejak v37.
    #[serde(default)]
    pub public_daily_limit: Option<u32>,
    #[serde(default)]
    pub public_max_keys_per_ip_day: Option<u32>,
    #[serde(default)]
    pub public_max_active_keys_per_ip: Option<u32>,
    #[serde(default)]
    pub public_max_daily_limit: Option<u32>,
    #[serde(default)]
    pub member_daily_limit: Option<u32>,
    #[serde(default)]
    pub member_max_keys_per_day: Option<u32>,
    #[serde(default)]
    pub member_max_active_keys: Option<u32>,
    #[serde(default)]
    pub default_scope: Option<String>,
    #[serde(default)]
    pub quota_reset_at_wib: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MemberRecordSummary {
    pub id: i64,
    pub telegram_user_id: i64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub created_at_wib: Option<String>,
    #[serde(default)]
    pub last_seen_wib: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct MemberRegisterConfirmRequest<'a> {
    code: &'a str,
    telegram_user_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_name: Option<&'a str>,
}

#[derive(Clone, Deserialize)]
pub struct MemberRegisterConfirmResponse {
    #[allow(dead_code)]
    pub member: MemberRecordSummary,
    #[allow(dead_code)]
    pub login_token: String,
    pub login_url: String,
}

impl fmt::Debug for MemberRegisterConfirmResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemberRegisterConfirmResponse")
            .field("member", &self.member)
            .field("login_token", &"[REDACTED]")
            .field("login_url", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, Serialize)]
struct BypassApiRequest<'a> {
    url: &'a str,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BypassApiResponse {
    pub destination_url: String,
    pub method: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AppleMusicApiRequest<'a> {
    url: &'a str,
    resolve_audio: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct AppleMusicApiResponse {
    pub platform: String,
    pub track_id: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub preview_audio_url: Option<String>,
    pub track_url: String,
    pub search_query: String,
    #[serde(default)]
    pub youtube_match_url: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AmPresetSearchApiRequest<'a> {
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct AmPresetCatalogItemApi {
    pub id: String,
    pub title: String,
    pub author: String,
    #[serde(default)]
    pub preset_url: Option<String>,
    #[serde(default)]
    pub xml_url: Option<String>,
    #[serde(default)]
    pub video_url: Option<String>,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub source: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct AmPresetSearchApiResponse {
    pub query: String,
    pub total_catalog: usize,
    pub matches_count: usize,
    #[serde(default)]
    pub items: Vec<AmPresetCatalogItemApi>,
    #[serde(default)]
    pub sources_used: Vec<String>,
    #[serde(default)]
    pub sources_failed: Vec<String>,
}

// --- Tiiezhu API: AM Generator (v34, bot memanggil API sendiri) ---

/// `POST /v1/am/send` body. `telegram_user_id` pemanggil WAJIB ada pada
/// panggilan BOT_API_KEY (API menolak 400 bila kosong); `is_owner` true
/// bila pemanggil owner (dibebaskan dari batas harian/global di API).
#[derive(Debug, Clone, Serialize)]
pub struct AmSendRequest {
    pub email: String,
    pub telegram_user_id: i64,
    pub is_owner: bool,
}

/// `POST /v1/am/verif` body.
#[derive(Debug, Clone, Serialize)]
pub struct AmVerifRequest {
    pub email: String,
    pub link: String,
    pub telegram_user_id: i64,
    pub is_owner: bool,
}

/// Respons `POST /v1/am/send` & `POST /v1/am/verif`:
/// `{"status": bool, "result": <string|object yang sudah disanitasi>}`.
/// `result` TIDAK PERNAH ditampilkan mentah ke chat — selalu lewat
/// `tools::sanitize_am_result` dulu (lihat tool_handlers).
#[derive(Debug, Clone, Deserialize)]
pub struct AmApiResponse {
    pub status: bool,
    pub result: Value,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct DownloadFormat {
    pub format_id: String,
    pub ext: Option<String>,
    pub resolution: Option<String>,
    pub height: Option<u64>,
    pub fps: Option<f64>,
    pub filesize_bytes: Option<u64>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DownloadInfoResponse {
    #[allow(dead_code)]
    pub id: Option<String>,
    pub title: String,
    pub uploader: Option<String>,
    pub channel: Option<String>,
    pub extractor: Option<String>,
    #[allow(dead_code)]
    pub webpage_url: String,
    pub duration_seconds: Option<u64>,
    #[allow(dead_code)]
    pub view_count: Option<u64>,
    #[allow(dead_code)]
    pub like_count: Option<u64>,
    #[allow(dead_code)]
    pub thumbnail: Option<String>,
    pub direct_url: Option<String>,
    pub formats_count: usize,
    #[serde(default)]
    pub formats: Vec<DownloadFormat>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CapCutApiResponse {
    pub title: String,
    #[allow(dead_code)]
    pub source_url: String,
    #[allow(dead_code)]
    pub resolved_url: String,
    pub video_url: String,
    #[allow(dead_code)]
    pub thumbnail_url: Option<String>,
    #[allow(dead_code)]
    pub duration_seconds: Option<u64>,
    #[allow(dead_code)]
    pub source: Option<String>,
    // v44 (API v1.30 no. 196, `GET /v1/download/capcut`): id template,
    // author, cover, dan penanda bahwa hasilnya video PREVIEW template
    // (bukan proyek yang bisa diedit). Semua opsional — respons lama
    // (`GET /v1/capcut`) tidak memilikinya.
    #[serde(default)]
    #[allow(dead_code)]
    pub template_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub author: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub preview_only: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MediaFireApiResponse {
    pub quick_key: String,
    pub filename: String,
    pub size_bytes: Option<u64>,
    pub size_human: String,
    pub file_type: String,
    pub direct_url: String,
    #[allow(dead_code)]
    pub source_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpotifyApiResponse {
    #[allow(dead_code)]
    pub track_id: String,
    pub title: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub artists: Vec<String>,
    #[serde(default)]
    pub artist_display: String,
    #[allow(dead_code)]
    pub duration_ms: Option<u64>,
    #[allow(dead_code)]
    pub cover_url: Option<String>,
    #[allow(dead_code)]
    pub preview_audio_url: Option<String>,
    #[allow(dead_code)]
    pub track_url: String,
    #[allow(dead_code)]
    pub search_query: String,
    #[allow(dead_code)]
    pub youtube_match_url: Option<String>,
    #[allow(dead_code)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PinterestApiResponse {
    pub title: String,
    #[allow(dead_code)]
    pub description: Option<String>,
    #[allow(dead_code)]
    pub source_url: String,
    #[allow(dead_code)]
    pub resolved_url: String,
    pub image_url: Option<String>,
    pub original_image_url: Option<String>,
    pub video_url: Option<String>,
    #[allow(dead_code)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct TikTokRecentVideoApi {
    #[allow(dead_code)]
    id: Option<String>,
    title: String,
    url: String,
    duration_seconds: Option<u64>,
    view_count: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct TikTokProfileApiResponse {
    username: String,
    user_id: Option<String>,
    display_name: String,
    bio: Option<String>,
    verified: Option<bool>,
    is_private: Option<bool>,
    avatar_url: Option<String>,
    profile_url: String,
    followers: Option<u64>,
    following: Option<u64>,
    likes: Option<u64>,
    video_count: Option<u64>,
    #[serde(default)]
    recent_videos: Vec<TikTokRecentVideoApi>,
}

#[derive(Debug, Clone, Deserialize)]
struct InstagramProfileApiResponse {
    username: String,
    display_name: String,
    bio: Option<String>,
    followers_text: Option<String>,
    following_text: Option<String>,
    posts_text: Option<String>,
    avatar_url: Option<String>,
    profile_url: String,
    note: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct DiscordProfileApiResponse {
    id: String,
    username: String,
    full_username: String,
    global_name: Option<String>,
    display_name: String,
    is_bot: bool,
    is_system: bool,
    created_at_utc: Option<String>,
    #[serde(default)]
    badges: Vec<String>,
    avatar_url: String,
    avatar_hd_url: String,
    banner_url: Option<String>,
    accent_color: Option<String>,
    avatar_decoration_url: Option<String>,
}

// --- Tiiezhu API DTOs ---

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct FacebookVideoApiResponse {
    pub id: Option<String>,
    pub title: String,
    pub uploader: Option<String>,
    pub duration_seconds: Option<u64>,
    pub view_count: Option<u64>,
    pub thumbnail_url: Option<String>,
    pub webpage_url: String,
    pub best_video_url: Option<String>,
    #[serde(default)]
    pub formats_count: usize,
    #[serde(default)]
    pub formats: Vec<DownloadFormat>,
    #[serde(default)]
    pub source: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TwitterVideoVariantApi {
    pub url: String,
    pub content_type: Option<String>,
    pub bitrate: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TwitterVideoItemApi {
    pub id: Option<String>,
    pub url: String,
    pub thumbnail_url: Option<String>,
    pub duration_seconds: Option<u64>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    #[serde(default)]
    pub variants: Vec<TwitterVideoVariantApi>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TwitterVideoApiResponse {
    pub tweet_id: String,
    pub author_username: String,
    pub author_name: Option<String>,
    #[serde(default)]
    pub text: String,
    pub tweet_url: String,
    pub likes: Option<u64>,
    pub retweets: Option<u64>,
    pub views: Option<u64>,
    #[serde(default)]
    pub videos: Vec<TwitterVideoItemApi>,
    #[serde(default)]
    pub photos: Vec<String>,
    #[serde(default)]
    pub source: String,
}

/// Respons `GET /v1/download/tiktok-mp3` (v44, API v1.30 no. 194):
/// audio MP3 langsung dari tautan video TikTok (`audio_url`).
#[derive(Debug, Clone, Deserialize)]
pub struct TikTokMp3ApiResponse {
    #[allow(dead_code)]
    pub platform: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub video_id: Option<String>,
    pub title: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub author_username: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub author_nickname: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub duration_seconds: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    pub play_count: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    pub cover_url: Option<String>,
    pub audio_url: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub music_title: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub source: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct SoundCloudStreamApi {
    pub format_id: String,
    pub ext: Option<String>,
    pub abr_kbps: Option<u64>,
    pub protocol: Option<String>,
    pub url: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct SoundCloudApiResponse {
    pub id: Option<String>,
    pub title: String,
    pub artist: Option<String>,
    pub duration_seconds: Option<u64>,
    pub play_count: Option<u64>,
    pub like_count: Option<u64>,
    pub thumbnail_url: Option<String>,
    pub track_url: String,
    pub stream_url: Option<String>,
    #[serde(default)]
    pub streams: Vec<SoundCloudStreamApi>,
    #[serde(default)]
    pub source: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GDriveApiResponse {
    pub file_id: String,
    pub filename: String,
    pub mime_type: Option<String>,
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub size_human: String,
    pub direct_download_url: String,
    pub view_url: String,
    #[serde(default)]
    pub is_google_workspace_doc: bool,
    #[serde(default)]
    pub source: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct YouTubeRecentVideoApi {
    video_id: String,
    title: String,
    url: String,
    published_at: Option<String>,
    thumbnail_url: Option<String>,
    views: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct YouTubeChannelApiResponse {
    channel_id: Option<String>,
    handle: Option<String>,
    title: String,
    description: Option<String>,
    subscriber_count_text: Option<String>,
    video_count_text: Option<String>,
    avatar_url: Option<String>,
    channel_url: String,
    #[serde(default)]
    recent_videos: Vec<YouTubeRecentVideoApi>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct SpotifyTopTrackApi {
    title: String,
    duration_seconds: Option<u64>,
    track_url: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct SpotifyProfileApiResponse {
    profile_type: String,
    id: String,
    display_name: String,
    description: Option<String>,
    monthly_listeners_text: Option<String>,
    avatar_url: Option<String>,
    profile_url: String,
    #[serde(default)]
    top_tracks: Vec<SpotifyTopTrackApi>,
    note: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct TelegramStalkApiResponse {
    display_name: String,
    #[serde(default)]
    entity_type: String,
    username: Option<String>,
    user_id: Option<i64>,
    chat_id: Option<i64>,
    first_name: Option<String>,
    last_name: Option<String>,
    phone: Option<String>,
    bio: Option<String>,
    stats_text: Option<String>,
    #[serde(default)]
    verified: bool,
    #[serde(default)]
    premium: bool,
    #[serde(default)]
    bot: bool,
    #[serde(default)]
    scam: bool,
    #[serde(default)]
    fake: bool,
    #[serde(default)]
    deleted: bool,
    status: Option<String>,
    common_chats_count: Option<i32>,
    #[serde(default)]
    access_hash_cached: bool,
    avatar_url: Option<String>,
    profile_url: Option<String>,
    channel_preview_url: Option<String>,
    note: Option<String>,
    source: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct GitHubProfileApiResponse {
    username: String,
    display_name: String,
    bio: Option<String>,
    company: Option<String>,
    location: Option<String>,
    blog: Option<String>,
    followers: Option<u64>,
    following: Option<u64>,
    public_repos: Option<u64>,
    public_gists: Option<u64>,
    avatar_url: Option<String>,
    profile_url: String,
    created_at: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct TeraboxFileItemApi {
    fs_id: Option<String>,
    filename: String,
    size_bytes: Option<u64>,
    #[serde(default)]
    size_human: String,
    #[serde(default)]
    is_dir: bool,
    md5: Option<String>,
    thumbnail_url: Option<String>,
    direct_download_url: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct TeraboxApiResponse {
    shorturl: String,
    title: String,
    filename: String,
    size_bytes: Option<u64>,
    #[serde(default)]
    size_human: String,
    thumbnail_url: Option<String>,
    direct_download_url: Option<String>,
    #[serde(default)]
    files_count: usize,
    #[serde(default)]
    files: Vec<TeraboxFileItemApi>,
    share_url: String,
    note: Option<String>,
    #[serde(default)]
    source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramLookupTarget {
    Username(String),
    Phone(String),
    UserId(String),
}

#[derive(Debug, Deserialize)]
struct ApiErrorEnvelope {
    error: ApiErrorBody,
}

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    code: Option<String>,
    message: Option<String>,
}

// ============================================================================
// Shared Bot Domain Models
// ============================================================================

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub channel: String,
    pub duration: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistSource {
    Spotify,
    YouTube,
}

impl PlaylistSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Spotify => "Spotify",
            Self::YouTube => "YouTube",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlaylistTrack {
    pub title: String,
    pub artist: String,
    pub duration: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PlaylistInfo {
    pub source: PlaylistSource,
    pub title: String,
    #[allow(dead_code)]
    pub author: Option<String>,
    pub tracks: Vec<PlaylistTrack>,
}

#[derive(Debug, Clone)]
pub struct ImageOutput {
    pub bytes: Vec<u8>,
    pub ext: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsDevice {
    Desktop,
    Phone,
    Tablet,
}

impl SsDevice {
    pub fn code(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Phone => "phone",
            Self::Tablet => "tablet",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::Phone => "HP",
            Self::Tablet => "Tablet",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamePlatform {
    FreeFire,
    MobileLegends,
    Roblox,
    /// v44: Genshin Impact (`GET /v1/game/genshin`).
    Genshin,
    /// v44: Honkai: Star Rail (`GET /v1/game/hsr`).
    Hsr,
}

impl GamePlatform {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ff" | "freefire" | "free-fire" => Ok(Self::FreeFire),
            "ml" | "mlbb" | "mobilelegends" | "mobile-legends" => Ok(Self::MobileLegends),
            "roblox" | "rbx" => Ok(Self::Roblox),
            "genshin" | "gi" => Ok(Self::Genshin),
            "hsr" | "honkai" | "starrail" | "star-rail" => Ok(Self::Hsr),
            _ => bail!("Platform game tidak dikenali. Pilihan: ff, ml, roblox, genshin, hsr."),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::FreeFire => "ff",
            Self::MobileLegends => "ml",
            Self::Roblox => "roblox",
            Self::Genshin => "genshin",
            Self::Hsr => "hsr",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FreeFire => "Free Fire",
            Self::MobileLegends => "Mobile Legends",
            Self::Roblox => "Roblox",
            Self::Genshin => "Genshin Impact",
            Self::Hsr => "Honkai: Star Rail",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocialPlatform {
    Instagram,
    TikTok,
    Twitter,
    GitHub,
    YouTube,
    Spotify,
    Telegram,
    Discord,
}

impl SocialPlatform {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ig" | "instagram" => Ok(Self::Instagram),
            "tt" | "tiktok" => Ok(Self::TikTok),
            "x" | "tw" | "twitter" | "twiter" => Ok(Self::Twitter),
            "gh" | "github" => Ok(Self::GitHub),
            "yt" | "youtube" => Ok(Self::YouTube),
            "sp" | "spotify" => Ok(Self::Spotify),
            "tg" | "tele" | "telegram" => Ok(Self::Telegram),
            "dc" | "discord" => Ok(Self::Discord),
            "fb" | "facebook" => bail!(
                "Stalker Facebook tidak tersedia tanpa login / Meta Graph API resmi. Pilihan yang tersedia: ig, tiktok, x, github, youtube, spotify, telegram, discord."
            ),
            _ => bail!(
                "Platform sosmed tidak dikenali. Pilihan: ig, tiktok, x, github, youtube, spotify, telegram, discord, atau /stalk game <roblox|ml|ff>."
            ),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Instagram => "ig",
            Self::TikTok => "tiktok",
            Self::Twitter => "x",
            Self::GitHub => "github",
            Self::YouTube => "youtube",
            Self::Spotify => "spotify",
            Self::Telegram => "telegram",
            Self::Discord => "discord",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Instagram => "Instagram",
            Self::TikTok => "TikTok",
            Self::Twitter => "Twitter / X",
            Self::GitHub => "GitHub",
            Self::YouTube => "YouTube",
            Self::Spotify => "Spotify",
            Self::Telegram => "Telegram",
            Self::Discord => "Discord",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProfileMediaItem {
    pub title: String,
    pub url: String,
    pub meta: Option<String>,
    pub downloadable: bool,
}

#[derive(Debug, Clone)]
pub struct PublicProfile {
    pub platform_label: String,
    pub display_name: String,
    pub username: Option<String>,
    pub id: Option<String>,
    pub bio: Option<String>,
    pub avatar_url: Option<String>,
    pub avatar_hd_url: Option<String>,
    pub banner_url: Option<String>,
    pub profile_url: Option<String>,
    pub is_private: bool,
    pub fields: Vec<(String, String)>,
    pub media_items: Vec<ProfileMediaItem>,
    pub media_note: Option<String>,
    /// (v39) Sumber provider lookup dasar MLBB (`MlbbProfileResponse.source`,
    /// mis. "mlbb-stalker"/"zapi"). Hanya terisi untuk profil ML; dipakai tombol
    /// "🎒 Lihat skin" untuk short-circuit bila sumber bukan Stalker.
    pub ml_source: Option<String>,
}

// ============ v31: bentuk respons endpoint anggota (kontrak API v1.24) ============

/// Sesi anggota 30 hari dari `POST /v1/bot/members/{id}/session` (v1.24 no. 23).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MemberSession {
    pub token: String,
    pub expires_at_wib: String,
    pub member_id: i64,
    pub username: Option<String>,
}

/// Dompet kuota anggota dari `GET /v1/members/me`.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct QuotaWallet {
    pub daily_remaining_total: u32,
    pub gift_friend_remaining: u32,
    pub gift_owner_remaining: u32,
    pub gift_total_remaining: u32,
    pub forecast_hours: Option<f64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MemberInfo {
    pub id: i64,
    pub telegram_user_id: i64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
    pub status: String,
    pub created_at_wib: String,
    #[serde(default)]
    pub last_seen_wib: Option<String>,
    #[serde(default)]
    pub blacklist_reason: Option<String>,
}

/// Ringkasan key dari `GET /v1/members/me` (`keys`).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MemberKeySummary {
    pub id: String,
    pub name: String,
    pub key_prefix: String,
    pub masked_key: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub daily_limit: u32,
    #[serde(default)]
    pub revoked: bool,
    pub created_at_wib: String,
    #[serde(default)]
    pub last_used_at_wib: Option<String>,
    #[serde(default)]
    pub expires_at_wib: Option<String>,
    #[serde(default)]
    pub requests_today: u32,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub quota_mode: String,
    #[serde(default)]
    pub total_limit: Option<u32>,
    #[serde(default)]
    pub total_used: u32,
}

/// Respons `GET /v1/members/me`.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MemberMe {
    pub member: MemberInfo,
    #[serde(default)]
    pub keys: Vec<MemberKeySummary>,
    pub quota_wallet: QuotaWallet,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct EmailOtpRequestResponse {
    pub ok: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub expires_in_seconds: u64,
    #[serde(default)]
    pub message: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct EmailOtpVerifyResponse {
    pub ok: bool,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub member_email_verified: bool,
}

/// Permintaan jatah untuk satu key milik sendiri, ke owner (no. 162/164).
/// Bentuk JSON sama persis dengan `QuotaRequest` API (`src/db.rs:148-164`):
/// `duration_days` 30 = jatah harian 30 hari, null = total tanpa batas waktu.
/// Berbeda dengan `FriendQuotaRequest` (minta ke teman, v1.23) — jangan dicampur.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct QuotaRequest {
    pub id: String,
    pub key_id: String,
    pub member_id: i64,
    pub amount: u32,
    #[serde(default)]
    pub duration_days: Option<u32>,
    #[serde(default)]
    pub note: Option<String>,
    pub status: String,
    pub created_at_wib: String,
    #[serde(default)]
    pub decided_at_wib: Option<String>,
    #[serde(default)]
    pub decided_by: Option<String>,
    #[serde(default)]
    pub key_name: Option<String>,
    #[serde(default)]
    pub member_name: Option<String>,
}

/// Respons `POST /v1/members/logout` dan `POST /v1/members/sessions/revoke-all`
/// (no. 165): logout mengembalikan `{"ok": true}` saja, revoke-all
/// menambah `revoked_sessions` (jumlah sesi yang dicabut).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MemberLogoutResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub revoked_sessions: Option<u64>,
}

/// Permintaan kuota antar-anggota (v1.23).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct FriendQuotaRequest {
    pub id: String,
    pub requester_member_id: i64,
    pub target_member_id: i64,
    pub amount: u32,
    #[serde(default)]
    pub note: Option<String>,
    pub status: String,
    pub created_at_wib: String,
    #[serde(default)]
    pub decided_at_wib: Option<String>,
    #[serde(default)]
    pub decided_by: Option<String>,
    #[serde(default)]
    pub requester_name: Option<String>,
    #[serde(default)]
    pub target_name: Option<String>,
}

/// Hadiah kuota (`POST /v1/members/quota-gifts` / redeem).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct QuotaGift {
    pub id: String,
    pub from_member_id: i64,
    pub to_member_id: i64,
    pub amount: u32,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub funded_from: String,
    pub created_at_wib: String,
    #[serde(default)]
    pub from_member_name: Option<String>,
}

/// Status bonus harian (`GET /v1/members/daily-bonus`, v1.24 no. 32).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct DailyBonusStatus {
    pub can_claim: bool,
    pub streak: u32,
    #[serde(default)]
    pub last_claim_date_wib: Option<String>,
    pub next_claim_at_wib: String,
    pub today_amount: u32,
}

/// Hasil klaim bonus harian (`POST /v1/members/daily-bonus`).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct DailyBonusClaim {
    pub claimed_amount: u32,
    pub streak: u32,
    pub next_claim_at_wib: String,
    pub quota_wallet: QuotaWallet,
}

/// Key hasil reveal (`POST /v1/members/keys/{id}/reveal`, v1.24 no. 35).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RevealedKey {
    pub key: String,
    pub key_prefix: String,
}

/// Key hasil rotate (`POST /v1/members/keys/{id}/rotate`).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RotatedKey {
    pub id: String,
    pub prefix: String,
    pub masked_key: String,
    pub key: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub daily_limit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasKind {
    Brat,
    BratVid,
    Iqc,
    Wmp1,
    Wmp2,
    Nokia,
    FakeFf,
    FakeFfDuo,
}

impl CanvasKind {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "brat" => Ok(Self::Brat),
            "bratvid" | "bratvideo" => Ok(Self::BratVid),
            "iqc" => Ok(Self::Iqc),
            "wmp1" => Ok(Self::Wmp1),
            "wmp2" => Ok(Self::Wmp2),
            "nokia" => Ok(Self::Nokia),
            "fakeff" | "ff" => Ok(Self::FakeFf),
            "fakeffduo" | "ffduo" => Ok(Self::FakeFfDuo),
            _ => bail!(
                "Jenis canvas tidak dikenali. Pilihan: brat, bratvid, iqc, wmp1, wmp2, nokia, fakeff, fakeffduo."
            ),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Brat => "Brat",
            Self::BratVid => "Brat Video",
            Self::Iqc => "iPhone Quoted Chat",
            Self::Wmp1 => "WMP Gaya 1",
            Self::Wmp2 => "WMP Gaya 2",
            Self::Nokia => "Nokia SMS",
            Self::FakeFf => "Fake FF",
            Self::FakeFfDuo => "Fake FF Duo",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TeraboxFile {
    pub filename: String,
    pub size_bytes: u64,
    pub dlink: Option<String>,
    pub is_dir: bool,
}

#[derive(Debug, Clone)]
pub struct TeraboxInfo {
    pub share_url: String,
    pub surl: String,
    pub files: Vec<TeraboxFile>,
}

#[derive(Debug, Clone)]
pub struct ClooudUploadResult {
    pub url: String,
    pub name: String,
    #[allow(dead_code)]
    pub mime: Option<String>,
    pub size_bytes: Option<u64>,
    pub expires_in: Option<String>,
    pub uploaded_at: Option<String>,
}

// ============================================================================
// TiiezhuApiClient Implementation
// ============================================================================

/// v70 audit: ID dari callback wajib bentuk aman sebelum masuk path URL.
pub(crate) fn valid_path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl TiiezhuApiClient {
    pub fn new(
        base_url: Option<String>,
        api_key: Option<String>,
        discord_bot_token: Option<String>,
        ytdlp_bin: String,
        ffmpeg_bin: String,
    ) -> Result<Self> {
        // api_http: khusus ke server Tiiezhu API sendiri; Policy::none() mencegah Bearer token
        // terkirim ke host lain lewat 3xx redirect.
        let api_http = Client::builder()
            .user_agent(BOT_USER_AGENT)
            .connect_timeout(API_CONNECT_TIMEOUT)
            .timeout(API_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Gagal menginisialisasi HTTP client Tiiezhu API")?;

        // public_http: khusus internet publik; selalu pakai SSRF redirect policy.
        let public_http = Client::builder()
            .user_agent(BROWSER_USER_AGENT)
            .connect_timeout(PUBLIC_CONNECT_TIMEOUT)
            .timeout(PUBLIC_REQUEST_TIMEOUT)
            .redirect(crate::ssrf::redirect_policy())
            .build()
            .context("Gagal menginisialisasi HTTP client publik")?;

        let clean_url = base_url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        let clean_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        let clean_discord = discord_bot_token
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());

        Ok(Self {
            api_http,
            public_http,
            base_url: clean_url,
            api_key: clean_key,
            discord_bot_token: clean_discord,
            scraperapi_to_key: None,
            ytdlp_bin,
            ffmpeg_bin,
            stalk_cache: Arc::new(Mutex::new(StalkCacheState::default())),
        })
    }

    pub fn is_configured(&self) -> bool {
        self.base_url.is_some() && self.api_key.is_some()
    }

    pub fn has_url(&self) -> bool {
        self.base_url.is_some()
    }

    pub fn has_key(&self) -> bool {
        self.api_key.is_some()
    }

    /// Isi key scraperapi.to (dari `SCRAPERAPI_TO_KEY`); key tidak pernah di-log.
    pub fn with_scraperapi_to_key(mut self, key: Option<String>) -> Self {
        self.scraperapi_to_key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        self
    }

    /// Bersihkan teks error agar `TIIEZHU_API_URL`, `TIIEZHU_API_KEY`, dan token lain tidak pernah bocor.
    pub(crate) fn scrub(&self, raw: &str) -> String {
        let mut s = raw.to_string();
        if let Some(ref url) = self.base_url {
            if !url.is_empty() {
                s = s.replace(url.as_str(), "[tiiezhu-api]");
                if let Ok(parsed) = Url::parse(url) {
                    if let Some(host) = parsed.host_str() {
                        if let Some(port) = parsed.port() {
                            s = s.replace(&format!("{host}:{port}"), "[tiiezhu-api]");
                        }
                        if host != "example.com" {
                            s = s.replace(host, "[tiiezhu-api]");
                        }
                    }
                }
            }
        }
        if let Some(ref key) = self.api_key {
            if !key.is_empty() {
                s = s.replace(key.as_str(), "tz_[REDACTED]");
            }
        }
        if let Some(ref tok) = self.discord_bot_token {
            if !tok.is_empty() {
                s = s.replace(tok.as_str(), "[REDACTED]");
            }
        }
        if let Some(ref key) = self.scraperapi_to_key {
            if !key.is_empty() {
                s = s.replace(key.as_str(), "[REDACTED]");
            }
        }
        errsafe::sanitize(&s)
    }

    fn build_api_url(&self, path: &str, params: &[(&str, &str)]) -> Result<Url> {
        let base = self
            .base_url
            .as_deref()
            .ok_or_else(|| anyhow!("Layanan belum dikonfigurasi, hubungi admin."))?;
        let raw = format!("{base}{path}");
        if params.is_empty() {
            Url::parse(&raw).map_err(|_| anyhow!("Konfigurasi URL Tiiezhu API tidak valid."))
        } else {
            Url::parse_with_params(&raw, params)
                .map_err(|_| anyhow!("Parameter permintaan Tiiezhu API tidak valid."))
        }
    }

    /// Panggil endpoint Tiiezhu API (`GET`) dengan Bearer auth, timeout, retry terbatas
    /// untuk kegagalan transien (koneksi/timeout/502/503/504), dan sanitasi error aman.
    /// Panggil endpoint Tiiezhu API (`GET`) dengan Bearer key layanan
    /// (`TIIEZHU_API_KEY`) bila `require_auth` — wrapper di atas
    /// [`Self::api_get_json_with_auth`].
    pub(crate) async fn api_get_json(
        &self,
        path: &str,
        params: &[(&str, &str)],
        require_auth: bool,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.api_get_json_opts(
            path,
            params,
            require_auth,
            API_REQUEST_TIMEOUT,
            API_MAX_ATTEMPTS,
            cancel,
        )
        .await
    }

    /// Seperti [`Self::api_get_json`], dengan timeout + jumlah percobaan yang
    /// bisa diatur per endpoint (v38: lookup MLBB dingin butuh sampai ~120
    /// detik — jangan naikkan timeout global untuk semua endpoint).
    pub(crate) async fn api_get_json_opts(
        &self,
        path: &str,
        params: &[(&str, &str)],
        require_auth: bool,
        timeout: Duration,
        max_attempts: usize,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let auth = if require_auth {
            let key = self
                .api_key
                .as_deref()
                .ok_or_else(|| anyhow!("Layanan belum dikonfigurasi, hubungi admin."))?;
            Some(key.to_string())
        } else {
            None
        };
        self.api_get_json_with_auth_opts(
            path,
            params,
            auth.as_deref(),
            timeout,
            max_attempts,
            cancel,
        )
        .await
    }

    /// Panggil endpoint Tiiezhu API (`GET`) dengan Bearer auth eksplisit
    /// (key layanan atau token sesi anggota), timeout, retry terbatas untuk
    /// error transien, dan sanitasi error aman.
    pub(crate) async fn api_get_json_with_auth(
        &self,
        path: &str,
        params: &[(&str, &str)],
        auth: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.api_get_json_with_auth_opts(
            path,
            params,
            auth,
            API_REQUEST_TIMEOUT,
            API_MAX_ATTEMPTS,
            cancel,
        )
        .await
    }

    /// v45: panggil endpoint v1.31 (`GET`, key layanan bot) sekali jalan
    /// dengan timeout 65 dtk dan batas body JSON 16 MB (untuk hasil gambar/audio
    /// base64). Tanpa retry otomatis agar kuota upstream tidak terpakai ganda.
    pub(crate) async fn api_get_json_v131(
        &self,
        path: &str,
        params: &[(&str, &str)],
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let key = self
            .api_key
            .as_deref()
            .ok_or_else(|| anyhow!("Layanan belum dikonfigurasi, hubungi admin."))?;
        self.api_get_json_with_auth_opts_limit(
            path,
            params,
            Some(key),
            V131_REQUEST_TIMEOUT,
            1,
            MAX_V131_JSON_BODY_BYTES,
            cancel,
        )
        .await
    }

    /// Seperti [`Self::api_get_json_with_auth`], dengan timeout per permintaan
    /// dan jumlah percobaan yang bisa diatur. Timeout per permintaan menimpa
    /// timeout client (reqwest `RequestBuilder::timeout`). `max_attempts` 1
    /// berarti satu percobaan panjang tanpa retry — cocok untuk lookup
    /// lambat seperti MLBB.
    pub(crate) async fn api_get_json_with_auth_opts(
        &self,
        path: &str,
        params: &[(&str, &str)],
        auth: Option<&str>,
        timeout: Duration,
        max_attempts: usize,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.api_get_json_with_auth_opts_limit(
            path,
            params,
            auth,
            timeout,
            max_attempts,
            MAX_JSON_BODY_BYTES as u64,
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn api_get_json_with_auth_opts_limit(
        &self,
        path: &str,
        params: &[(&str, &str)],
        auth: Option<&str>,
        timeout: Duration,
        max_attempts: usize,
        max_body_bytes: u64,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let url = self.build_api_url(path, params)?;
        let auth_header = auth.map(|a| format!("Bearer {a}"));

        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..max_attempts.max(1) {
            if cancel.is_cancelled() {
                return Err(OmnigetError::Cancelled.into());
            }

            let mut req = self
                .api_http
                .get(url.clone())
                .timeout(timeout)
                .header(USER_AGENT, BOT_USER_AGENT)
                .header("Accept", "application/json");
            if let Some(ref auth) = auth_header {
                req = req.header(AUTHORIZATION, auth.as_str());
            }

            let resp = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
                res = req.send() => match res {
                    Ok(r) => r,
                    Err(e) => {
                        last_err = Some(if e.is_timeout() {
                            TiiezhuClientError {
                                status: 504,
                                code: Some("client_timeout".into()),
                                message: "Server Tiiezhu API tidak merespons (waktu habis). Coba lagi beberapa saat.".to_string(),
                            }
                            .into()
                        } else {
                            anyhow!("Gagal terhubung ke server Tiiezhu API. Coba lagi beberapa saat.")
                        });
                        if attempt + 1 < max_attempts {
                            if let Some(&backoff_ms) = API_RETRY_BACKOFFS_MS.get(attempt) {
                                if sleep_or_cancel(backoff_ms, cancel).await {
                                    return Err(OmnigetError::Cancelled.into());
                                }
                                continue;
                            }
                        }
                        break;
                    }
                },
            };

            let status = resp.status();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());

            // Tolak redirect secara eksplisit (Policy::none mengembalikan 3xx langsung).
            if status.is_redirection() {
                return Err(TiiezhuClientError {
                    status: status.as_u16(),
                    code: Some("unexpected_redirect".into()),
                    message: format!(
                        "Server Tiiezhu API mengembalikan pengalihan tidak terduga (HTTP {}).",
                        status.as_u16()
                    ),
                }
                .into());
            }

            let bytes = read_bytes_limited(resp, max_body_bytes, cancel).await?;

            // Retry hanya pada error gateway/availability transien (502/503/504),
            // KECUALI 503 konfigurasi deterministik (mis. terabox_cookie_required / telegram_mtproto_not_configured).
            if matches!(
                status,
                StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            ) {
                let (err_code, raw_msg) =
                    extract_tiiezhu_error(&bytes).unwrap_or((None, String::new()));
                if status == StatusCode::SERVICE_UNAVAILABLE
                    && is_non_fallback_503_code(err_code.as_deref())
                {
                    let safe_msg =
                        self.format_http_error(status, err_code.as_deref(), &raw_msg, retry_after);
                    return Err(TiiezhuClientError {
                        status: status.as_u16(),
                        code: err_code,
                        message: safe_msg,
                    }
                    .into());
                }
                let err_msg = if raw_msg.trim().is_empty() {
                    format!(
                        "Server Tiiezhu API sedang sibuk atau gangguan (HTTP {}).",
                        status.as_u16()
                    )
                } else {
                    self.scrub(raw_msg.trim())
                };
                last_err = Some(
                    TiiezhuClientError {
                        status: status.as_u16(),
                        code: err_code.or_else(|| Some("upstream_transient".into())),
                        message: err_msg,
                    }
                    .into(),
                );
                if attempt + 1 < max_attempts {
                    if let Some(&backoff_ms) = API_RETRY_BACKOFFS_MS.get(attempt) {
                        if sleep_or_cancel(backoff_ms, cancel).await {
                            return Err(OmnigetError::Cancelled.into());
                        }
                        continue;
                    }
                }
                break;
            }

            if !status.is_success() {
                let (code, raw_msg) =
                    extract_tiiezhu_error(&bytes).unwrap_or((None, String::new()));
                let safe_msg =
                    self.format_http_error(status, code.as_deref(), &raw_msg, retry_after);
                return Err(TiiezhuClientError {
                    status: status.as_u16(),
                    code,
                    message: safe_msg,
                }
                .into());
            }

            let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| TiiezhuClientError {
                status: status.as_u16(),
                code: Some("invalid_json".into()),
                message: "Respons server Tiiezhu API bukan JSON valid.".into(),
            })?;
            return Ok(parsed);
        }

        Err(last_err.unwrap_or_else(|| anyhow!("Gagal menghubungi server Tiiezhu API.")))
    }

    /// Panggil endpoint Tiiezhu API (`DELETE`) dengan Bearer key layanan
    /// (`TIIEZHU_API_KEY`) bila `require_auth` — pola yang sama seperti
    /// [`Self::api_get_json`]: timeout, retry terbatas untuk kegagalan
    /// transien (koneksi/timeout/502/503/504), dan sanitasi error aman.
    /// Dipakai endpoint idempotent (v41: hapus mailbox temp mail).
    /// `body`: isi JSON opsional (v50: unsubscribe tracking butuh body
    /// `{"target": ...}`); `None` berarti tanpa body.
    pub(crate) async fn api_delete_json(
        &self,
        path: &str,
        params: &[(&str, &str)],
        body: Option<&Value>,
        require_auth: bool,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let auth = if require_auth {
            let key = self
                .api_key
                .as_deref()
                .ok_or_else(|| anyhow!("Layanan belum dikonfigurasi, hubungi admin."))?;
            Some(key.to_string())
        } else {
            None
        };
        let url = self.build_api_url(path, params)?;
        let auth_header = auth.map(|a| format!("Bearer {a}"));
        let body_bytes = body
            .map(|b| serde_json::to_vec(b).context("Gagal menyerialisasi permintaan JSON ke API."))
            .transpose()?;
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..API_MAX_ATTEMPTS {
            if cancel.is_cancelled() {
                return Err(OmnigetError::Cancelled.into());
            }

            let mut req = self
                .api_http
                .delete(url.clone())
                .timeout(API_REQUEST_TIMEOUT)
                .header(USER_AGENT, BOT_USER_AGENT)
                .header("Accept", "application/json");
            if let Some(ref bytes) = body_bytes {
                req = req
                    .header(CONTENT_TYPE, "application/json")
                    .body(bytes.clone());
            }
            if let Some(ref auth) = auth_header {
                req = req.header(AUTHORIZATION, auth.as_str());
            }

            let resp = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
                res = req.send() => match res {
                    Ok(r) => r,
                    Err(e) => {
                        last_err = Some(if e.is_timeout() {
                            TiiezhuClientError {
                                status: 504,
                                code: Some("client_timeout".into()),
                                message: "Server Tiiezhu API tidak merespons (waktu habis). Coba lagi beberapa saat.".to_string(),
                            }
                            .into()
                        } else {
                            anyhow!("Gagal terhubung ke server Tiiezhu API. Coba lagi beberapa saat.")
                        });
                        if attempt + 1 < API_MAX_ATTEMPTS {
                            if let Some(&backoff_ms) = API_RETRY_BACKOFFS_MS.get(attempt) {
                                if sleep_or_cancel(backoff_ms, cancel).await {
                                    return Err(OmnigetError::Cancelled.into());
                                }
                                continue;
                            }
                        }
                        break;
                    }
                },
            };

            let status = resp.status();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());

            if status.is_redirection() {
                return Err(TiiezhuClientError {
                    status: status.as_u16(),
                    code: Some("unexpected_redirect".into()),
                    message: format!(
                        "Server Tiiezhu API mengembalikan pengalihan tidak terduga (HTTP {}).",
                        status.as_u16()
                    ),
                }
                .into());
            }

            let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;

            if matches!(
                status,
                StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            ) {
                let (err_code, raw_msg) =
                    extract_tiiezhu_error(&bytes).unwrap_or((None, String::new()));
                if status == StatusCode::SERVICE_UNAVAILABLE
                    && is_non_fallback_503_code(err_code.as_deref())
                {
                    let safe_msg =
                        self.format_http_error(status, err_code.as_deref(), &raw_msg, retry_after);
                    return Err(TiiezhuClientError {
                        status: status.as_u16(),
                        code: err_code,
                        message: safe_msg,
                    }
                    .into());
                }
                let err_msg = if raw_msg.trim().is_empty() {
                    format!(
                        "Server Tiiezhu API sedang sibuk atau gangguan (HTTP {}).",
                        status.as_u16()
                    )
                } else {
                    self.scrub(raw_msg.trim())
                };
                last_err = Some(
                    TiiezhuClientError {
                        status: status.as_u16(),
                        code: err_code.or_else(|| Some("upstream_transient".into())),
                        message: err_msg,
                    }
                    .into(),
                );
                if attempt + 1 < API_MAX_ATTEMPTS {
                    if let Some(&backoff_ms) = API_RETRY_BACKOFFS_MS.get(attempt) {
                        if sleep_or_cancel(backoff_ms, cancel).await {
                            return Err(OmnigetError::Cancelled.into());
                        }
                        continue;
                    }
                }
                break;
            }

            if !status.is_success() {
                let (code, raw_msg) =
                    extract_tiiezhu_error(&bytes).unwrap_or((None, String::new()));
                let safe_msg =
                    self.format_http_error(status, code.as_deref(), &raw_msg, retry_after);
                return Err(TiiezhuClientError {
                    status: status.as_u16(),
                    code,
                    message: safe_msg,
                }
                .into());
            }

            let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| TiiezhuClientError {
                status: status.as_u16(),
                code: Some("invalid_json".into()),
                message: "Respons server Tiiezhu API bukan JSON valid.".into(),
            })?;
            return Ok(parsed);
        }

        Err(last_err.unwrap_or_else(|| anyhow!("Gagal menghubungi server Tiiezhu API.")))
    }

    /// Panggil endpoint Tiiezhu API (`POST` JSON) dengan Bearer key layanan
    /// (`TIIEZHU_API_KEY`) bila `require_auth` — wrapper di atas
    /// [`Self::api_post_json_with_auth`].
    pub(crate) async fn api_post_json<B: Serialize>(
        &self,
        path: &str,
        body: &B,
        require_auth: bool,
        retry_transient: bool,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.api_post_json_timeout(
            path,
            body,
            require_auth,
            retry_transient,
            API_REQUEST_TIMEOUT,
            cancel,
        )
        .await
    }

    async fn api_post_json_timeout<B: Serialize>(
        &self,
        path: &str,
        body: &B,
        require_auth: bool,
        retry_transient: bool,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let auth = if require_auth {
            let key = self
                .api_key
                .as_deref()
                .ok_or_else(|| anyhow!("Layanan belum dikonfigurasi, hubungi admin."))?;
            Some(key.to_string())
        } else {
            None
        };
        self.api_post_json_with_auth_timeout(
            path,
            body,
            auth.as_deref(),
            None,
            retry_transient,
            timeout,
            cancel,
        )
        .await
    }

    /// Panggil endpoint Tiiezhu API (`POST` JSON) dengan Bearer auth eksplisit
    /// (key layanan atau token sesi anggota), timeout, retry terbatas
    /// opsional untuk error transien (koneksi/502/503/504), dan sanitasi error aman.
    pub(crate) async fn api_post_json_with_auth<B: Serialize>(
        &self,
        path: &str,
        body: &B,
        auth: Option<&str>,
        retry_transient: bool,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.api_post_json_with_auth_timeout(
            path,
            body,
            auth,
            None,
            retry_transient,
            API_REQUEST_TIMEOUT,
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn api_post_json_with_auth_timeout<B: Serialize>(
        &self,
        path: &str,
        body: &B,
        auth: Option<&str>,
        accept_lang: Option<&str>,
        retry_transient: bool,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let url = self.build_api_url(path, &[])?;
        let auth_header = auth.map(|a| format!("Bearer {a}"));
        let body_bytes =
            serde_json::to_vec(body).context("Gagal menyerialisasi permintaan JSON ke API.")?;

        let max_attempts = if retry_transient { API_MAX_ATTEMPTS } else { 1 };
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..max_attempts {
            if cancel.is_cancelled() {
                return Err(OmnigetError::Cancelled.into());
            }

            let mut req = self
                .api_http
                .post(url.clone())
                .timeout(timeout)
                .header(USER_AGENT, BOT_USER_AGENT)
                .header("Accept", "application/json")
                .header(CONTENT_TYPE, "application/json")
                .body(body_bytes.clone());
            if let Some(ref auth) = auth_header {
                req = req.header(AUTHORIZATION, auth.as_str());
            }
            if let Some(lang) = accept_lang {
                req = req.header("Accept-Language", lang);
            }

            let resp = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
                res = req.send() => match res {
                    Ok(r) => r,
                    Err(e) => {
                        last_err = Some(if e.is_timeout() {
                            TiiezhuClientError {
                                status: 504,
                                code: Some("client_timeout".into()),
                                message: "Server Tiiezhu API tidak merespons (waktu habis). Coba lagi beberapa saat.".to_string(),
                            }
                            .into()
                        } else {
                            anyhow!("Gagal terhubung ke server Tiiezhu API. Coba lagi beberapa saat.")
                        });
                        if retry_transient {
                            if let Some(&backoff_ms) = API_RETRY_BACKOFFS_MS.get(attempt) {
                                if sleep_or_cancel(backoff_ms, cancel).await {
                                    return Err(OmnigetError::Cancelled.into());
                                }
                                continue;
                            }
                        }
                        break;
                    }
                },
            };

            let status = resp.status();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());

            if status.is_redirection() {
                return Err(TiiezhuClientError {
                    status: status.as_u16(),
                    code: Some("unexpected_redirect".into()),
                    message: format!(
                        "Server Tiiezhu API mengembalikan pengalihan tidak terduga (HTTP {}).",
                        status.as_u16()
                    ),
                }
                .into());
            }

            let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;

            if matches!(
                status,
                StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            ) {
                let (err_code, raw_msg) =
                    extract_tiiezhu_error(&bytes).unwrap_or((None, String::new()));
                if status == StatusCode::SERVICE_UNAVAILABLE
                    && is_non_fallback_503_code(err_code.as_deref())
                {
                    let safe_msg =
                        self.format_http_error(status, err_code.as_deref(), &raw_msg, retry_after);
                    return Err(TiiezhuClientError {
                        status: status.as_u16(),
                        code: err_code,
                        message: safe_msg,
                    }
                    .into());
                }
                let err_msg = if raw_msg.trim().is_empty() {
                    format!(
                        "Server Tiiezhu API sedang sibuk atau gangguan (HTTP {}).",
                        status.as_u16()
                    )
                } else {
                    self.scrub(raw_msg.trim())
                };
                last_err = Some(
                    TiiezhuClientError {
                        status: status.as_u16(),
                        code: err_code.or_else(|| Some("upstream_transient".into())),
                        message: err_msg,
                    }
                    .into(),
                );
                if retry_transient {
                    if let Some(&backoff_ms) = API_RETRY_BACKOFFS_MS.get(attempt) {
                        if sleep_or_cancel(backoff_ms, cancel).await {
                            return Err(OmnigetError::Cancelled.into());
                        }
                        continue;
                    }
                }
                break;
            }

            if !status.is_success() {
                let (code, raw_msg) =
                    extract_tiiezhu_error(&bytes).unwrap_or((None, String::new()));
                let safe_msg =
                    self.format_http_error(status, code.as_deref(), &raw_msg, retry_after);
                return Err(TiiezhuClientError {
                    status: status.as_u16(),
                    code,
                    message: safe_msg,
                }
                .into());
            }

            let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| TiiezhuClientError {
                status: status.as_u16(),
                code: Some("invalid_json".into()),
                message: "Respons server Tiiezhu API bukan JSON valid.".into(),
            })?;
            return Ok(parsed);
        }

        Err(last_err.unwrap_or_else(|| anyhow!("Gagal menghubungi server Tiiezhu API.")))
    }

    // ============ v31: endpoint anggota (sesi anggota tzmbr_, kontrak v1.24) ============
    // Semua method di bawah memakai token sesi anggota sebagai Bearer — BUKAN
    // key layanan. Token tidak pernah di-log (lihat `scrub` & `errsafe`).

    /// Terbitkan sesi anggota 30 hari (v1.24 no. 23). Auth: key layanan bot
    /// (Owner atau `BOT_API_KEY`). Member tidak ditemukan → 404
    /// `member_not_found`; blacklist → 403 `member_blacklisted`.
    pub(crate) async fn issue_member_session(
        &self,
        telegram_user_id: i64,
        cancel: &CancellationToken,
    ) -> Result<MemberSession> {
        let auth = self
            .api_key
            .clone()
            .ok_or_else(|| anyhow!("Layanan belum dikonfigurasi, hubungi admin."))?;
        let v = self
            .api_post_json_with_auth(
                &format!("/v1/bot/members/{telegram_user_id}/session"),
                &serde_json::json!({}),
                Some(&auth),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons sesi anggota tidak sesuai kontrak v1.24.")
    }

    // ============ v34: AM Generator (endpoint Tiiezhu API sendiri) ============
    // Bot TIDAK memanggil NexaDev langsung dan TIDAK butuh NEXADEV_API_KEY —
    // key itu hanya hidup di .env server API. Auth: Bearer TIIEZHU_API_KEY
    // (key layanan bot), sama seperti endpoint anggota v31.
    // retry_transient=false: 429 rate limit API JANGAN di-retry.

    /// `POST /v1/am/send` {email, telegram_user_id, is_owner} — kirim magic
    /// link Alight Motion ke email.
    pub(crate) async fn am_send(
        &self,
        email: &str,
        telegram_user_id: i64,
        is_owner: bool,
        cancel: &CancellationToken,
    ) -> Result<AmApiResponse> {
        let v = self
            .api_post_json(
                "/v1/am/send",
                &AmSendRequest {
                    email: email.to_string(),
                    telegram_user_id,
                    is_owner,
                },
                true,
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/am/send tidak sesuai kontrak API.")
    }

    /// `POST /v1/am/verif` {email, link, telegram_user_id, is_owner} —
    /// verifikasi tautan auth Firebase.
    pub(crate) async fn am_verif(
        &self,
        email: &str,
        link: &str,
        telegram_user_id: i64,
        is_owner: bool,
        cancel: &CancellationToken,
    ) -> Result<AmApiResponse> {
        let v = self
            .api_post_json(
                "/v1/am/verif",
                &AmVerifRequest {
                    email: email.to_string(),
                    link: link.to_string(),
                    telegram_user_id,
                    is_owner,
                },
                true,
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/am/verif tidak sesuai kontrak API.")
    }

    /// `GET /v1/members/me` (token sesi anggota).
    pub(crate) async fn member_me(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<MemberMe> {
        let v = self
            .api_get_json_with_auth("/v1/members/me", &[], Some(token), cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/members/me tidak sesuai kontrak v1.24.")
    }

    /// `POST /v1/members/quota-gifts` {target, amount} (v1.23 no. 28).
    pub(crate) async fn member_send_gift(
        &self,
        token: &str,
        target: &str,
        amount: u32,
        cancel: &CancellationToken,
    ) -> Result<QuotaGift> {
        let v = self
            .api_post_json_with_auth(
                "/v1/members/quota-gifts",
                &serde_json::json!({"target": target, "amount": amount}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons kirim kuota tidak sesuai kontrak v1.23.")
    }

    /// `POST /v1/members/quota-requests/friend` {target, amount, note?} (v1.23 no. 29).
    pub(crate) async fn member_request_quota(
        &self,
        token: &str,
        target: &str,
        amount: u32,
        note: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<FriendQuotaRequest> {
        let mut body = serde_json::json!({"target": target, "amount": amount});
        if let Some(note) = note.filter(|n| !n.trim().is_empty()) {
            body["note"] = serde_json::json!(note);
        }
        let v = self
            .api_post_json_with_auth(
                "/v1/members/quota-requests/friend",
                &body,
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons minta kuota tidak sesuai kontrak v1.23.")
    }

    /// `GET /v1/members/quota-requests/friend/incoming` (v1.23 no. 31).
    pub(crate) async fn member_incoming_requests(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<FriendQuotaRequest>> {
        let v = self
            .api_get_json_with_auth(
                "/v1/members/quota-requests/friend/incoming",
                &[],
                Some(token),
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons permintaan masuk tidak sesuai kontrak v1.23.")
    }

    /// `POST /v1/members/quota-requests/friend/{id}/respond` {action} (v1.23 no. 31).
    pub(crate) async fn member_respond_request(
        &self,
        token: &str,
        id: &str,
        action: &str,
        cancel: &CancellationToken,
    ) -> Result<FriendQuotaRequest> {
        if !valid_path_id(id) {
            anyhow::bail!("ID tidak valid.");
        }
        let v = self
            .api_post_json_with_auth(
                &format!("/v1/members/quota-requests/friend/{id}/respond"),
                &serde_json::json!({"action": action}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v)
            .context("Respons jawab permintaan kuota tidak sesuai kontrak v1.23.")
    }

    /// `POST /v1/members/redeem` {code} (v1.23 no. 30).
    pub(crate) async fn member_redeem(
        &self,
        token: &str,
        code: &str,
        cancel: &CancellationToken,
    ) -> Result<QuotaGift> {
        let v = self
            .api_post_json_with_auth(
                "/v1/members/redeem",
                &serde_json::json!({"code": code}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons redeem tidak sesuai kontrak v1.23.")
    }

    /// `POST /v1/members/bug-reports` {feature, result, description?} (v1.23 no. 36).
    pub(crate) async fn member_bug_report(
        &self,
        token: &str,
        feature: &str,
        result: &str,
        description: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let mut body = serde_json::json!({"feature": feature, "result": result});
        if let Some(d) = description.filter(|d| !d.trim().is_empty()) {
            body["description"] = serde_json::json!(d);
        }
        self.api_post_json_with_auth("/v1/members/bug-reports", &body, Some(token), false, cancel)
            .await
    }

    /// `GET /v1/members/daily-bonus` (v1.24 no. 32).
    pub(crate) async fn member_daily_bonus_status(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<DailyBonusStatus> {
        let v = self
            .api_get_json_with_auth("/v1/members/daily-bonus", &[], Some(token), cancel)
            .await?;
        serde_json::from_value(v).context("Respons status bonus harian tidak sesuai kontrak v1.24.")
    }

    /// `POST /v1/members/daily-bonus` (v1.24 no. 32).
    pub(crate) async fn member_claim_daily_bonus(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<DailyBonusClaim> {
        let v = self
            .api_post_json_with_auth(
                "/v1/members/daily-bonus",
                &serde_json::json!({}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons klaim bonus harian tidak sesuai kontrak v1.24.")
    }

    /// `POST /v1/members/keys/{id}/reveal` (v1.24 no. 35).
    pub(crate) async fn member_reveal_key(
        &self,
        token: &str,
        key_id: &str,
        cancel: &CancellationToken,
    ) -> Result<RevealedKey> {
        if !valid_path_id(key_id) {
            anyhow::bail!("ID tidak valid.");
        }
        let v = self
            .api_post_json_with_auth(
                &format!("/v1/members/keys/{key_id}/reveal"),
                &serde_json::json!({}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons reveal key tidak sesuai kontrak v1.24.")
    }

    /// `POST /v1/members/keys/{id}/rotate` (v1.20+, dipakai no. 35).
    pub(crate) async fn member_rotate_key(
        &self,
        token: &str,
        key_id: &str,
        cancel: &CancellationToken,
    ) -> Result<RotatedKey> {
        if !valid_path_id(key_id) {
            anyhow::bail!("ID tidak valid.");
        }
        let v = self
            .api_post_json_with_auth(
                &format!("/v1/members/keys/{key_id}/rotate"),
                &serde_json::json!({}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons rotate key tidak sesuai kontrak v1.24.")
    }

    // ============ v37: permintaan jatah per key + keluar ============
    // Semua method di bawah memakai token sesi anggota sebagai Bearer.
    // Logout/revoke TIDAK boleh dibungkus `with_member_session` (member.rs):
    // retry-401 di sana akan menerbitkan sesi BARU diam-diam setelah token
    // dicabut — pemanggil wajib memakai token cache langsung (lihat
    // `member::cached_member_token`) lalu `forget_member_session`.

    /// `GET /v1/members/quota-requests` — daftar permintaan jatah ke owner
    /// milik sendiri saja (no. 162). Urutan terbaru dulu, maks 50.
    pub(crate) async fn member_list_quota_requests(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<QuotaRequest>> {
        let v = self
            .api_get_json_with_auth("/v1/members/quota-requests", &[], Some(token), cancel)
            .await?;
        serde_json::from_value(v)
            .context("Respons daftar permintaan kuota tidak sesuai kontrak API.")
    }

    /// `POST /v1/members/quota-requests/{id}/cancel` — batalkan permintaan
    /// yang masih `pending` (no. 162). Sudah diputuskan → 400
    /// `quota_request_not_pending`; id tidak ada/milik orang lain → 404.
    pub(crate) async fn member_cancel_quota_request(
        &self,
        token: &str,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<QuotaRequest> {
        if !valid_path_id(id) {
            anyhow::bail!("ID tidak valid.");
        }
        let v = self
            .api_post_json_with_auth(
                &format!("/v1/members/quota-requests/{id}/cancel"),
                &serde_json::json!({}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v)
            .context("Respons batal permintaan kuota tidak sesuai kontrak API.")
    }

    /// `POST /v1/members/keys/{id}/quota-requests` {amount, duration_days?, note?}
    /// (no. 164). `duration_days`: Some(30) = jatah harian 30 hari,
    /// None = total tanpa batas waktu. Permintaan masuk ke OWNER dan hanya
    /// bisa disetujui/ditolak lewat panel owner — API tidak memberi tahu
    /// pemohon saat keputusan keluar; status dicek lewat no. 162.
    pub(crate) async fn member_request_key_quota(
        &self,
        token: &str,
        key_id: &str,
        amount: u32,
        duration_days: Option<u32>,
        note: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<QuotaRequest> {
        let mut body = serde_json::json!({"amount": amount});
        if let Some(d) = duration_days {
            body["duration_days"] = serde_json::json!(d);
        }
        if let Some(n) = note.filter(|n| !n.trim().is_empty()) {
            body["note"] = serde_json::json!(n);
        }
        let v = self
            .api_post_json_with_auth(
                &format!("/v1/members/keys/{key_id}/quota-requests"),
                &body,
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons minta kuota key tidak sesuai kontrak API.")
    }

    /// `POST /v1/members/logout` — cabut HANYA token sesi yang dipakai saat
    /// ini (no. 165). Tanpa body.
    pub(crate) async fn member_logout(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<MemberLogoutResponse> {
        let v = self
            .api_post_json_with_auth(
                "/v1/members/logout",
                &serde_json::json!({}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons logout tidak sesuai kontrak API.")
    }

    /// `POST /v1/members/sessions/revoke-all` — cabut SEMUA sesi milik member
    /// di semua perangkat (no. 165). Tanpa body.
    pub(crate) async fn member_revoke_all_sessions(
        &self,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<MemberLogoutResponse> {
        let v = self
            .api_post_json_with_auth(
                "/v1/members/sessions/revoke-all",
                &serde_json::json!({}),
                Some(token),
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons cabut semua sesi tidak sesuai kontrak API.")
    }

    // Never retry automatically: OTP request endpoints enforce strict per-email/IP rate limits.
    pub(crate) async fn member_email_otp_request(
        &self,
        email: &str,
        accept_lang: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<EmailOtpRequestResponse> {
        let v = self
            .api_post_json_with_auth_timeout(
                "/v1/members/email-otp/request",
                &serde_json::json!({"email": email}),
                None,
                accept_lang,
                false,
                API_REQUEST_TIMEOUT,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/members/email-otp/request tidak valid.")
    }

    // Never retry automatically; caller passes cached member session token when available.
    pub(crate) async fn member_email_otp_verify(
        &self,
        email: &str,
        code: &str,
        member_token: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<EmailOtpVerifyResponse> {
        let v = self
            .api_post_json_with_auth_timeout(
                "/v1/members/email-otp/verify",
                &serde_json::json!({"email": email, "code": code}),
                member_token,
                None,
                false,
                API_REQUEST_TIMEOUT,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/members/email-otp/verify tidak valid.")
    }

    fn format_http_error(
        &self,
        status: StatusCode,
        code: Option<&str>,
        raw_msg: &str,
        retry_after: Option<u64>,
    ) -> String {
        match status.as_u16() {
            401 => match code {
                Some("key_revoked") => {
                    "Kunci Tiiezhu API telah dicabut. Hubungi admin bot untuk mengganti kunci."
                        .into()
                }
                _ => "Autentikasi Tiiezhu API gagal (kunci tidak valid atau belum diatur). Hubungi admin bot.".into(),
            },
            403 => match code {
                Some("member_blocked") => {
                    let cleaned = self.scrub(raw_msg.trim());
                    if cleaned.is_empty() {
                        "Akun anggota Anda diblokir oleh owner.".into()
                    } else {
                        cleaned
                    }
                }
                Some("member_deactivated") => {
                    let cleaned = self.scrub(raw_msg.trim());
                    if cleaned.is_empty() {
                        "Akun anggota Anda sedang dinonaktifkan sementara oleh owner.".into()
                    } else {
                        cleaned
                    }
                }
                Some("member_blacklisted") => {
                    let cleaned = self.scrub(raw_msg.trim());
                    if cleaned.is_empty() {
                        "Akun anggota Anda masuk daftar blacklist.".into()
                    } else {
                        cleaned
                    }
                }
                Some("bypass_key_forbidden") => {
                    "🔒 Layanan bypass hanya tersedia untuk API key Owner atau bot. Hubungi admin bot."
                        .into()
                }
                _ => "Kunci Tiiezhu API tidak memiliki izin scope untuk fitur ini.".into(),
            },
            422 => {
                let cleaned = self.scrub(raw_msg.trim());
                match code {
                    Some("captcha_detected") => {
                        if cleaned.is_empty() {
                            "🛡️ Tautan dilindungi CAPTCHA / Cloudflare Turnstile. Layanan ini tidak melewati CAPTCHA.".into()
                        } else {
                            format!("🛡️ CAPTCHA terdeteksi — {cleaned}")
                        }
                    }
                    Some("login_required") => {
                        if cleaned.is_empty() {
                            "🔒 Tautan memerlukan login, paywall, atau DRM sehingga tidak dapat dibypass.".into()
                        } else {
                            format!("🔒 Login/paywall diperlukan — {cleaned}")
                        }
                    }
                    Some("response_too_large") => {
                        if cleaned.is_empty() {
                            "📦 Halaman tujuan terlalu besar untuk diproses.".into()
                        } else {
                            cleaned
                        }
                    }
                    Some("unsupported") => {
                        if cleaned.is_empty() {
                            "ℹ️ Shortlink/halaman ini belum didukung oleh layanan bypass.".into()
                        } else {
                            cleaned
                        }
                    }
                    _ if !cleaned.is_empty() => cleaned,
                    _ => "Permintaan tidak dapat diproses oleh Tiiezhu API (HTTP 422).".into(),
                }
            }
            429 => {
                if matches!(
                    code,
                    Some(
                        "register_attempts_exceeded"
                            | "register_code_attempts_exceeded"
                            | "telegram_phone_rate_limited"
                    )
                ) {
                    let cleaned = self.scrub(raw_msg.trim());
                    if !cleaned.is_empty() {
                        return cleaned;
                    }
                }
                if let Some(secs) = retry_after {
                    format!(
                        "Kuota atau batas kecepatan Tiiezhu API tercapai. Coba lagi dalam {secs} detik."
                    )
                } else {
                    "Kuota harian atau batas kecepatan Tiiezhu API tercapai. Coba lagi nanti."
                        .into()
                }
            }
            400 | 404 => {
                let cleaned = self.scrub(raw_msg.trim());
                if cleaned.is_empty() {
                    format!(
                        "Permintaan ditolak oleh Tiiezhu API (HTTP {}).",
                        status.as_u16()
                    )
                } else {
                    cleaned
                }
            }
            _ => {
                let cleaned = self.scrub(raw_msg.trim());
                if cleaned.is_empty() {
                    format!(
                        "Server Tiiezhu API mengalami gangguan (HTTP {}).",
                        status.as_u16()
                    )
                } else {
                    cleaned
                }
            }
        }
    }

    // ------------------------------------------------------------------------
    // Tiiezhu API v1 Endpoints
    // ------------------------------------------------------------------------

    /// `GET /health`
    pub async fn health(&self, cancel: &CancellationToken) -> Result<HealthResponse> {
        let v = self.api_get_json("/health", &[], false, cancel).await?;
        serde_json::from_value(v).context("Respons /health Tiiezhu API tidak valid")
    }

    /// `GET /v1/usage/me`
    pub async fn usage_me(&self, cancel: &CancellationToken) -> Result<UsageMeResponse> {
        let v = self.api_get_json("/v1/usage/me", &[], true, cancel).await?;
        serde_json::from_value(v).context("Respons /v1/usage/me Tiiezhu API tidak valid")
    }

    /// `GET /v1/public-info` (tanpa auth: info batas anggota, bot_username, waktu reset WIB)
    pub async fn public_info(&self, cancel: &CancellationToken) -> Result<PublicInfoResponse> {
        let v = self
            .api_get_json("/v1/public-info", &[], false, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/public-info Tiiezhu API tidak valid")
    }

    /// `POST /v1/members/register/confirm` (auth: API key scope `all`, BUKAN ADMIN_TOKEN).
    /// Kode pendaftaran & login_token tidak pernah dicetak ke log atau error.
    pub async fn confirm_member_register(
        &self,
        code: &str,
        telegram_user_id: i64,
        username: Option<&str>,
        first_name: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<MemberRegisterConfirmResponse> {
        let trimmed = code.trim();
        if trimmed.is_empty()
            || trimmed.len() > 32
            || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            bail!("Kode pendaftaran tidak valid. Minta kode baru dari Dashboard Anggota.");
        }
        if telegram_user_id <= 0 {
            bail!("ID Telegram tidak valid untuk pendaftaran anggota.");
        }
        let clean_user = username
            .map(str::trim)
            .map(|u| u.trim_start_matches('@'))
            .filter(|u| !u.is_empty());
        let clean_name = first_name.map(str::trim).filter(|n| !n.is_empty());
        let req = MemberRegisterConfirmRequest {
            code: trimmed,
            telegram_user_id,
            username: clean_user,
            first_name: clean_name,
        };
        let v = self
            .api_post_json("/v1/members/register/confirm", &req, true, false, cancel)
            .await
            .map_err(|e| {
                // Pastikan kode pendaftaran mentah tidak pernah terbawa ke pesan error.
                let cleaned = e.to_string().replace(trimmed, "[REDACTED]");
                if let Some(ce) = e.downcast_ref::<TiiezhuClientError>() {
                    anyhow::Error::new(TiiezhuClientError {
                        status: ce.status,
                        code: ce.code.clone(),
                        message: cleaned,
                    })
                } else {
                    anyhow!(cleaned)
                }
            })?;
        serde_json::from_value(v)
            .context("Respons /v1/members/register/confirm Tiiezhu API tidak valid")
    }

    /// `POST /v1/bypass` (v1.12, scope: `download`).
    /// Error deterministik seperti `422 captcha_detected` & `422 login_required` diteruskan jujur.
    pub async fn bypass_link(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<BypassApiResponse> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        let req = BypassApiRequest { url: &clean };
        let v = self
            .api_post_json("/v1/bypass", &req, true, true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/bypass Tiiezhu API tidak valid")
    }

    /// `POST /v1/apple-music` (v1.13, scope: `music`).
    pub async fn resolve_apple_music(
        &self,
        raw_url: &str,
        resolve_audio: bool,
        cancel: &CancellationToken,
    ) -> Result<AppleMusicApiResponse> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        let req = AppleMusicApiRequest {
            url: &clean,
            resolve_audio,
        };
        let v = self
            .api_post_json("/v1/apple-music", &req, true, true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/apple-music Tiiezhu API tidak valid")
    }

    /// `POST /v1/ampreset/search` (v1.13, scope: `media`).
    pub async fn search_ampresets(
        &self,
        raw_query: &str,
        limit: Option<u32>,
        cancel: &CancellationToken,
    ) -> Result<AmPresetSearchApiResponse> {
        let query = validate_query(raw_query)?;
        let req = AmPresetSearchApiRequest {
            query: &query,
            limit: limit.map(|n| n.clamp(1, 30)),
        };
        let v = self
            .api_post_json("/v1/ampreset/search", &req, true, true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/ampreset/search Tiiezhu API tidak valid")
    }

    /// `GET /v1/download?url=<url>`
    pub async fn download_info(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<DownloadInfoResponse> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        let v = self
            .api_get_json("/v1/download", &[("url", &clean)], true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/download Tiiezhu API tidak valid")
    }

    /// `GET /v1/download/capcut?url=<url>` (v44, API v1.30 no. 196 —
    /// scrape template-detail primer, fallback yt-dlp di server) ->
    /// fallback `GET /v1/capcut` lama (yt-dlp) bila endpoint baru gagal
    /// transien. Pemanggil (`start_capcut`) masih punya fallback lokal.
    pub async fn resolve_capcut(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<CapCutApiResponse> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        match self
            .api_get_json("/v1/download/capcut", &[("url", &clean)], true, cancel)
            .await
        {
            Ok(v) => serde_json::from_value(v)
                .context("Respons /v1/download/capcut Tiiezhu API tidak valid"),
            Err(e) if !can_fallback_after_api_err(&e) => Err(e),
            Err(e) => {
                tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/download/capcut gagal, mencoba /v1/capcut lama");
                let v = self
                    .api_get_json("/v1/capcut", &[("url", &clean)], true, cancel)
                    .await?;
                serde_json::from_value(v).context("Respons /v1/capcut Tiiezhu API tidak valid")
            }
        }
    }

    /// `GET /v1/mediafire?url=<url>`
    pub async fn resolve_mediafire(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<MediaFireApiResponse> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        let v = self
            .api_get_json("/v1/mediafire", &[("url", &clean)], true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/mediafire Tiiezhu API tidak valid")
    }

    /// `GET /v1/spotify?url=<url>[&resolve_audio=true]`
    pub async fn resolve_spotify(
        &self,
        raw_url: &str,
        resolve_audio: bool,
        cancel: &CancellationToken,
    ) -> Result<SpotifyApiResponse> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        let flag = if resolve_audio { "true" } else { "false" };
        let v = self
            .api_get_json(
                "/v1/spotify",
                &[("url", &clean), ("resolve_audio", flag)],
                true,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/spotify Tiiezhu API tidak valid")
    }

    /// `GET /v1/pinterest?url=<url>`
    pub async fn resolve_pinterest(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<PinterestApiResponse> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        let v = self
            .api_get_json("/v1/pinterest", &[("url", &clean)], true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/pinterest Tiiezhu API tidak valid")
    }

    /// `GET /v1/stalk/tiktok?username=<username>`
    pub async fn stalk_tiktok_api(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let v = self
            .api_get_json("/v1/stalk/tiktok", &[("username", username)], true, cancel)
            .await?;
        let resp: TikTokProfileApiResponse = serde_json::from_value(v)
            .context("Respons /v1/stalk/tiktok Tiiezhu API tidak valid")?;
        Ok(tiktok_api_to_profile(resp))
    }

    /// `GET /v1/stalk/instagram?username=<username>`
    pub async fn stalk_instagram_api(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let v = self
            .api_get_json(
                "/v1/stalk/instagram",
                &[("username", username)],
                true,
                cancel,
            )
            .await?;
        let resp: InstagramProfileApiResponse = serde_json::from_value(v)
            .context("Respons /v1/stalk/instagram Tiiezhu API tidak valid")?;
        Ok(instagram_api_to_profile(resp))
    }

    /// Story Instagram aktif via scraperapi.to; cache 6 jam, maks 20 percobaan/hari UTC.
    /// Satu percobaan request tanpa retry; kegagalan juga memakai jatah harian.
    pub async fn fetch_ig_stories(
        &self,
        raw_username: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<InstagramStory>> {
        let username = validate_social_username(raw_username, SocialPlatform::Instagram)?;
        let now = Instant::now();
        if let Some(cached) = self
            .stalk_cache
            .lock()
            .unwrap()
            .get_ig_stories(&username, now)
        {
            return Ok(cached);
        }
        let Some(key) = self.scraperapi_to_key.as_deref() else {
            bail!("IG Story belum dikonfigurasi, hubungi admin.");
        };
        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }

        let body = serde_json::json!({ "username": username }).to_string();
        let req = self
            .public_http
            .post(SCRAPERAPI_STORIES_URL)
            .bearer_auth(key)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .timeout(Duration::from_secs(30));

        // Reservasi sebelum send, dalam lock yang sama dengan pemeriksaan batas.
        if !ig_stories_reserve_daily_call() {
            bail!("Batas harian IG Story tercapai (maks {IG_STORIES_MAX_DAILY_CALLS} panggilan upstream/hari UTC). Coba lagi besok.");
        }

        let resp_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = req.send() => r,
        };
        let resp = resp_res.map_err(|err| {
            anyhow::anyhow!(
                "Gagal menghubungi layanan: {}",
                self.scrub(&err.to_string())
            )
        })?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            bail!("Layanan menolak permintaan (401/403), hubungi admin.");
        }
        if status == StatusCode::PAYMENT_REQUIRED || status == StatusCode::TOO_MANY_REQUESTS {
            bail!("Kuota layanan habis atau terkena batas kecepatan (402/429). Coba lagi nanti.");
        }
        if !status.is_success() {
            bail!("Layanan mengembalikan HTTP {status}. Coba lagi nanti.");
        }

        let bytes_result = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await;
        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }
        let bytes = bytes_result.map_err(|err| {
            anyhow::anyhow!(
                "Gagal membaca respons layanan: {}",
                self.scrub(&err.to_string())
            )
        })?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|err| {
            anyhow::anyhow!(
                "Respons layanan bukan JSON yang valid: {}",
                self.scrub(&err.to_string())
            )
        })?;
        let stories = parse_scraperapi_stories_json(&v).map_err(|err| {
            tracing::warn!(
                shape = %describe_json_shape(&v),
                "stories parse failed"
            );
            anyhow::anyhow!("{}", self.scrub(&err.to_string()))
        })?;
        self.stalk_cache
            .lock()
            .unwrap()
            .put_ig_stories(username, stories.clone(), Instant::now());
        Ok(stories)
    }

    /// Profil publik Instagram via scraperapi.to `POST /scrape/instagram-scraper/userInfo`
    /// (memakai `SCRAPERAPI_TO_KEY` yang sama dengan `/igstory`, cache 6 jam, berbagi batas
    /// 20 panggilan/hari UTC, tanpa retry dan tanpa login/cookie Instagram).
    async fn fetch_instagram_profile_scraperapi(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        self.fetch_instagram_profile_scraperapi_from_url(username, SCRAPERAPI_USER_INFO_URL, cancel)
            .await
    }

    pub(crate) async fn fetch_instagram_profile_scraperapi_from_url(
        &self,
        raw_username: &str,
        endpoint_url: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let username = validate_social_username(raw_username, SocialPlatform::Instagram)?;
        let cache_key = username.to_ascii_lowercase();
        let now = Instant::now();
        if let Some(cached) = self
            .stalk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_instagram(&cache_key, now)
        {
            return Ok(cached);
        }
        let Some(key) = self.scraperapi_to_key.as_deref() else {
            bail!("Fitur ini belum dikonfigurasi, hubungi admin.");
        };
        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }

        let body = serde_json::json!({ "username": username }).to_string();
        let req = self
            .public_http
            .post(endpoint_url)
            .bearer_auth(key)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .timeout(Duration::from_secs(30));

        if !ig_stories_reserve_daily_call() {
            bail!(
                "Batas harian layanan tercapai (maks {IG_STORIES_MAX_DAILY_CALLS} panggilan upstream/hari UTC untuk /igstory & /stalk ig). Coba lagi besok."
            );
        }

        let resp_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = req.send() => r,
        };
        let resp = resp_res.map_err(|err| {
            anyhow::anyhow!(
                "Gagal menghubungi layanan: {}",
                self.scrub(&err.to_string())
            )
        })?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            bail!("Layanan menolak permintaan (401/403), hubungi admin.");
        }
        if status == StatusCode::NOT_FOUND {
            bail!("Profil publik Instagram '@{username}' tidak ditemukan.");
        }
        if status == StatusCode::PAYMENT_REQUIRED || status == StatusCode::TOO_MANY_REQUESTS {
            bail!("Kuota layanan habis atau terkena batas kecepatan (402/429). Coba lagi nanti.");
        }
        if !status.is_success() {
            bail!("Layanan mengembalikan HTTP {status}. Coba lagi nanti.");
        }

        let bytes_result = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await;
        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }
        let bytes = bytes_result.map_err(|err| {
            anyhow::anyhow!(
                "Gagal membaca respons layanan: {}",
                self.scrub(&err.to_string())
            )
        })?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|err| {
            anyhow::anyhow!(
                "Respons layanan bukan JSON yang valid: {}",
                self.scrub(&err.to_string())
            )
        })?;
        let prof = parse_scraperapi_user_info_json(&v, &username)
            .map_err(|err| anyhow::anyhow!("{}", self.scrub(&err.to_string())))?;
        self.stalk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put_instagram_with_ttl(
                cache_key,
                prof.clone(),
                Instant::now(),
                IG_STORIES_CACHE_TTL,
            );
        Ok(prof)
    }

    /// `GET /v1/stalk/discord?id=<user_id>`
    pub async fn stalk_discord_api(
        &self,
        user_id: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let v = self
            .api_get_json("/v1/stalk/discord", &[("id", user_id)], true, cancel)
            .await?;
        let resp: DiscordProfileApiResponse = serde_json::from_value(v)
            .context("Respons /v1/stalk/discord Tiiezhu API tidak valid")?;
        Ok(discord_api_to_profile(resp))
    }

    // ------------------------------------------------------------------------
    // Tiiezhu API v1.7 Endpoints (API-first + fallback lokal / pesan jujur)
    // ------------------------------------------------------------------------

    /// `GET /v1/facebook?url=<url>` (scope: `download`).
    pub async fn resolve_facebook(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<FacebookVideoApiResponse> {
        let clean = validate_facebook_url(raw_url)?;
        let v = self
            .api_get_json("/v1/facebook", &[("url", &clean)], true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/facebook Tiiezhu API tidak valid")
    }

    /// `GET /v1/download/x-video?url=<url>` (v44, API v1.30 — alias
    /// tipis `/v1/twitter`, resolver yang sama) -> fallback
    /// `GET /v1/twitter` -> fallback `api.fxtwitter.com` lokal.
    pub async fn resolve_twitter(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<TwitterVideoApiResponse> {
        let (clean, user, tweet_id) = validate_twitter_status_url(raw_url)?;
        if self.is_configured() {
            match self
                .api_get_json("/v1/download/x-video", &[("url", &clean)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(resp) = serde_json::from_value::<TwitterVideoApiResponse>(v) {
                        return Ok(resp);
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/download/x-video gagal, mencoba /v1/twitter");
                }
            }
            match self
                .api_get_json("/v1/twitter", &[("url", &clean)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(resp) = serde_json::from_value::<TwitterVideoApiResponse>(v) {
                        return Ok(resp);
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/twitter gagal, mencoba fallback FxTwitter lokal");
                }
            }
        }
        self.resolve_twitter_fxtwitter_local(&user, &tweet_id, cancel)
            .await
    }

    async fn resolve_twitter_fxtwitter_local(
        &self,
        fallback_user: &str,
        tweet_id: &str,
        cancel: &CancellationToken,
    ) -> Result<TwitterVideoApiResponse> {
        let fx_url = format!("https://api.fxtwitter.com/{fallback_user}/status/{tweet_id}");
        let clean_fx = crate::ssrf::validate_public_url(&fx_url).await?;
        let resp = self
            .send_public_get(
                Url::parse(&clean_fx).context("URL FxTwitter tidak valid")?,
                Some(BOT_USER_AGENT),
                None,
                cancel,
            )
            .await?;
        let status = resp.status().as_u16();
        if status == 404 {
            bail!("Tweet dengan ID '{tweet_id}' tidak ditemukan atau akun bersifat privat.");
        }
        if status == 401 || status == 403 {
            bail!("Tweet ini dibatasi (akun privat/NSFW/wajib login X) sehingga tidak dapat diunduh tanpa akun X.");
        }
        if !(200..300).contains(&status) {
            bail!("Layanan lookup video Twitter/X mengembalikan HTTP {status}.");
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        parse_fxtwitter_tweet_local(fallback_user, tweet_id, &bytes)
    }

    /// `GET /v1/download/tiktok-mp3?url=<url>` (v44, API v1.30 no. 194,
    /// scope `download`): MP3 video TikTok. Dipakai `/dl <url> mp3` bila
    /// tautannya video TikTok — tanpa yt-dlp lokal. Gagal transien
    /// diteruskan sebagai error (pemanggil menampilkan pesan + tombol
    /// "Coba lagi"; API sendiri sudah punya fallback yt-dlp di server).
    pub async fn resolve_tiktok_mp3(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<TikTokMp3ApiResponse> {
        // Validasi bentuk saja (tanpa DNS): bot tidak pernah mengambil
        // URL user ini langsung — URL hanya diteruskan sebagai parameter
        // ke API tepercaya, dan `audio_url` hasil API divalidasi SSRF
        // lagi saat diunduh (`download_media_to_dir`).
        let clean = omniget::validate_url(raw_url)?;
        if !is_tiktok_video_url(&clean) {
            bail!("Tautan harus berupa video TikTok (tiktok.com/…/video/… atau vt/vm.tiktok.com).");
        }
        let v = self
            .api_get_json("/v1/download/tiktok-mp3", &[("url", &clean)], true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/download/tiktok-mp3 Tiiezhu API tidak valid")
    }

    /// `GET /v1/soundcloud?url=<url>` (scope: `download`).
    pub async fn resolve_soundcloud(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<SoundCloudApiResponse> {
        let clean = validate_soundcloud_url(raw_url)?;
        let v = self
            .api_get_json("/v1/soundcloud", &[("url", &clean)], true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/soundcloud Tiiezhu API tidak valid")
    }

    /// `GET /v1/gdrive?url=<url>` (scope: `media`) -> fallback lokal konversi direct link publik.
    pub async fn resolve_gdrive(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<GDriveApiResponse> {
        let (clean, file_id, workspace_kind) = validate_gdrive_url(raw_url)?;
        if self.is_configured() {
            match self
                .api_get_json("/v1/gdrive", &[("url", &clean)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(resp) = serde_json::from_value::<GDriveApiResponse>(v) {
                        return Ok(resp);
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/gdrive gagal, memakai fallback direct link lokal");
                }
            }
        }
        Ok(build_gdrive_local_fallback(
            &clean,
            &file_id,
            workspace_kind,
        ))
    }

    /// `GET /v1/stalk/github?username=<username>` (scope: `stalk`).
    pub async fn stalk_github_api(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let v = self
            .api_get_json("/v1/stalk/github", &[("username", username)], true, cancel)
            .await?;
        let resp: GitHubProfileApiResponse = serde_json::from_value(v)
            .context("Respons /v1/stalk/github Tiiezhu API tidak valid")?;
        Ok(github_api_to_profile(resp))
    }

    /// `GET /v1/stalk/youtube?channel=<channel>` (scope: `stalk`).
    pub async fn stalk_youtube(
        &self,
        raw_channel: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let channel = validate_youtube_channel_input(raw_channel)?;
        if !self.is_configured() {
            bail!("Stalker YouTube belum dikonfigurasi, hubungi admin.");
        }
        let v = self
            .api_get_json("/v1/stalk/youtube", &[("channel", &channel)], true, cancel)
            .await?;
        let resp: YouTubeChannelApiResponse = serde_json::from_value(v)
            .context("Respons /v1/stalk/youtube Tiiezhu API tidak valid")?;
        Ok(youtube_api_to_profile(resp))
    }

    /// `GET /v1/stalk/spotify?id=<id>[&kind=<artist|user>]` (scope: `stalk`).
    pub async fn stalk_spotify(
        &self,
        raw_input: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let (id, kind) = parse_spotify_stalk_input(raw_input)?;
        if !self.is_configured() {
            bail!("Stalker Spotify belum dikonfigurasi, hubungi admin.");
        }
        let mut params: Vec<(&str, &str)> = vec![("id", &id)];
        if let Some(ref k) = kind {
            params.push(("kind", k));
        }
        let v = self
            .api_get_json("/v1/stalk/spotify", &params, true, cancel)
            .await?;
        let resp: SpotifyProfileApiResponse = serde_json::from_value(v)
            .context("Respons /v1/stalk/spotify Tiiezhu API tidak valid")?;
        Ok(spotify_api_to_profile(resp))
    }

    /// `GET /v1/stalk/telegram?username=|phone=|id=` (scope: `stalk`) -> fallback t.me preview publik untuk username.
    pub async fn stalk_telegram(
        &self,
        raw_input: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let target = parse_telegram_lookup_input(raw_input)?;
        match target {
            TelegramLookupTarget::Phone(phone) => {
                if !self.is_configured() {
                    bail!(
                        "Pencarian Telegram lewat nomor telepon butuh Tiiezhu API (scope 'stalk') dengan sesi MTProto aktif di server. Khusus satu nomor publik/dengan izin pemilik (tanpa bulk)."
                    );
                }
                if let Err(wait_secs) = self
                    .stalk_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .try_reserve_telegram_phone(Instant::now())
                {
                    bail!(
                        "⏳ Batas pengecekan nomor Telegram tercapai (maks. 1 permintaan per 3 detik). Coba lagi dalam {wait_secs} detik."
                    );
                }
                let v = self
                    .api_get_json(
                        "/v1/stalk/telegram/phone",
                        &[("phone", &phone)],
                        true,
                        cancel,
                    )
                    .await?;
                let resp: TelegramStalkApiResponse = serde_json::from_value(v)
                    .context("Respons /v1/stalk/telegram/phone Tiiezhu API tidak valid")?;
                Ok(telegram_api_to_profile(resp))
            }
            TelegramLookupTarget::UserId(uid) => {
                if !self.is_configured() {
                    bail!(
                        "Lookup Telegram via User ID numerik membutuhkan Tiiezhu API (scope 'stalk') dengan sesi MTProto aktif di server."
                    );
                }
                let v = self
                    .api_get_json("/v1/stalk/telegram/id", &[("id", &uid)], true, cancel)
                    .await?;
                let resp: TelegramStalkApiResponse = serde_json::from_value(v)
                    .context("Respons /v1/stalk/telegram/id Tiiezhu API tidak valid")?;
                Ok(telegram_api_to_profile(resp))
            }
            TelegramLookupTarget::Username(username) => {
                if self.is_configured() {
                    match self
                        .api_get_json(
                            "/v1/stalk/telegram",
                            &[("username", &username)],
                            true,
                            cancel,
                        )
                        .await
                    {
                        Ok(v) => {
                            if let Ok(resp) = serde_json::from_value::<TelegramStalkApiResponse>(v)
                            {
                                return Ok(telegram_api_to_profile(resp));
                            }
                        }
                        Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                        Err(e) => {
                            tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/stalk/telegram gagal, memakai fallback preview publik t.me");
                        }
                    }
                }
                self.stalk_telegram_public_local(&username, cancel).await
            }
        }
    }

    async fn stalk_telegram_public_local(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let raw_url = format!("https://t.me/{username}");
        let clean = crate::ssrf::validate_public_url(&raw_url).await?;
        let resp = self
            .send_public_get(
                Url::parse(&clean).context("URL t.me tidak valid")?,
                Some(BROWSER_USER_AGENT),
                None,
                cancel,
            )
            .await?;
        if !resp.status().is_success() {
            bail!(
                "Halaman publik t.me/@{username} mengembalikan HTTP {}.",
                resp.status().as_u16()
            );
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let html = String::from_utf8_lossy(&bytes);
        parse_telegram_public_html(&html, username)
    }

    /// `GET /v1/terabox?url=<clean_url>` (scope: `download`).
    pub async fn terabox_api(
        &self,
        clean_url: &str,
        surl: &str,
        cancel: &CancellationToken,
    ) -> Result<TeraboxInfo> {
        let v = self
            .api_get_json("/v1/terabox", &[("url", clean_url)], true, cancel)
            .await?;
        let resp: TeraboxApiResponse =
            serde_json::from_value(v).context("Respons /v1/terabox Tiiezhu API tidak valid")?;
        let mut files: Vec<TeraboxFile> = resp
            .files
            .into_iter()
            .map(|f| TeraboxFile {
                filename: f.filename,
                size_bytes: f.size_bytes.unwrap_or(0),
                dlink: f.direct_download_url,
                is_dir: f.is_dir,
            })
            .collect();
        if files.is_empty() && !resp.filename.trim().is_empty() {
            files.push(TeraboxFile {
                filename: resp.filename,
                size_bytes: resp.size_bytes.unwrap_or(0),
                dlink: resp.direct_download_url,
                is_dir: false,
            });
        }
        if files.is_empty() {
            bail!("Tautan Terabox tidak berisi file yang dapat diakses.");
        }
        Ok(TeraboxInfo {
            share_url: if resp.share_url.trim().is_empty() {
                clean_url.to_string()
            } else {
                resp.share_url
            },
            surl: if resp.shorturl.trim().is_empty() {
                surl.to_string()
            } else {
                resp.shorturl
            },
            files,
        })
    }

    // ------------------------------------------------------------------------
    // Stalker Media Sosial (Tiiezhu API utama + fallback lokal SSRF-guarded)
    // ------------------------------------------------------------------------

    pub async fn stalk_social(
        &self,
        platform: SocialPlatform,
        raw_input: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        match platform {
            SocialPlatform::Twitter => self.stalk_twitter(raw_input, cancel).await,
            SocialPlatform::YouTube => self.stalk_youtube(raw_input, cancel).await,
            SocialPlatform::Spotify => self.stalk_spotify(raw_input, cancel).await,
            SocialPlatform::Telegram => self.stalk_telegram(raw_input, cancel).await,
            SocialPlatform::Discord => {
                let user_id = validate_discord_input(raw_input)?;
                if self.is_configured() {
                    match self.stalk_discord_api(&user_id, cancel).await {
                        Ok(prof) => return Ok(prof),
                        Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                        Err(e) => {
                            tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/stalk/discord gagal, mencoba fallback lokal");
                        }
                    }
                }
                self.stalk_discord_local(&user_id, cancel).await
            }
            SocialPlatform::TikTok => {
                let username = validate_social_username(raw_input, SocialPlatform::TikTok)?;
                let cache_key = username.to_ascii_lowercase();
                if let Some(cached) = self
                    .stalk_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_tiktok(&cache_key, Instant::now())
                {
                    return Ok(cached);
                }
                if self.is_configured() {
                    match self.stalk_tiktok_api(&username, cancel).await {
                        Ok(prof) => {
                            crate::lock_or_recover(&self.stalk_cache).put_tiktok(
                                cache_key,
                                prof.clone(),
                                Instant::now(),
                            );
                            return Ok(prof);
                        }
                        Err(e) if !can_fallback_stalk_api_err(&e) => return Err(e),
                        Err(e) => {
                            tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/stalk/tiktok gagal, mencoba fallback publik gratis");
                        }
                    }
                }
                let prof = self.stalk_tiktok_local(&username, cancel).await?;
                crate::lock_or_recover(&self.stalk_cache).put_tiktok(
                    cache_key,
                    prof.clone(),
                    Instant::now(),
                );
                Ok(prof)
            }
            SocialPlatform::Instagram => {
                let username = validate_social_username(raw_input, SocialPlatform::Instagram)?;
                let cache_key = username.to_ascii_lowercase();
                if let Some(cached) = self
                    .stalk_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_instagram(&cache_key, Instant::now())
                {
                    return Ok(cached);
                }
                let mut api_saw_429 = false;
                if self.is_configured() {
                    match self.stalk_instagram_api(&username, cancel).await {
                        Ok(prof) => {
                            crate::lock_or_recover(&self.stalk_cache).put_instagram(
                                cache_key,
                                prof.clone(),
                                Instant::now(),
                            );
                            return Ok(prof);
                        }
                        Err(e) if !can_fallback_stalk_api_err(&e) => return Err(e),
                        Err(e) => {
                            let es = e.to_string();
                            if es.contains("429") {
                                api_saw_429 = true;
                            }
                            tracing::warn!(error = %self.scrub(&es), "Tiiezhu API /v1/stalk/instagram gagal, mencoba fallback lokal");
                        }
                    }
                }
                match self.fetch_instagram_public_profile(&username, cancel).await {
                    Ok(prof) => Ok(prof),
                    Err(local_err) => {
                        if self.scraperapi_to_key.is_some() {
                            match self
                                .fetch_instagram_profile_scraperapi(&username, cancel)
                                .await
                            {
                                Ok(prof) => return Ok(prof),
                                Err(sa_err) => {
                                    tracing::warn!(
                                        error = %self.scrub(&sa_err.to_string()),
                                        "Fallback profil IG gagal"
                                    );
                                    return Err(sa_err);
                                }
                            }
                        }
                        if api_saw_429 && !local_err.to_string().contains("429") {
                            bail!(
                                "⏳ Instagram sedang membatasi permintaan sementara dari IP server (HTTP 429 / dinding login, tanpa cookies). Coba lagi nanti, "
                            );
                        }
                        Err(local_err)
                    }
                }
            }
            SocialPlatform::GitHub => {
                let username = validate_social_username(raw_input, SocialPlatform::GitHub)?;
                if self.is_configured() {
                    match self.stalk_github_api(&username, cancel).await {
                        Ok(prof) => return Ok(prof),
                        Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                        Err(e) => {
                            tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/stalk/github gagal, mencoba fallback api.github.com lokal");
                        }
                    }
                }
                self.fetch_github_public_profile(&username, cancel).await
            }
        }
    }

    async fn stalk_tiktok_local(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let mut honest_not_found: Option<String> = None;

        // Sumber cadangan 1: UtilityHub public endpoint (gratis, tanpa API key, 1 request sopan).
        if let Ok(uh_url) =
            Url::parse_with_params(UTILITYHUB_TIKTOK_STALK_URL, &[("username", username)])
        {
            if let Ok(clean_uh) = crate::ssrf::validate_public_url(uh_url.as_str()).await {
                if let Ok(parsed_uh) = Url::parse(&clean_uh) {
                    let req = self
                        .public_http
                        .get(parsed_uh)
                        .header(USER_AGENT, BOT_USER_AGENT)
                        .header("Accept", "application/json")
                        .timeout(Duration::from_secs(15));
                    let resp_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
                        r = req.send() => r,
                    };
                    if let Ok(resp) = resp_res {
                        if resp.status().is_success() {
                            if let Ok(bytes) =
                                read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await
                            {
                                if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                                    match parse_utilityhub_tiktok_json(&v, username) {
                                        Ok(prof) => return Ok(prof),
                                        Err(e) => {
                                            let msg = e.to_string();
                                            if msg.to_ascii_lowercase().contains("tidak ditemukan")
                                            {
                                                honest_not_found = Some(msg);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }

        // Sumber cadangan 2: tikwm public JSON API (hanya bila mengembalikan JSON bersih tanpa challenge).
        if honest_not_found.is_none() {
            if let Ok(tw_url) =
                Url::parse_with_params(TIKWM_USER_INFO_URL, &[("unique_id", username)])
            {
                if let Ok(clean_tw) = crate::ssrf::validate_public_url(tw_url.as_str()).await {
                    if let Ok(parsed_tw) = Url::parse(&clean_tw) {
                        let req = self
                            .public_http
                            .get(parsed_tw)
                            .header(USER_AGENT, BOT_USER_AGENT)
                            .header("Accept", "application/json")
                            .timeout(Duration::from_secs(10));
                        let resp_res = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
                            r = req.send() => r,
                        };
                        if let Ok(resp) = resp_res {
                            if resp.status().is_success() {
                                if let Ok(bytes) =
                                    read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel)
                                        .await
                                {
                                    if bytes.first().copied() == Some(b'{') {
                                        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                                            if let Ok(prof) =
                                                parse_tikwm_user_info_json(&v, username)
                                            {
                                                return Ok(prof);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }

        // Sumber cadangan 3: halaman HTML publik TikTok (__UNIVERSAL_DATA_FOR_REHYDRATION__).
        let raw_url = format!("https://www.tiktok.com/@{username}");
        let clean = crate::ssrf::validate_public_url(&raw_url).await?;
        let resp = self
            .send_public_get(
                Url::parse(&clean).context("URL profil TikTok tidak valid")?,
                Some(BROWSER_USER_AGENT),
                None,
                cancel,
            )
            .await;

        if let Ok(resp) = resp {
            let status = resp.status();
            if status.as_u16() == 404 {
                bail!("Profil publik TikTok '@{username}' tidak ditemukan.");
            }
            if status.is_success() {
                if let Ok(bytes) =
                    read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await
                {
                    let html = String::from_utf8_lossy(&bytes);
                    if let Ok(prof) = parse_tiktok_profile_html(&html, username) {
                        return Ok(prof);
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }

        if let Some(msg) = honest_not_found {
            bail!("{msg}");
        }

        // Sumber cadangan 4: yt-dlp --flat-playlist bila halaman HTML diblokir anti-bot.
        if let Ok(vids) =
            omniget::list_tiktok_profile_videos(&self.ytdlp_bin, username, 6, cancel).await
        {
            if !vids.is_empty() {
                let media_items = vids
                    .into_iter()
                    .map(|v| {
                        let mut parts = Vec::new();
                        if let Some(d) = v.duration_secs {
                            parts.push(fmt_short_duration(d));
                        }
                        if let Some(views) = v.view_count {
                            parts.push(format!("{} tayangan", format_id_number(views)));
                        }
                        ProfileMediaItem {
                            title: v.title,
                            url: v.url,
                            meta: (!parts.is_empty()).then(|| parts.join(" • ")),
                            downloadable: true,
                        }
                    })
                    .collect();
                return Ok(PublicProfile {
                    platform_label: "TikTok".into(),
                    display_name: username.to_string(),
                    username: Some(username.to_string()),
                    id: None,
                    bio: None,
                    avatar_url: None,
                    avatar_hd_url: None,
                    banner_url: None,
                    profile_url: Some(raw_url),
                    is_private: false,
                    fields: Vec::new(),
                    media_items,
                    ml_source: None,
                    media_note: None,
                });
            }
        }

        bail!(
            "Gagal mengambil profil publik TikTok '@{username}' (akun tidak ditemukan, privat, atau sedang dibatasi anti-bot)."
        )
    }

    async fn fetch_instagram_public_profile(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let raw_url = format!("https://www.instagram.com/{username}/");
        let clean = crate::ssrf::validate_public_url(&raw_url).await?;
        self.fetch_instagram_public_profile_from_url(username, &clean, cancel)
            .await
    }

    pub(crate) async fn fetch_instagram_public_profile_from_url(
        &self,
        username: &str,
        target_url: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let cache_key = username.to_ascii_lowercase();
        let now = Instant::now();
        {
            let mut cache = crate::lock_or_recover(&self.stalk_cache);
            if let Some(cached) = cache.get_instagram(&cache_key, now) {
                return Ok(cached);
            }
            if cache.is_instagram_rate_limited(now) {
                bail!(
                    "⏳ Instagram sedang membatasi permintaan sementara (HTTP 429). Coba lagi beberapa menit lagi ya."
                );
            }
        }

        let url = Url::parse(target_url).context("URL profil Instagram tidak valid")?;
        let req = self
            .public_http
            .get(url)
            .header(USER_AGENT, INSTAGRAM_CRAWLER_UA)
            .header("Accept", "text/html,application/xhtml+xml")
            .header("Accept-Language", "en-US,en;q=0.9")
            .timeout(Duration::from_secs(15));
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = req.send() => r.map_err(|e| {
                anyhow!("Gagal menghubungi Instagram: {}", errsafe::safe_err(&e.without_url()))
            })?,
        };
        let status = resp.status();
        if status.as_u16() == 404 {
            bail!("Profil publik Instagram '@{username}' tidak ditemukan.");
        }
        if status.as_u16() == 429 {
            self.stalk_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mark_instagram_rate_limited(Instant::now());
            bail!(
                "⏳ Instagram sedang membatasi permintaan sementara (HTTP 429). Coba lagi beberapa menit lagi ya."
            );
        }
        if !status.is_success() {
            bail!(
                "Instagram menolak permintaan profil publik (HTTP {}). Coba lagi nanti.",
                status.as_u16()
            );
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let html = String::from_utf8_lossy(&bytes);
        let prof = parse_instagram_public_html(&html, username)?;
        crate::lock_or_recover(&self.stalk_cache).put_instagram(
            cache_key,
            prof.clone(),
            Instant::now(),
        );
        Ok(prof)
    }

    async fn fetch_github_public_profile(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let raw_url = format!("https://api.github.com/users/{username}");
        let clean = crate::ssrf::validate_public_url(&raw_url).await?;
        let url = Url::parse(&clean).context("URL GitHub API tidak valid")?;
        let resp = self
            .send_public_get(url, Some(BOT_USER_AGENT), None, cancel)
            .await?;
        let status = resp.status();
        if status.as_u16() == 404 {
            bail!("Profil GitHub '@{username}' tidak ditemukan.");
        }
        if status.as_u16() == 403 || status.as_u16() == 429 {
            bail!(
                "Batas permintaan API publik GitHub sementara tercapai. Coba lagi beberapa saat."
            );
        }
        if !status.is_success() {
            bail!("GitHub mengembalikan HTTP {}.", status.as_u16());
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let v: Value =
            serde_json::from_slice(&bytes).context("Respons GitHub API bukan JSON valid")?;
        parse_github_profile(&v)
    }

    async fn stalk_discord_local(
        &self,
        user_id: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        if let Some(ref bot_token) = self.discord_bot_token {
            let raw_url = format!("https://discord.com/api/v10/users/{user_id}");
            let clean = crate::ssrf::validate_public_url(&raw_url).await?;
            let url = Url::parse(&clean).context("URL Discord API tidak valid")?;
            let req = self
                .public_http
                .get(url)
                .header(USER_AGENT, BOT_USER_AGENT)
                .header(AUTHORIZATION, format!("Bot {bot_token}"))
                .header("Accept", "application/json");
            let resp_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
                r = req.send() => r,
            };
            if let Ok(resp) = resp_res {
                let status = resp.status();
                let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
                if status.as_u16() == 404 {
                    bail!("Pengguna Discord dengan ID `{user_id}` tidak ditemukan.");
                }
                if status.as_u16() == 401 {
                    bail!("Token bot Discord tidak valid atau ditolak, hubungi admin.");
                }
                if status.is_success() {
                    if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                        return parse_discord_user_response(&v);
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(OmnigetError::Cancelled.into());
        }

        let raw_pub_url = format!("https://japi.rest/discord/v1/user/{user_id}");
        let clean_pub = crate::ssrf::validate_public_url(&raw_pub_url).await?;
        let pub_url = Url::parse(&clean_pub).context("URL lookup publik Discord tidak valid")?;
        let resp = match self
            .send_public_get(pub_url, Some(BROWSER_USER_AGENT), None, cancel)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if e.downcast_ref::<OmnigetError>().is_some() {
                    return Err(e);
                }
                if self.discord_bot_token.is_none() {
                    bail!("{}", discord_missing_token_message());
                }
                bail!(
                    "Gagal menghubungi layanan lookup Discord saat ini. Coba lagi beberapa saat."
                );
            }
        };
        let status = resp.status();
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(code) = v
                .pointer("/data/code")
                .or_else(|| v.get("code"))
                .and_then(Value::as_u64)
            {
                if code == 10013 {
                    bail!("Pengguna Discord dengan ID `{user_id}` tidak ditemukan.");
                }
            }
            if status.is_success() {
                return parse_discord_user_response(&v);
            }
        }
        if self.discord_bot_token.is_none() {
            bail!("{}", discord_missing_token_message());
        }
        bail!(
            "Gagal mengambil profil publik Discord (HTTP {}). Coba lagi beberapa saat.",
            status.as_u16()
        )
    }

    // ------------------------------------------------------------------------
    // Direct yt-dlp & Public Helpers (pengganti Nexa tanpa API pihak ketiga)
    // ------------------------------------------------------------------------

    /// `/cari <judul>`: Cari hingga `limit` hasil YouTube langsung via `yt-dlp --flat-playlist --dump-json`.
    pub async fn search_youtube(
        &self,
        query: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<SearchResult>> {
        let q = validate_query(query)?;
        let cap = limit.clamp(1, 10);
        let target = format!("ytsearch{cap}:{q}");
        let (ok, stdout, stderr) = self
            .run_ytdlp_capture(
                &[
                    "--flat-playlist",
                    "--dump-json",
                    "--no-warnings",
                    "--skip-download",
                    &target,
                ],
                Duration::from_secs(30),
                cancel,
            )
            .await?;

        let items = parse_ytdlp_search_jsonl(&stdout, cap);
        if items.is_empty() {
            if !ok {
                let reason = last_non_empty_line(&stderr).unwrap_or("pencarian YouTube gagal");
                bail!("Gagal mencari YouTube: {reason}");
            }
            bail!("Tidak ditemukan hasil YouTube untuk \"{q}\".");
        }
        Ok(items)
    }

    /// `/playlist <url>`: Ekstrak daftar lagu playlist YouTube via `yt-dlp`, atau Spotify via embed publik.
    pub async fn fetch_playlist(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<PlaylistInfo> {
        let (clean_url, source) = detect_playlist_source(raw_url)?;
        let verified = crate::ssrf::validate_public_url(&clean_url).await?;

        match source {
            PlaylistSource::YouTube => {
                let (ok, stdout, stderr) = self
                    .run_ytdlp_capture(
                        &[
                            "--flat-playlist",
                            "--dump-json",
                            "--no-warnings",
                            "--playlist-end",
                            "50",
                            &verified,
                        ],
                        Duration::from_secs(45),
                        cancel,
                    )
                    .await?;
                let info = parse_ytdlp_playlist_jsonl(&stdout);
                match info {
                    Ok(p) => Ok(p),
                    Err(e) if !ok => {
                        let reason = last_non_empty_line(&stderr)
                            .unwrap_or("yt-dlp gagal membaca playlist YouTube");
                        bail!("Gagal mengambil playlist YouTube: {reason} ({e})");
                    }
                    Err(e) => Err(e),
                }
            }
            PlaylistSource::Spotify => {
                if self.is_configured() {
                    match self.spotify_playlist_api(&verified, cancel).await {
                        Ok(info) => return Ok(info),
                        Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                        Err(e) => {
                            tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/spotify/playlist gagal, mencoba fallback lokal");
                        }
                    }
                }
                let kind = if verified.contains("/album/") {
                    "album"
                } else {
                    "playlist"
                };
                let playlist_id = extract_spotify_playlist_id(&verified).ok_or_else(|| {
                    anyhow!(
                        "Tautan playlist/album Spotify tidak valid. Gunakan link open.spotify.com/playlist/... atau /album/..."
                    )
                })?;
                let embed_url = format!("https://open.spotify.com/embed/{kind}/{playlist_id}");
                let clean_embed = crate::ssrf::validate_public_url(&embed_url).await?;
                let resp = self
                    .send_public_get(
                        Url::parse(&clean_embed).context("URL embed Spotify tidak valid")?,
                        Some(BROWSER_USER_AGENT),
                        None,
                        cancel,
                    )
                    .await?;
                if !resp.status().is_success() {
                    bail!(
                        "Halaman publik playlist Spotify menolak permintaan (HTTP {}). Pastikan playlist bersifat publik, atau gunakan /spotify <url> untuk lagu tunggal.",
                        resp.status().as_u16()
                    );
                }
                let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
                let html = String::from_utf8_lossy(&bytes);
                parse_spotify_embed_playlist(&html).ok_or_else(|| {
                    anyhow!(
                        "Playlist Spotify kosong, privat, atau tidak dapat dibaca tanpa login. Untuk lagu tunggal gunakan /spotify <url>."
                    )
                })
            }
        }
    }

    /// `/terabox <url>`: Tiiezhu API `GET /v1/terabox?url=` (utama) -> fallback lokal `shorturlinfo`.
    /// Catatan: bila API mengembalikan 503 `terabox_cookie_required`, pesan tersebut diteruskan langsung.
    pub async fn fetch_terabox_info(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<TeraboxInfo> {
        let (clean_url, surl) = validate_terabox_url(raw_url)?;
        if self.is_configured() {
            match self.terabox_api(&clean_url, &surl, cancel).await {
                Ok(info) => return Ok(info),
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/terabox gagal, mencoba fallback shorturlinfo lokal");
                }
            }
        }
        let hosts = ["https://www.1024terabox.com", "https://www.terabox.app"];
        let mut last_err = anyhow!("Gagal mengambil metadata tautan Terabox.");
        for host in hosts {
            if cancel.is_cancelled() {
                return Err(OmnigetError::Cancelled.into());
            }
            let api_url = Url::parse_with_params(
                &format!("{host}/api/shorturlinfo"),
                &[
                    ("app_id", "250528"),
                    ("shorturl", surl.as_str()),
                    ("root", "1"),
                ],
            )
            .context("URL API Terabox tidak valid")?;
            let clean_api = crate::ssrf::validate_public_url(api_url.as_str()).await?;
            let validated_url = Url::parse(&clean_api).context("URL API Terabox tidak valid")?;
            let resp = match self
                .send_public_get(
                    validated_url,
                    Some(BROWSER_USER_AGENT),
                    Some(&clean_url),
                    cancel,
                )
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    if e.downcast_ref::<OmnigetError>().is_some() {
                        return Err(e);
                    }
                    last_err = anyhow!("Gagal menghubungi Terabox: {}", errsafe::safe_err(&e));
                    continue;
                }
            };
            let status = resp.status();
            let ctype = response_content_type(&resp);
            let bytes = match read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await {
                Ok(b) => b,
                Err(e) => {
                    last_err = e;
                    continue;
                }
            };
            if ctype.contains("text/html") || !status.is_success() {
                last_err = anyhow!(
                    "Terabox menolak permintaan publik (HTTP {}). Buka tautan langsung di browser/aplikasi Terabox.",
                    status.as_u16()
                );
                continue;
            }
            let v: Value = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(_) => {
                    last_err = anyhow!("Respons Terabox bukan JSON valid.");
                    continue;
                }
            };
            match parse_terabox_shorturlinfo(&v) {
                Ok(mut info) => {
                    info.share_url = clean_url;
                    info.surl = surl;
                    return Ok(info);
                }
                Err(e) => {
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    /// `/upload`: Unggah file media langsung ke `https://clooud.my.id/uploder/` (SSRF-guarded).
    pub async fn upload_file_to_clooud(
        &self,
        bytes: &[u8],
        filename: &str,
        ext: &str,
        cancel: &CancellationToken,
    ) -> Result<ClooudUploadResult> {
        if bytes.is_empty() {
            bail!("File kosong tidak dapat diunggah.");
        }
        let (clean_ext, mime) = validate_clooud_upload_ext(ext)?;
        let clean_upload_url = crate::ssrf::validate_public_url(CLOOUD_UPLOAD_URL).await?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let base_name = if filename.trim().is_empty() {
            format!("upload_{nonce}.{clean_ext}")
        } else {
            let safe: String = filename
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .take(80)
                .collect();
            if safe.is_empty() {
                format!("upload_{nonce}.{clean_ext}")
            } else if safe
                .rsplit_once('.')
                .is_some_and(|(_, e)| e.eq_ignore_ascii_case(clean_ext))
            {
                safe
            } else {
                format!("{safe}.{clean_ext}")
            }
        };
        let boundary = format!("----FreeToolsUploadBoundary{nonce:x}");
        let body = build_multipart_image_body(bytes, &base_name, mime, &boundary);

        let req = self
            .public_http
            .post(&clean_upload_url)
            .header(USER_AGENT, BOT_USER_AGENT)
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body);

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = req.send() => r.map_err(|e| anyhow!("Gagal mengunggah file ke server uploader: {}", e.without_url()))?,
        };
        let status = resp.status();
        let resp_bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let v: Value = serde_json::from_slice(&resp_bytes).map_err(|_| {
            anyhow!(
                "Server uploader mengembalikan respons tidak valid (HTTP {}).",
                status.as_u16()
            )
        })?;
        if !status.is_success() {
            let msg =
                extract_clooud_error(&v).unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
            bail!("Gagal mengunggah file: {msg}");
        }
        parse_clooud_upload_detail(&v)
    }

    // ------------------------------------------------------------------------
    // SSRF-Guarded Public Media Downloaders
    // ------------------------------------------------------------------------

    pub(crate) async fn send_public_get(
        &self,
        url: Url,
        user_agent: Option<&str>,
        referer: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Response> {
        let mut req = self
            .public_http
            .get(url)
            .header(USER_AGENT, user_agent.unwrap_or(BROWSER_USER_AGENT))
            .header(
                "Accept",
                "application/json, text/html, image/*, audio/*, video/*, */*;q=0.8",
            );
        if let Some(ref_url) = referer {
            req = req.header("Referer", ref_url);
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(OmnigetError::Cancelled.into()),
            res = req.send() => res.map_err(|e| {
                if e.is_timeout() {
                    anyhow!("Server tujuan tidak merespons (waktu habis). Coba lagi beberapa saat.")
                } else {
                    anyhow!("Gagal terhubung ke server tujuan: {}", e.without_url())
                }
            }),
        }
    }

    pub async fn download_image_bytes(
        &self,
        raw_url: &str,
        max_bytes: u64,
        cancel: &CancellationToken,
    ) -> Result<ImageOutput> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        let url = Url::parse(&clean).context("URL gambar tidak valid")?;
        let resp = self
            .send_public_get(url, Some(BROWSER_USER_AGENT), None, cancel)
            .await?;
        let status = resp.status();
        if !status.is_success() {
            bail!("Gagal mengunduh gambar (HTTP {}).", status.as_u16());
        }
        let ctype = response_content_type(&resp);
        if ctype.contains("text/html") {
            bail!("Link gambar mengembalikan halaman HTML, bukan gambar.");
        }
        let bytes = read_bytes_limited(resp, max_bytes, cancel).await?;
        if bytes.is_empty() {
            bail!("Gambar hasil kosong (0 byte).");
        }
        let ext = ext_from_image_meta(&ctype, &bytes).to_string();
        Ok(ImageOutput { bytes, ext })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn download_media_to_dir(
        &self,
        raw_url: &str,
        out_dir: &Path,
        filename_hint: &str,
        default_ext: &str,
        max_bytes: u64,
        timeout_secs: u64,
        cancel: &CancellationToken,
    ) -> Result<(PathBuf, u64, String)> {
        let clean = crate::ssrf::validate_public_url(raw_url).await?;
        tokio::fs::create_dir_all(out_dir)
            .await
            .context("Gagal membuat folder unduhan")?;

        let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(30));
        let req = self
            .public_http
            .get(&clean)
            .header(USER_AGENT, BROWSER_USER_AGENT)
            .timeout(Duration::from_secs(timeout_secs.max(30)));
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            _ = tokio::time::sleep_until(deadline) => return Err(OmnigetError::Timeout.into()),
            r = req.send() => r.map_err(|e| anyhow!("Gagal mengunduh media dari server: {}", e.without_url()))?,
        };
        let status = resp.status();
        if !status.is_success() {
            bail!("Server media mengembalikan HTTP {}.", status.as_u16());
        }
        let ctype = response_content_type(&resp);
        if ctype.contains("text/html") {
            bail!("Link media mengembalikan halaman HTML (kemungkinan tautan kedaluwarsa).");
        }
        if let Some(len) = response_content_length(&resp) {
            check_size_limit(len, max_bytes)?;
        }

        let ext = detect_media_ext(&ctype, &clean, default_ext);
        let safe_stem = sanitize_stem(filename_hint);
        let dest = out_dir.join(format!("{safe_stem}.{ext}"));

        let mut file = tokio::fs::File::create(&dest)
            .await
            .context("Gagal membuat file tujuan")?;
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
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk.context("Koneksi terputus saat mengunduh media")?;
            written = written.saturating_add(chunk.len() as u64);
            if let Err(e) = check_size_limit(written, max_bytes) {
                drop(file);
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(e);
            }
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        if written == 0 {
            let _ = tokio::fs::remove_file(&dest).await;
            bail!("File yang diunduh kosong (0 byte).");
        }
        Ok((dest, written, ctype))
    }

    async fn run_ytdlp_capture(
        &self,
        extra_args: &[&str],
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<(bool, String, String)> {
        let mut cmd = Command::new(&self.ytdlp_bin);
        let mut args: Vec<String> = extra_args.iter().map(|s| (*s).to_string()).collect();

        let ff_path = Path::new(&self.ffmpeg_bin);
        if let Some(parent) = ff_path.parent() {
            if !parent.as_os_str().is_empty() {
                args.insert(0, parent.to_string_lossy().into_owned());
                args.insert(0, "--ffmpeg-location".into());
            }
        }

        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Gagal menjalankan '{}'", self.ytdlp_bin))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("Stdout gagal"))?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("Stderr gagal"))?;

        let out_task = tokio::spawn(async move {
            let mut reader = stdout;
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            while let Ok(n) = reader.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if buf.len() < MAX_YTDLP_STDOUT_BYTES {
                    let take = (MAX_YTDLP_STDOUT_BYTES - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
            buf
        });
        let err_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut tail = std::collections::VecDeque::with_capacity(30);
            while let Ok(Some(line)) = lines.next_line().await {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                if tail.len() == 30 {
                    tail.pop_front();
                }
                tail.push_back(t.chars().take(512).collect::<String>());
            }
            tail.into_iter().collect::<Vec<_>>().join("\n")
        });

        let deadline = Instant::now() + timeout;
        let status = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                out_task.abort();
                err_task.abort();
                return Err(OmnigetError::Cancelled.into());
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                out_task.abort();
                err_task.abort();
                return Err(OmnigetError::Timeout.into());
            }
            res = child.wait() => res.context("Gagal menunggu yt-dlp selesai")?,
        };

        let out_bytes = out_task.await.unwrap_or_default();
        let stderr_tail = err_task.await.unwrap_or_default();
        Ok((
            status.success(),
            String::from_utf8_lossy(&out_bytes).into_owned(),
            stderr_tail,
        ))
    }
}

/// Cek apakah error Tiiezhu API boleh memicu fallback lokal (ya hanya untuk error 5xx / jaringan,
/// bukan untuk 400/401/403/404/429 atau pembatalan user).
pub fn can_fallback_after_api_err(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<OmnigetError>().is_some() {
        return false;
    }
    if let Some(api_err) = err.downcast_ref::<TiiezhuClientError>() {
        return api_err.should_fallback();
    }
    true
}

/// Khusus stalker TikTok/IG: izinkan fallback juga bila API mengembalikan `404 resource_not_found`
/// (karena anti-bot TikTok / login wall IG sering terklasifikasi sebagai 404 di server API),
/// namun TETAP tolak fallback untuk input tidak valid (400), key tidak valid (401), kuota API habis (429),
/// atau pembatalan user.
pub fn can_fallback_stalk_api_err(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<OmnigetError>().is_some() {
        return false;
    }
    if let Some(api_err) = err.downcast_ref::<TiiezhuClientError>() {
        if matches!(api_err.status, 400 | 401 | 429) {
            return false;
        }
        if api_err.status == 404 && api_err.code.as_deref() == Some("resource_not_found") {
            return true;
        }
        return api_err.should_fallback();
    }
    true
}

async fn sleep_or_cancel(ms: u64, cancel: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(Duration::from_millis(ms)) => false,
    }
}

fn extract_tiiezhu_error(bytes: &[u8]) -> Option<(Option<String>, String)> {
    let env: ApiErrorEnvelope = serde_json::from_slice(bytes).ok()?;
    let msg = env.error.message.unwrap_or_default();
    Some((env.error.code, msg))
}

// ============================================================================
// Converters: Tiiezhu API DTO -> PublicProfile
// ============================================================================

fn tiktok_api_to_profile(r: TikTokProfileApiResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if let Some(v) = r.verified {
        fields.push((
            "Terverifikasi".into(),
            if v { "Ya ✓".into() } else { "Tidak".into() },
        ));
    }
    if let Some(p) = r.is_private {
        fields.push((
            "Status Akun".into(),
            if p {
                "Privat 🔒".into()
            } else {
                "Publik 🌐".into()
            },
        ));
    }
    if let Some(n) = r.followers {
        fields.push(("Followers".into(), format_id_number(n)));
    }
    if let Some(n) = r.following {
        fields.push(("Following".into(), format_id_number(n)));
    }
    if let Some(n) = r.likes {
        fields.push(("Total Likes".into(), format_id_number(n)));
    }
    if let Some(n) = r.video_count {
        fields.push(("Jumlah Video".into(), format_id_number(n)));
    }

    let media_items = r
        .recent_videos
        .into_iter()
        .map(|v| {
            let mut parts = Vec::new();
            if let Some(d) = v.duration_seconds {
                parts.push(fmt_short_duration(d));
            }
            if let Some(views) = v.view_count {
                parts.push(format!("{} tayangan", format_id_number(views)));
            }
            ProfileMediaItem {
                title: v.title,
                url: v.url,
                meta: (!parts.is_empty()).then(|| parts.join(" • ")),
                downloadable: true,
            }
        })
        .collect();

    PublicProfile {
        platform_label: "TikTok".into(),
        display_name: r.display_name,
        username: Some(r.username),
        id: r.user_id,
        bio: r.bio,
        avatar_url: r.avatar_url.clone(),
        avatar_hd_url: r.avatar_url,
        banner_url: None,
        profile_url: Some(r.profile_url),
        is_private: r.is_private.unwrap_or(false),
        fields,
        media_items,
        ml_source: None,
        media_note: None,
    }
}

fn instagram_api_to_profile(r: InstagramProfileApiResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if let Some(f) = r.followers_text {
        fields.push(("Followers".into(), f));
    }
    if let Some(f) = r.following_text {
        fields.push(("Following".into(), f));
    }
    if let Some(p) = r.posts_text {
        fields.push(("Postingan".into(), p));
    }
    PublicProfile {
        platform_label: "Instagram".into(),
        display_name: r.display_name,
        username: Some(r.username),
        id: None,
        bio: r.bio,
        avatar_url: r.avatar_url.clone(),
        avatar_hd_url: r.avatar_url,
        banner_url: None,
        profile_url: Some(r.profile_url),
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: r.note,
    }
}

fn discord_api_to_profile(r: DiscordProfileApiResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if let Some(gn) = r.global_name {
        if gn != r.username {
            fields.push(("Nama Global".into(), gn));
        }
    }
    fields.push((
        "Jenis Akun".into(),
        if r.is_system {
            "Sistem Discord".into()
        } else if r.is_bot {
            "Bot".into()
        } else {
            "Pengguna".into()
        },
    ));
    if let Some(created) = r.created_at_utc {
        fields.push(("Dibuat (UTC)".into(), created));
    }
    if !r.badges.is_empty() {
        fields.push(("Lencana".into(), r.badges.join(", ")));
    }
    if let Some(color) = r.accent_color {
        fields.push(("Warna Aksen".into(), color));
    }
    if let Some(dec) = r.avatar_decoration_url {
        fields.push(("Dekorasi Avatar".into(), dec));
    }

    PublicProfile {
        platform_label: "Discord".into(),
        display_name: r.display_name,
        username: Some(r.full_username),
        id: Some(r.id.clone()),
        bio: None,
        avatar_url: Some(r.avatar_url),
        avatar_hd_url: Some(r.avatar_hd_url),
        banner_url: r.banner_url,
        profile_url: Some(format!("https://discord.com/users/{}", r.id)),
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: None,
    }
}

fn github_api_to_profile(r: GitHubProfileApiResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if let Some(n) = r.followers {
        fields.push(("Followers".into(), format_id_number(n)));
    }
    if let Some(n) = r.following {
        fields.push(("Following".into(), format_id_number(n)));
    }
    if let Some(n) = r.public_repos {
        fields.push(("Repositori Publik".into(), format_id_number(n)));
    }
    if let Some(n) = r.public_gists {
        if n > 0 {
            fields.push(("Public Gists".into(), format_id_number(n)));
        }
    }
    if let Some(c) = r.company {
        fields.push(("Organisasi".into(), c));
    }
    if let Some(loc) = r.location {
        fields.push(("Lokasi".into(), loc));
    }
    if let Some(blog) = r.blog {
        fields.push(("Website".into(), blog));
    }
    if let Some(cr) = r.created_at {
        fields.push(("Bergabung".into(), cr));
    }
    PublicProfile {
        platform_label: "GitHub".into(),
        display_name: r.display_name,
        username: Some(r.username),
        id: None,
        bio: r.bio,
        avatar_url: r.avatar_url.clone(),
        avatar_hd_url: r.avatar_url,
        banner_url: None,
        profile_url: Some(r.profile_url),
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: None,
    }
}

fn youtube_api_to_profile(r: YouTubeChannelApiResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if let Some(sub) = r.subscriber_count_text {
        fields.push(("Subscriber".into(), sub));
    }
    if let Some(vids) = r.video_count_text {
        fields.push(("Jumlah Video".into(), vids));
    }
    let media_items = r
        .recent_videos
        .into_iter()
        .map(|v| {
            let mut parts = Vec::new();
            if let Some(views) = v.views {
                parts.push(format!("{} tayangan", format_id_number(views)));
            }
            if let Some(pub_at) = v.published_at {
                parts.push(pub_at);
            }
            ProfileMediaItem {
                title: v.title,
                url: v.url,
                meta: (!parts.is_empty()).then(|| parts.join(" • ")),
                downloadable: true,
            }
        })
        .collect();
    PublicProfile {
        platform_label: "YouTube".into(),
        display_name: r.title,
        username: r.handle.map(|h| h.trim_start_matches('@').to_string()),
        id: r.channel_id,
        bio: r.description,
        avatar_url: r.avatar_url.clone(),
        avatar_hd_url: r.avatar_url,
        banner_url: None,
        profile_url: Some(r.channel_url),
        is_private: false,
        fields,
        media_items,
        ml_source: None,
        media_note: None,
    }
}

fn spotify_api_to_profile(r: SpotifyProfileApiResponse) -> PublicProfile {
    let mut fields = vec![(
        "Tipe Profil".into(),
        if r.profile_type.eq_ignore_ascii_case("artist") {
            "Artist".into()
        } else {
            "Pengguna".into()
        },
    )];
    if let Some(ml) = r.monthly_listeners_text {
        fields.push(("Pendengar Bulanan".into(), ml));
    }
    let media_items = r
        .top_tracks
        .into_iter()
        .map(|t| {
            let url = t.track_url.unwrap_or_else(|| r.profile_url.clone());
            ProfileMediaItem {
                title: t.title,
                url,
                meta: t.duration_seconds.map(fmt_short_duration),
                downloadable: false,
            }
        })
        .collect();
    PublicProfile {
        platform_label: "Spotify".into(),
        display_name: r.display_name,
        username: None,
        id: Some(r.id),
        bio: r.description,
        avatar_url: r.avatar_url.clone(),
        avatar_hd_url: r.avatar_url,
        banner_url: None,
        profile_url: Some(r.profile_url),
        is_private: false,
        fields,
        media_items,
        ml_source: None,
        media_note: r.note,
    }
}

fn telegram_api_to_profile(r: TelegramStalkApiResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if !r.entity_type.trim().is_empty() {
        fields.push(("Jenis Entitas".into(), r.entity_type));
    }
    if let Some(stats) = r.stats_text {
        fields.push(("Statistik".into(), stats));
    }
    if r.verified {
        fields.push(("Terverifikasi".into(), "Ya ✓".into()));
    }
    if r.premium {
        fields.push(("Premium".into(), "Ya ⭐".into()));
    }
    if r.bot {
        fields.push(("Bot".into(), "Ya 🤖".into()));
    }
    if r.scam {
        fields.push(("Peringatan".into(), "Ditandai SCAM ⚠️".into()));
    }
    if r.fake {
        fields.push(("Peringatan".into(), "Ditandai FAKE ⚠️".into()));
    }
    if r.deleted {
        fields.push(("Status Akun".into(), "Akun Dihapus".into()));
    }
    if let Some(st) = r.status {
        fields.push(("Terakhir Aktif".into(), st));
    }
    if let Some(cc) = r.common_chats_count {
        if cc > 0 {
            fields.push(("Grup Bersama".into(), cc.to_string()));
        }
    }
    if let Some(ch_prev) = r.channel_preview_url {
        fields.push(("Pratinjau Channel".into(), ch_prev));
    }
    let id = r
        .user_id
        .map(|v| v.to_string())
        .or_else(|| r.chat_id.map(|v| v.to_string()));
    PublicProfile {
        platform_label: "Telegram".into(),
        display_name: r.display_name,
        username: r.username,
        id,
        bio: r.bio,
        avatar_url: r.avatar_url.clone(),
        avatar_hd_url: r.avatar_url,
        banner_url: None,
        profile_url: r.profile_url,
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: r.note,
    }
}

// ============================================================================
// Validators & Local Fallbacks for v1.7 Endpoints
// ============================================================================

pub fn validate_facebook_url(raw_url: &str) -> Result<String> {
    let clean = omniget::validate_url(raw_url)?;
    let parsed = Url::parse(&clean).context("URL Facebook tidak valid")?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let ok = host == "facebook.com"
        || host.ends_with(".facebook.com")
        || host == "fb.watch"
        || host.ends_with(".fb.watch")
        || host == "fb.com"
        || host.ends_with(".fb.com");
    if !ok {
        bail!("URL harus berasal dari Facebook (contoh: https://www.facebook.com/watch/?v=... atau https://fb.watch/...).");
    }
    Ok(clean)
}

pub fn validate_twitter_status_url(raw_url: &str) -> Result<(String, String, String)> {
    let clean = omniget::validate_url(raw_url)?;
    let parsed = Url::parse(&clean).context("URL Twitter/X tidak valid")?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let ok = host == "x.com"
        || host.ends_with(".x.com")
        || host == "twitter.com"
        || host.ends_with(".twitter.com")
        || host == "fxtwitter.com"
        || host.ends_with(".fxtwitter.com")
        || host == "vxtwitter.com"
        || host.ends_with(".vxtwitter.com")
        || host == "fixupx.com"
        || host.ends_with(".fixupx.com");
    if !ok {
        bail!("URL harus berasal dari Twitter / X (contoh: https://x.com/user/status/1234567890).");
    }
    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    let Some(idx) = segs
        .iter()
        .position(|&s| s.eq_ignore_ascii_case("status") || s.eq_ignore_ascii_case("statuses"))
    else {
        bail!("Tautan Twitter/X harus mengarah ke satu tweet (/status/<id>).");
    };
    let Some(&id) = segs.get(idx + 1) else {
        bail!("ID tweet tidak ditemukan pada URL Twitter/X.");
    };
    if !(5..=25).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_digit()) {
        bail!("ID tweet pada URL Twitter/X tidak valid.");
    }
    let user = if idx > 0 {
        let u = segs[idx - 1];
        if u.len() <= 20 && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            u.to_string()
        } else {
            "i".to_string()
        }
    } else {
        "i".to_string()
    };
    Ok((clean, user, id.to_string()))
}

/// Apakah URL ini tautan video TikTok (v44, cerminan aturan API
/// `validate_tiktok_video_url`): host tiktok.com (www/m/vt/vm) + path
/// `/video/{id}`, atau short link vt/vm.tiktok.com.
pub fn is_tiktok_video_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "tiktok.com" && !host.ends_with(".tiktok.com") {
        return false;
    }
    if host == "vt.tiktok.com" || host == "vm.tiktok.com" {
        return true;
    }
    parsed
        .path_segments()
        .map(|segs| segs.collect::<Vec<_>>().windows(2).any(|w| w[0] == "video"))
        .unwrap_or(false)
}

pub fn validate_soundcloud_url(raw_url: &str) -> Result<String> {
    let clean = omniget::validate_url(raw_url)?;
    let parsed = Url::parse(&clean).context("URL SoundCloud tidak valid")?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let ok = host == "soundcloud.com"
        || host.ends_with(".soundcloud.com")
        || host == "snd.sc"
        || host.ends_with(".snd.sc");
    if !ok {
        bail!(
            "URL harus berasal dari SoundCloud (contoh: https://soundcloud.com/artis/judul-lagu)."
        );
    }
    Ok(clean)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GDriveWorkspaceKind {
    BinaryFile,
    Document,
    Spreadsheet,
    Presentation,
}

fn validate_gdrive_url(raw_url: &str) -> Result<(String, String, GDriveWorkspaceKind)> {
    let clean = omniget::validate_url(raw_url)?;
    let parsed = Url::parse(&clean).context("URL Google Drive tidak valid")?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let ok = host == "drive.google.com"
        || host == "docs.google.com"
        || host == "drive.usercontent.google.com";
    if !ok {
        bail!(
            "URL harus berasal dari Google Drive / Docs (drive.google.com atau docs.google.com)."
        );
    }
    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();

    let kind = if host == "docs.google.com" {
        if segs.first().copied() == Some("spreadsheets") {
            GDriveWorkspaceKind::Spreadsheet
        } else if segs.first().copied() == Some("presentation") {
            GDriveWorkspaceKind::Presentation
        } else {
            GDriveWorkspaceKind::Document
        }
    } else {
        GDriveWorkspaceKind::BinaryFile
    };

    let mut file_id: Option<String> = None;
    if let Some(pos) = segs.iter().position(|&s| s == "d") {
        if let Some(&cand) = segs.get(pos + 1) {
            if is_valid_gdrive_id(cand) {
                file_id = Some(cand.to_string());
            }
        }
    }
    if file_id.is_none() {
        for (k, v) in parsed.query_pairs() {
            if k == "id" && is_valid_gdrive_id(v.trim()) {
                file_id = Some(v.trim().to_string());
                break;
            }
        }
    }
    let file_id = file_id.ok_or_else(|| {
        anyhow!("Tidak dapat membaca ID file Google Drive. Gunakan format https://drive.google.com/file/d/<ID>/view")
    })?;
    Ok((clean, file_id, kind))
}

fn is_valid_gdrive_id(s: &str) -> bool {
    (10..=120).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn build_gdrive_local_fallback(
    clean_url: &str,
    file_id: &str,
    kind: GDriveWorkspaceKind,
) -> GDriveApiResponse {
    match kind {
        GDriveWorkspaceKind::BinaryFile => GDriveApiResponse {
            file_id: file_id.to_string(),
            filename: format!("gdrive_{file_id}"),
            mime_type: None,
            size_bytes: None,
            size_human: "Tidak diketahui".into(),
            direct_download_url: format!(
                "https://drive.usercontent.google.com/download?id={file_id}&export=download&confirm=t"
            ),
            view_url: format!("https://drive.google.com/file/d/{file_id}/view"),
            is_google_workspace_doc: false,
            source: "lokal".into(),
        },
        GDriveWorkspaceKind::Document => GDriveApiResponse {
            file_id: file_id.to_string(),
            filename: format!("document_{file_id}.pdf"),
            mime_type: Some("application/pdf".into()),
            size_bytes: None,
            size_human: "Export PDF".into(),
            direct_download_url: format!(
                "https://docs.google.com/document/d/{file_id}/export?format=pdf"
            ),
            view_url: clean_url.to_string(),
            is_google_workspace_doc: true,
            source: "lokal".into(),
        },
        GDriveWorkspaceKind::Spreadsheet => GDriveApiResponse {
            file_id: file_id.to_string(),
            filename: format!("spreadsheet_{file_id}.xlsx"),
            mime_type: Some(
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".into(),
            ),
            size_bytes: None,
            size_human: "Export XLSX".into(),
            direct_download_url: format!(
                "https://docs.google.com/spreadsheets/d/{file_id}/export?format=xlsx"
            ),
            view_url: clean_url.to_string(),
            is_google_workspace_doc: true,
            source: "lokal".into(),
        },
        GDriveWorkspaceKind::Presentation => GDriveApiResponse {
            file_id: file_id.to_string(),
            filename: format!("presentation_{file_id}.pdf"),
            mime_type: Some("application/pdf".into()),
            size_bytes: None,
            size_human: "Export PDF".into(),
            direct_download_url: format!(
                "https://docs.google.com/presentation/d/{file_id}/export?format=pdf"
            ),
            view_url: clean_url.to_string(),
            is_google_workspace_doc: true,
            source: "lokal".into(),
        },
    }
}

fn parse_fxtwitter_tweet_local(
    fallback_user: &str,
    tweet_id: &str,
    body: &[u8],
) -> Result<TwitterVideoApiResponse> {
    let v: Value = serde_json::from_slice(body).context("Respons FxTwitter bukan JSON valid")?;
    if v.get("code").and_then(Value::as_u64) == Some(404) {
        bail!("Tweet dengan ID '{tweet_id}' tidak ditemukan atau akun bersifat privat.");
    }
    let tweet = v
        .get("tweet")
        .filter(|t| t.is_object())
        .ok_or_else(|| anyhow!("Data tweet '{tweet_id}' tidak ditemukan."))?;
    let author_username = tweet
        .pointer("/author/screen_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_user)
        .to_string();
    let author_name = tweet
        .pointer("/author/name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let text = tweet
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let tweet_url = tweet
        .get("url")
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok())
        .unwrap_or_else(|| format!("https://x.com/{author_username}/status/{tweet_id}"));

    let mut videos = Vec::new();
    if let Some(arr) = tweet.pointer("/media/videos").and_then(Value::as_array) {
        for item in arr {
            let Some(best_url) = item
                .get("url")
                .and_then(Value::as_str)
                .and_then(|u| omniget::validate_url(u).ok())
            else {
                continue;
            };
            let mut variants = Vec::new();
            if let Some(vars) = item.get("variants").and_then(Value::as_array) {
                for var in vars {
                    if let Some(vu) = var
                        .get("url")
                        .and_then(Value::as_str)
                        .and_then(|u| omniget::validate_url(u).ok())
                    {
                        variants.push(TwitterVideoVariantApi {
                            url: vu,
                            content_type: var
                                .get("content_type")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            bitrate: var
                                .get("bitrate")
                                .and_then(Value::as_u64)
                                .filter(|&b| b > 0),
                        });
                    }
                }
                variants.sort_by_key(|v| std::cmp::Reverse(v.bitrate.unwrap_or(0)));
            }
            let duration_seconds = item.get("duration").and_then(|d| {
                d.as_u64().or_else(|| {
                    d.as_f64()
                        .filter(|f| f.is_finite() && *f >= 0.0)
                        .map(|f| f.round() as u64)
                })
            });
            videos.push(TwitterVideoItemApi {
                id: item.get("id").and_then(Value::as_str).map(str::to_string),
                url: best_url,
                thumbnail_url: item
                    .get("thumbnail_url")
                    .and_then(Value::as_str)
                    .and_then(|u| omniget::validate_url(u).ok()),
                duration_seconds,
                width: item.get("width").and_then(Value::as_u64),
                height: item.get("height").and_then(Value::as_u64),
                variants,
            });
        }
    }

    let mut photos = Vec::new();
    if let Some(arr) = tweet.pointer("/media/photos").and_then(Value::as_array) {
        for p in arr {
            if let Some(pu) = p
                .get("url")
                .and_then(Value::as_str)
                .and_then(|u| omniget::validate_url(u).ok())
            {
                photos.push(pu);
            }
        }
    }
    if videos.is_empty() && photos.is_empty() {
        bail!("Tweet ini tidak memiliki video atau foto yang dapat diunduh.");
    }
    Ok(TwitterVideoApiResponse {
        tweet_id: tweet_id.to_string(),
        author_username,
        author_name,
        text,
        tweet_url,
        likes: tweet.get("likes").and_then(Value::as_u64),
        retweets: tweet.get("retweets").and_then(Value::as_u64),
        views: tweet.get("views").and_then(Value::as_u64),
        videos,
        photos,
        source: "api.fxtwitter.com (lokal)".into(),
    })
}

fn validate_youtube_channel_input(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Masukkan @handle, Channel ID (UC...), atau URL channel YouTube (contoh: @GoogleDevelopers).");
    }
    if trimmed.chars().count() > 200 || trimmed.chars().any(char::is_control) {
        bail!("Input channel YouTube tidak valid.");
    }
    Ok(trimmed.to_string())
}

fn parse_spotify_stalk_input(raw: &str) -> Result<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Masukkan URL open.spotify.com/artist|user/... atau ID/username Spotify.");
    }
    if trimmed.chars().count() > 200 || trimmed.chars().any(char::is_control) {
        bail!("Input profil Spotify tidak valid.");
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 2 && matches!(parts[0].to_ascii_lowercase().as_str(), "artist" | "user") {
        return Ok((parts[1].to_string(), Some(parts[0].to_ascii_lowercase())));
    }
    Ok((trimmed.to_string(), None))
}

/// Validasi & klasifikasi input `/stalk telegram` (satu target tunggal: username, phone E.164, atau numeric ID).
/// Menolak keras permintaan bulk (koma/titik koma/baris baru/banyak target).
pub fn parse_telegram_lookup_input(raw: &str) -> Result<TelegramLookupTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(
            "Masukkan SATU target Telegram: @username, URL t.me/..., nomor E.164 (+62...), atau User ID numerik."
        );
    }
    if trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains(',')
        || trimmed.contains(';')
    {
        bail!(
            "Lookup bulk tidak diizinkan. Kirim hanya SATU target Telegram per permintaan (username, nomor +62... dengan izin, atau User ID)."
        );
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let (explicit_mode, token) = match parts.as_slice() {
        [single] => (None, *single),
        [mode, val]
            if matches!(
                mode.to_ascii_lowercase().as_str(),
                "username" | "user" | "phone" | "id"
            ) =>
        {
            (Some(mode.to_ascii_lowercase()), *val)
        }
        _ => bail!(
            "Lookup bulk/multi-target tidak diizinkan. Gunakan satu target saja, misal: /stalk telegram @telegram"
        ),
    };

    if explicit_mode.as_deref() == Some("phone") || token.starts_with('+') {
        let cleaned: String = token
            .chars()
            .filter(|c| !matches!(c, '-' | ' ' | '(' | ')'))
            .collect();
        let digits = cleaned.strip_prefix('+').unwrap_or("");
        if !(7..=15).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
            bail!("Format nomor telepon harus E.164 internasional (contoh: +6281234567890).");
        }
        return Ok(TelegramLookupTarget::Phone(format!("+{digits}")));
    }

    if explicit_mode.as_deref() == Some("id")
        || ((5..=15).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_digit()))
    {
        if !(1..=15).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_digit()) {
            bail!("User ID Telegram harus berupa angka positif.");
        }
        return Ok(TelegramLookupTarget::UserId(token.to_string()));
    }

    let uname_raw = if let Some(rest) = token
        .strip_prefix("https://t.me/")
        .or_else(|| token.strip_prefix("http://t.me/"))
        .or_else(|| token.strip_prefix("https://telegram.me/"))
        .or_else(|| token.strip_prefix("t.me/"))
    {
        let first = rest.split(['/', '?', '#']).next().unwrap_or("");
        if first == "s" {
            rest.split(['/', '?', '#']).nth(1).unwrap_or("")
        } else {
            first
        }
    } else {
        token.trim_start_matches('@')
    };

    if !(5..=32).contains(&uname_raw.len())
        || !uname_raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!("Username Telegram tidak valid (wajib 5–32 karakter huruf, angka, atau underscore).");
    }
    Ok(TelegramLookupTarget::Username(uname_raw.to_string()))
}

fn parse_telegram_public_html(html: &str, username: &str) -> Result<PublicProfile> {
    let display_name = extract_meta_og(html, "og:title")
        .filter(|s| !s.eq_ignore_ascii_case("Telegram: Contact"))
        .unwrap_or_else(|| format!("@{username}"));
    let bio = extract_meta_og(html, "og:description").filter(|s| {
        !s.starts_with("You can contact @") && !s.starts_with("If you have Telegram, you can")
    });
    let avatar_url = extract_meta_og(html, "og:image")
        .filter(|u| !u.contains("telegram.org/img/t_logo"))
        .and_then(|u| omniget::validate_url(&u).ok());
    let mut fields = Vec::new();
    if let Some(pos) = html.find("class=\"tgme_page_extra\"") {
        let rest = &html[pos..];
        if let Some(gt) = rest.find('>') {
            let after = &rest[gt + 1..];
            if let Some(end) = after.find("</div>") {
                let extra = html_unescape(after[..end].trim());
                if !extra.is_empty() && !extra.starts_with('@') {
                    fields.push(("Statistik".into(), extra));
                }
            }
        }
    }
    if html.contains("You can contact @")
        && bio.is_none()
        && fields.is_empty()
        && avatar_url.is_none()
    {
        bail!("Username Telegram '@{username}' tidak ditemukan atau tidak memiliki profil publik.");
    }
    Ok(PublicProfile {
        platform_label: "Telegram".into(),
        display_name,
        username: Some(username.to_string()),
        id: None,
        bio,
        avatar_url: avatar_url.clone(),
        avatar_hd_url: avatar_url,
        banner_url: None,
        profile_url: Some(format!("https://t.me/{username}")),
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: Some("Preview publik t.me (fallback lokal).".into()),
    })
}

fn extract_meta_og(html: &str, property: &str) -> Option<String> {
    let needle = format!("property=\"{property}\"");
    let pos = html.find(&needle)?;
    let tail = &html[pos..];
    let cpos = tail.find("content=\"")?;
    let after = &tail[cpos + 9..];
    let end = after.find('"')?;
    let val = html_unescape(after[..end].trim());
    (!val.is_empty()).then_some(val)
}

// ============================================================================
// Validators & Utilities
// ============================================================================

pub fn check_size_limit(size_bytes: u64, max_bytes: u64) -> Result<()> {
    if size_bytes > max_bytes {
        bail!(
            "Ukuran file {:.1} MB melebihi batas {} MB Telegram Bot API.",
            size_bytes as f64 / 1_048_576.0,
            max_bytes / 1_048_576
        );
    }
    Ok(())
}

pub fn validate_query(raw: &str) -> Result<String> {
    let q = raw.trim();
    if q.is_empty() {
        bail!("Kata kunci pencarian tidak boleh kosong.");
    }
    if q.chars().count() > 200 {
        bail!("Kata kunci terlalu panjang (maksimal 200 karakter).");
    }
    if q.chars().any(char::is_control) {
        bail!("Kata kunci mengandung karakter tidak valid.");
    }
    Ok(q.to_string())
}

pub fn detect_playlist_source(raw_url: &str) -> Result<(String, PlaylistSource)> {
    let clean = omniget::validate_url(raw_url)?;
    let lower = clean.to_ascii_lowercase();
    if lower.contains("open.spotify.com/playlist/")
        || lower.contains("spotify.com/playlist/")
        || lower.contains("open.spotify.com/album/")
        || lower.contains("spotify.com/album/")
    {
        return Ok((clean, PlaylistSource::Spotify));
    }
    if (lower.contains("youtube.com/") || lower.contains("youtu.be/"))
        && (lower.contains("list=") || lower.contains("/playlist"))
    {
        return Ok((clean, PlaylistSource::YouTube));
    }
    bail!(
        "URL harus berupa playlist YouTube (youtube.com/playlist?list=...) atau playlist/album Spotify (open.spotify.com/playlist/... atau /album/...)."
    );
}

pub fn parse_ss_device(raw: Option<&str>) -> Result<SsDevice> {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("desktop") | Some("pc") | Some("web") => Ok(SsDevice::Desktop),
        Some("phone") | Some("hp") | Some("mobile") => Ok(SsDevice::Phone),
        Some("tablet") | Some("tab") | Some("ipad") => Ok(SsDevice::Tablet),
        Some(other) => {
            bail!("Mode perangkat '{other}' tidak dikenali. Pilihan: desktop, phone, tablet.")
        }
    }
}

pub fn validate_social_username(raw: &str, platform: SocialPlatform) -> Result<String> {
    if platform == SocialPlatform::Discord {
        return validate_discord_input(raw);
    }
    let trimmed = raw.trim().trim_start_matches('@');
    if trimmed.is_empty() {
        bail!("Username {} wajib diisi.", platform.label());
    }
    let max_len = match platform {
        SocialPlatform::GitHub => 39,
        SocialPlatform::Instagram => 30,
        SocialPlatform::TikTok => 24,
        SocialPlatform::Twitter => 15,
        SocialPlatform::Telegram => 32,
        SocialPlatform::YouTube | SocialPlatform::Spotify => 200,
        SocialPlatform::Discord => 19,
    };
    if trimmed.len() > max_len {
        bail!("Username {} maksimal {max_len} karakter.", platform.label());
    }
    let valid = match platform {
        SocialPlatform::GitHub => trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-'),
        SocialPlatform::Instagram | SocialPlatform::Twitter => trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_')),
        SocialPlatform::TikTok => trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
        SocialPlatform::Telegram => trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        SocialPlatform::YouTube | SocialPlatform::Spotify => !trimmed.chars().any(char::is_control),
        SocialPlatform::Discord => unreachable!(),
    };
    if !valid {
        bail!(
            "Username {} mengandung karakter tidak valid.",
            platform.label()
        );
    }
    Ok(trimmed.to_string())
}

pub fn validate_discord_input(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(
            "Masukkan Discord User ID (17-19 digit angka), contoh: /stalkdiscord 123456789012345678"
        );
    }
    if let Some(inner) = trimmed.strip_prefix("<@").and_then(|s| s.strip_suffix('>')) {
        let digits = inner.strip_prefix('!').unwrap_or(inner);
        if (17..=19).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(digits.to_string());
        }
        bail!("Format mention Discord tidak valid. Gunakan User ID 17-19 digit angka.");
    }
    if let Some(idx) = trimmed.to_ascii_lowercase().find("discord.com/users/") {
        let tail = &trimmed[idx + "discord.com/users/".len()..];
        let digits = tail.split(['/', '?', '#']).next().unwrap_or("");
        if (17..=19).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(digits.to_string());
        }
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if (17..=19).contains(&trimmed.len()) {
            return Ok(trimmed.to_string());
        }
        bail!("Discord User ID harus berupa 17-19 digit angka (Snowflake ID).");
    }
    bail!(
        "Lookup Discord publik hanya mendukung User ID numerik (17-19 digit), bukan username. \
         Aktifkan Mode Pengembang di Discord lalu salin User ID target."
    );
}

pub fn discord_missing_token_message() -> String {
    "Layanan lookup publik Discord sedang tidak merespons dan DISCORD_BOT_TOKEN belum dikonfigurasi.\n\
     Untuk hasil paling stabil, konfigurasikan Tiiezhu API (TIIEZHU_API_URL & TIIEZHU_API_KEY) atau isi DISCORD_BOT_TOKEN di .env."
        .into()
}

pub fn format_id_number(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn validate_terabox_url(raw_url: &str) -> Result<(String, String)> {
    let clean = omniget::validate_url(raw_url)?;
    let parsed = Url::parse(&clean).context("URL Terabox tidak valid")?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let is_terabox = host.contains("terabox")
        || host.contains("1024tera")
        || host.contains("4funbox")
        || host.contains("mirrobox")
        || host.contains("nephobox")
        || host.contains("momerybox")
        || host.contains("tibibox")
        || host.contains("freeterabox");
    if !is_terabox {
        bail!("URL harus berasal dari domain Terabox (misalnya terabox.com / 1024terabox.com / teraboxapp.com).");
    }

    // Extract surl from `/s/<surl>` or `?surl=<surl>`.
    let mut surl: Option<String> = None;
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if let Some(pos) = segs.iter().position(|&s| s == "s") {
        if let Some(raw_code) = segs.get(pos + 1) {
            let trimmed = raw_code.trim_start_matches('1');
            if !trimmed.is_empty()
                && trimmed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                surl = Some(trimmed.to_string());
            }
        }
    }
    if surl.is_none() {
        for (k, v) in parsed.query_pairs() {
            if k == "surl" && !v.trim().is_empty() {
                let trimmed = v.trim().trim_start_matches('1');
                if !trimmed.is_empty()
                    && trimmed
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    surl = Some(trimmed.to_string());
                    break;
                }
            }
        }
    }
    let surl = surl.ok_or_else(|| {
        anyhow!("Tidak dapat membaca kode tautan (surl) Terabox. Gunakan format https://terabox.com/s/...")
    })?;
    Ok((clean, surl))
}

pub fn validate_clooud_upload_ext(raw_ext: &str) -> Result<(&'static str, &'static str)> {
    match raw_ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" => Ok(("png", "image/png")),
        "jpg" | "jpeg" => Ok(("jpg", "image/jpeg")),
        "webp" => Ok(("webp", "image/webp")),
        "mp4" => Ok(("mp4", "video/mp4")),
        "mp3" => Ok(("mp3", "audio/mpeg")),
        other => bail!(
            "Format file '{other}' tidak didukung oleh uploader. Format yang didukung: PNG, JPG, JPEG, WebP, MP4, MP3."
        ),
    }
}

pub fn build_multipart_image_body(
    bytes: &[u8],
    filename: &str,
    mime: &str,
    boundary: &str,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 256);
    let header = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"files[]\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
    );
    body.extend_from_slice(header.as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

// ============================================================================
// Parsers
// ============================================================================

pub fn parse_ytdlp_search_jsonl(stdout: &str, limit: usize) -> Vec<SearchResult> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(title) = v
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let url = v
            .get("webpage_url")
            .or_else(|| v.get("url"))
            .and_then(Value::as_str)
            .map(|u| {
                if u.starts_with("http://") || u.starts_with("https://") {
                    u.to_string()
                } else {
                    format!("https://www.youtube.com/watch?v={u}")
                }
            })
            .or_else(|| {
                v.get("id")
                    .and_then(Value::as_str)
                    .map(|id| format!("https://www.youtube.com/watch?v={id}"))
            });
        let Some(valid_url) = url.and_then(|u| omniget::validate_url(&u).ok()) else {
            continue;
        };
        let channel = v
            .get("channel")
            .or_else(|| v.get("uploader"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let duration = v
            .get("duration_string")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                v.get("duration")
                    .and_then(|d| {
                        d.as_u64().or_else(|| {
                            d.as_f64()
                                .filter(|f| f.is_finite() && *f >= 0.0)
                                .map(|f| f.round() as u64)
                        })
                    })
                    .map(fmt_short_duration)
            })
            .unwrap_or_else(|| "?".into());

        out.push(SearchResult {
            title: title.to_string(),
            url: valid_url,
            channel,
            duration,
        });
        if out.len() >= limit {
            break;
        }
    }
    out
}

pub fn parse_ytdlp_playlist_jsonl(stdout: &str) -> Result<PlaylistInfo> {
    let mut playlist_title: Option<String> = None;
    let mut playlist_author: Option<String> = None;
    let mut tracks = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if playlist_title.is_none() {
            playlist_title = v
                .get("playlist_title")
                .or_else(|| v.get("playlist"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        if playlist_author.is_none() {
            playlist_author = v
                .get("playlist_uploader")
                .or_else(|| v.get("playlist_channel"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        let Some(title) = v
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let artist = v
            .get("channel")
            .or_else(|| v.get("uploader"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let duration = v
            .get("duration_string")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                v.get("duration")
                    .and_then(|d| {
                        d.as_u64().or_else(|| {
                            d.as_f64()
                                .filter(|f| f.is_finite() && *f >= 0.0)
                                .map(|f| f.round() as u64)
                        })
                    })
                    .map(fmt_short_duration)
            });
        let url = v
            .get("webpage_url")
            .or_else(|| v.get("url"))
            .and_then(Value::as_str)
            .map(|u| {
                if u.starts_with("http://") || u.starts_with("https://") {
                    u.to_string()
                } else {
                    format!("https://www.youtube.com/watch?v={u}")
                }
            })
            .or_else(|| {
                v.get("id")
                    .and_then(Value::as_str)
                    .map(|id| format!("https://www.youtube.com/watch?v={id}"))
            })
            .and_then(|u| omniget::validate_url(&u).ok());

        tracks.push(PlaylistTrack {
            title: title.to_string(),
            artist,
            duration,
            url,
        });
    }

    if tracks.is_empty() {
        bail!("Playlist YouTube kosong atau tidak dapat diakses secara publik.");
    }
    Ok(PlaylistInfo {
        source: PlaylistSource::YouTube,
        title: playlist_title.unwrap_or_else(|| "Playlist YouTube".into()),
        author: playlist_author,
        tracks,
    })
}

fn extract_spotify_playlist_id(url: &str) -> Option<String> {
    let rest = url
        .find("/playlist/")
        .map(|i| &url[i + "/playlist/".len()..])
        .or_else(|| url.find("/album/").map(|i| &url[i + "/album/".len()..]))?;
    let id = rest.split(['/', '?', '#']).next()?;
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()) {
        Some(id.to_string())
    } else {
        None
    }
}

pub fn parse_spotify_embed_playlist(html: &str) -> Option<PlaylistInfo> {
    let marker = "id=\"__NEXT_DATA__\"";
    let pos = html.find(marker)?;
    let after = &html[pos..];
    let gt = after.find('>')?;
    let body = &after[gt + 1..];
    let end = body.find("</script>")?;
    let v: Value = serde_json::from_str(body[..end].trim()).ok()?;
    let ent = v.pointer("/props/pageProps/state/data/entity")?;
    let title = ent
        .get("name")
        .or_else(|| ent.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Playlist Spotify")
        .to_string();
    let author = ent
        .get("subtitle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let track_list = ent.get("trackList").and_then(Value::as_array)?;

    let mut tracks = Vec::new();
    for item in track_list {
        let Some(t_title) = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let artist = item
            .get("subtitle")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let duration = item
            .get("duration")
            .and_then(Value::as_u64)
            .map(|ms| fmt_short_duration(ms / 1000));
        let url = item
            .get("uri")
            .and_then(Value::as_str)
            .and_then(|uri| uri.strip_prefix("spotify:track:"))
            .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()))
            .map(|id| format!("https://open.spotify.com/track/{id}"));
        tracks.push(PlaylistTrack {
            title: t_title.to_string(),
            artist,
            duration,
            url,
        });
    }
    if tracks.is_empty() {
        return None;
    }
    Some(PlaylistInfo {
        source: PlaylistSource::Spotify,
        title,
        author,
        tracks,
    })
}

pub fn parse_github_profile(v: &Value) -> Result<PublicProfile> {
    let login = v
        .get("login")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Data profil GitHub tidak lengkap."))?
        .to_string();
    let display_name = v
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| login.clone());
    let id = v.get("id").and_then(Value::as_u64).map(|n| n.to_string());
    let bio = v
        .get("bio")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let avatar_url = v
        .get("avatar_url")
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok());
    let profile_url = v
        .get("html_url")
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok())
        .or_else(|| Some(format!("https://github.com/{login}")));

    let mut fields = Vec::new();
    if let Some(n) = v.get("followers").and_then(Value::as_u64) {
        fields.push(("Followers".into(), format_id_number(n)));
    }
    if let Some(n) = v.get("following").and_then(Value::as_u64) {
        fields.push(("Following".into(), format_id_number(n)));
    }
    if let Some(n) = v.get("public_repos").and_then(Value::as_u64) {
        fields.push(("Repo Publik".into(), format_id_number(n)));
    }
    if let Some(loc) = v
        .get("location")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        fields.push(("Lokasi".into(), loc.to_string()));
    }
    if let Some(comp) = v
        .get("company")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        fields.push(("Organisasi".into(), comp.to_string()));
    }

    Ok(PublicProfile {
        platform_label: "GitHub".into(),
        display_name,
        username: Some(login),
        id,
        bio,
        avatar_url: avatar_url.clone(),
        avatar_hd_url: avatar_url,
        banner_url: None,
        profile_url,
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: None,
    })
}

pub fn parse_tiktok_profile_html(html: &str, requested_username: &str) -> Result<PublicProfile> {
    if let Some(root) = extract_script_json(html, "__UNIVERSAL_DATA_FOR_REHYDRATION__") {
        let user_detail = root
            .pointer("/__DEFAULT_SCOPE__/webapp.user-detail")
            .or_else(|| root.get("webapp.user-detail"));
        if let Some(detail) = user_detail {
            if let Some(status_code) = detail.get("statusCode").and_then(Value::as_i64) {
                if status_code == 10202 || status_code == 10221 {
                    bail!("Profil TikTok '@{requested_username}' tidak ditemukan.");
                }
            }
            if let Some(info) = detail.get("userInfo") {
                if let Some(user) = info.get("user") {
                    let unique_id = user
                        .get("uniqueId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(requested_username)
                        .to_string();
                    let nickname = user
                        .get("nickname")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&unique_id)
                        .to_string();
                    let user_id = user
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let bio = user
                        .get("signature")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let verified = user.get("verified").and_then(Value::as_bool);
                    let is_private = user.get("privateAccount").and_then(Value::as_bool);
                    let avatar_url = user
                        .get("avatarLarger")
                        .or_else(|| user.get("avatarMedium"))
                        .or_else(|| user.get("avatarThumb"))
                        .and_then(Value::as_str)
                        .and_then(|u| omniget::validate_url(u).ok());
                    let stats = info.get("stats").or_else(|| info.get("statsV2"));
                    let resp = TikTokProfileApiResponse {
                        username: unique_id.clone(),
                        user_id,
                        display_name: nickname,
                        bio,
                        verified,
                        is_private,
                        avatar_url,
                        profile_url: format!("https://www.tiktok.com/@{unique_id}"),
                        followers: stats.and_then(|s| json_u64(s, "followerCount")),
                        following: stats.and_then(|s| json_u64(s, "followingCount")),
                        likes: stats.and_then(|s| {
                            json_u64(s, "heartCount").or_else(|| json_u64(s, "heart"))
                        }),
                        video_count: stats.and_then(|s| json_u64(s, "videoCount")),
                        recent_videos: Vec::new(),
                    };
                    return Ok(tiktok_api_to_profile(resp));
                }
            }
        }
    }
    bail!("Halaman publik TikTok tidak memuat data profil '@{requested_username}'.")
}

/// Parse respons JSON publik dari UtilityHub (`GET /api/stalk/tiktok?username=...`).
pub fn parse_utilityhub_tiktok_json(v: &Value, requested_username: &str) -> Result<PublicProfile> {
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        let msg = v
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(errsafe::sanitize)
            .unwrap_or_else(|| {
                format!("Profil TikTok '@{requested_username}' tidak ditemukan atau sedang tidak tersedia.")
            });
        bail!("{msg}");
    }
    let Some(data) = v.get("data").filter(|d| d.is_object()) else {
        bail!("Respons UtilityHub TikTok tidak berisi data profil.");
    };
    let user = data.get("user").filter(|u| u.is_object()).unwrap_or(data);
    let stats = data
        .get("stats")
        .filter(|s| s.is_object())
        .or_else(|| user.get("stats").filter(|s| s.is_object()));

    let unique_id = user
        .get("uniqueId")
        .or_else(|| data.get("uniqueId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(requested_username)
        .to_string();
    let nickname = user
        .get("nickname")
        .or_else(|| data.get("nickname"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&unique_id)
        .to_string();
    let user_id = user
        .get("id")
        .or_else(|| data.get("id"))
        .and_then(|x| {
            x.as_str()
                .map(str::to_string)
                .or_else(|| x.as_u64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty());
    let bio = user
        .get("signature")
        .or_else(|| data.get("signature"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let verified = user
        .get("verified")
        .or_else(|| data.get("verified"))
        .and_then(Value::as_bool);
    let is_private = user
        .get("privateAccount")
        .or_else(|| data.get("privateAccount"))
        .and_then(Value::as_bool);
    let avatar_url = user
        .get("rawAvatarUrl")
        .or_else(|| data.get("rawAvatarUrl"))
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok())
        .or_else(|| {
            user.get("avatarUrl")
                .or_else(|| data.get("avatarUrl"))
                .and_then(Value::as_str)
                .and_then(|u| {
                    if u.starts_with('/') {
                        omniget::validate_url(&format!("{UTILITYHUB_ORIGIN}{u}")).ok()
                    } else {
                        omniget::validate_url(u).ok()
                    }
                })
        });
    let profile_url = user
        .get("tiktokUrl")
        .or_else(|| data.get("tiktokUrl"))
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok())
        .unwrap_or_else(|| format!("https://www.tiktok.com/@{unique_id}"));

    let resp = TikTokProfileApiResponse {
        username: unique_id,
        user_id,
        display_name: nickname,
        bio,
        verified,
        is_private,
        avatar_url,
        profile_url,
        followers: stats.and_then(|s| json_u64(s, "followerCount")),
        following: stats.and_then(|s| json_u64(s, "followingCount")),
        likes: stats.and_then(|s| json_u64(s, "heartCount").or_else(|| json_u64(s, "heart"))),
        video_count: stats.and_then(|s| json_u64(s, "videoCount")),
        recent_videos: Vec::new(),
    };
    let mut prof = tiktok_api_to_profile(resp);
    if let Some(region) = data
        .get("region")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        prof.fields.push(("Wilayah".into(), region.to_string()));
    }
    if let Some(joined) = data
        .get("joinedDate")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        prof.fields.push(("Bergabung".into(), joined.to_string()));
    }
    if prof.is_private {
        prof.media_note = Some(
            "Akun TikTok ini bersifat privat — hanya info profil dasar publik yang tersedia."
                .into(),
        );
    }
    Ok(prof)
}

/// Parse respons JSON publik dari tikwm (`GET https://www.tikwm.com/api/user/info?unique_id=...`).
/// Satu item story Instagram aktif dari scraperapi.to.
#[derive(Clone, Debug)]
pub struct InstagramStory {
    pub id: Option<String>,
    /// "photo" atau "video".
    pub media_type: String,
    /// Tautan media langsung (CDN Instagram, bertanda tangan & bisa kedaluwarsa).
    pub media_url: String,
    pub taken_at: Option<u64>,
}

const SCRAPERAPI_STORIES_MAX_DEPTH: usize = 8;
const SCRAPERAPI_STORIES_DIAG_MAX_CHARS: usize = 200;

const KNOWN_STORY_CONTAINERS: &[&str] = &[
    "stories",
    "data",
    "items",
    "result",
    "reel",
    "reels",
    "tray",
    "feed",
    "user",
    "edges",
    "node",
    "feed_reels_tray",
    "edge_reels_tray_to_reel",
];

fn is_scraperapi_quota_error(msg: &str) -> bool {
    let trimmed = msg.trim();
    trimmed.starts_with("payment_required") || trimmed.starts_with("plan_limit_reached")
}

fn value_has_quota_error(v: &Value) -> bool {
    match v {
        Value::String(s) => is_scraperapi_quota_error(s),
        Value::Object(obj) => ["code", "error", "message"]
            .iter()
            .filter_map(|k| obj.get(*k).and_then(Value::as_str))
            .any(is_scraperapi_quota_error),
        _ => false,
    }
}

/// Sanitasi pesan error API: hapus URL mentah (termasuk URL media), lalu jalankan `errsafe::sanitize`.
fn sanitize_scraperapi_error_msg(raw: &str) -> String {
    let stripped = raw
        .split_whitespace()
        .map(|tok| {
            let core = tok.trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | '<' | '>'
                )
            });
            if crate::tiiezhu_v14::is_http_url(core) {
                "[url]"
            } else {
                tok
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    errsafe::sanitize(stripped.trim())
}

fn extract_error_field_message(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Object(obj) => ["message", "error", "code"].iter().find_map(|k| {
            let val = obj.get(*k)?;
            match val {
                Value::String(s) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                }
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            }
        }),
        _ => None,
    }
}

fn sanitize_shape_key(key: &str) -> String {
    let cleaned = sanitize_scraperapi_error_msg(key);
    cleaned.chars().take(32).collect()
}

fn format_key_list(map: &serde_json::Map<String, Value>) -> String {
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    const MAX_KEYS: usize = 8;
    let shown: Vec<String> = keys
        .iter()
        .take(MAX_KEYS)
        .map(|k| sanitize_shape_key(k))
        .collect();
    if keys.len() > MAX_KEYS {
        format!("{}, …", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

/// Sketsa bentuk JSON hanya berisi nama kunci tingkat atas & level kedua (tanpa nilai, URL, atau key).
fn describe_json_shape(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            if map.is_empty() {
                return "objek kosong".to_owned();
            }
            let mut parts = vec![format!("kunci tingkat atas: {}", format_key_list(map))];
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for key in keys.into_iter().take(4) {
                let Some(val) = map.get(key) else {
                    continue;
                };
                match val {
                    Value::Object(child) if !child.is_empty() => {
                        parts.push(format!(
                            "{} berisi: {}",
                            sanitize_shape_key(key),
                            format_key_list(child)
                        ));
                    }
                    Value::Array(arr) => {
                        if let Some(child) = arr.first().and_then(Value::as_object) {
                            if !child.is_empty() {
                                parts.push(format!(
                                    "{}[] berisi: {}",
                                    sanitize_shape_key(key),
                                    format_key_list(child)
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
            parts.join("; ")
        }
        Value::Array(arr) => {
            if let Some(child) = arr.first().and_then(Value::as_object) {
                if !child.is_empty() {
                    return format!("array berisi kunci: {}", format_key_list(child));
                }
            }
            "array".to_owned()
        }
        Value::Null => "tipe: null".to_owned(),
        Value::Bool(_) => "tipe: boolean".to_owned(),
        Value::Number(_) => "tipe: angka".to_owned(),
        Value::String(_) => "tipe: string".to_owned(),
    }
}

fn unrecognized_stories_shape_error(v: &Value) -> anyhow::Error {
    let raw = format!(
        "Format respons story Instagram tidak dikenali ({}).",
        describe_json_shape(v)
    );
    let sanitized = errsafe::sanitize(&raw);
    if sanitized.chars().count() > SCRAPERAPI_STORIES_DIAG_MAX_CHARS {
        let cut: String = sanitized
            .chars()
            .take(SCRAPERAPI_STORIES_DIAG_MAX_CHARS - 1)
            .collect();
        anyhow!("{cut}…")
    } else {
        anyhow!("{sanitized}")
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Parse timestamp ISO-8601 (`YYYY-MM-DDTHH:MM:SS[.frac][Z|±HH:MM]`) menjadi Unix epoch detik.
fn parse_iso8601_to_epoch(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 19 || !s.is_ascii() {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let min: u32 = s[14..16].parse().ok()?;
    let sec: u32 = s[17..19].parse().ok()?;

    if year < 1970 || !(1..=12).contains(&month) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if day == 0 || day > max_day {
        return None;
    }

    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        rest = &after_dot[frac_len..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest.eq_ignore_ascii_case("z") {
        0
    } else if rest.starts_with('+') || rest.starts_with('-') {
        let sign: i64 = if rest.starts_with('+') { 1 } else { -1 };
        let tz = &rest[1..];
        let (oh, om): (i64, i64) = if tz.len() == 5 && tz.as_bytes()[2] == b':' {
            (tz[0..2].parse().ok()?, tz[3..5].parse().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse().ok()?, tz[2..4].parse().ok()?)
        } else {
            return None;
        };
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec))?
        .checked_sub(offset_secs)?;
    u64::try_from(secs).ok()
}

fn parse_story_taken_at(item: &Value) -> Option<u64> {
    [
        "taken_at",
        "taken_at_timestamp",
        "timestamp",
        "createdUtc",
        "created_at",
    ]
    .iter()
    .find_map(|key| {
        let value = item.get(*key)?;
        if let Some(n) = value.as_u64() {
            return Some(if n >= 1_000_000_000_000 { n / 1000 } else { n });
        }
        let s = value.as_str()?.trim();
        if let Ok(n) = s.parse::<u64>() {
            return Some(if n >= 1_000_000_000_000 { n / 1000 } else { n });
        }
        parse_iso8601_to_epoch(s)
    })
}

fn extract_display_resources_url(item: &Value) -> Option<&str> {
    let arr = item.get("display_resources")?.as_array()?;
    let mut best: Option<(u64, &str)> = None;
    for res in arr {
        let Some(src) = res.get("src").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !crate::tiiezhu_v14::is_http_url(src) {
            continue;
        }
        let width = res
            .get("config_width")
            .or_else(|| res.get("width"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        // Ambil resolusi terbesar; jika sama/tanpa lebar, pilih elemen terakhir.
        if best.is_none_or(|(best_w, _)| width >= best_w) {
            best = Some((width, src));
        }
    }
    best.map(|(_, src)| src)
}

fn extract_first_array_url<'a>(arr: &'a [Value], key: &str) -> Option<&'a str> {
    arr.iter()
        .filter_map(|v| v.get(key).and_then(Value::as_str).map(str::trim))
        .find(|u| crate::tiiezhu_v14::is_http_url(u))
}

fn extract_story_item(item: &Value) -> Option<InstagramStory> {
    if !item.is_object() {
        return None;
    }

    let video_direct = ["video_url", "videoUrl"].iter().find_map(|key| {
        item.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| crate::tiiezhu_v14::is_http_url(u))
    });
    let video_version = item
        .get("video_versions")
        .and_then(Value::as_array)
        .and_then(|arr| extract_first_array_url(arr, "url"));
    let has_video_source = video_direct.is_some() || video_version.is_some();

    let media_url = video_direct
        .or(video_version)
        .or_else(|| {
            [
                "media_url",
                "url",
                "display_url",
                "image_url",
                "image",
                "thumbnail_url",
                "thumbnail_src",
            ]
            .iter()
            .find_map(|key| {
                item.get(*key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|u| crate::tiiezhu_v14::is_http_url(u))
            })
        })
        .or_else(|| extract_display_resources_url(item))
        .or_else(|| {
            item.pointer("/image_versions2/candidates")
                .and_then(Value::as_array)
                .and_then(|arr| extract_first_array_url(arr, "url"))
        })?;

    let media_type = ["media_type", "mediaType", "type"]
        .iter()
        .find_map(|key| match item.get(*key) {
            Some(Value::String(s)) => {
                let lower = s.trim().to_ascii_lowercase();
                match lower.as_str() {
                    "video" | "2" => Some("video"),
                    "image" | "photo" | "1" => Some("photo"),
                    _ => None,
                }
            }
            Some(Value::Number(n)) if n.as_u64() == Some(2) => Some("video"),
            Some(Value::Number(n)) if n.as_u64() == Some(1) => Some("photo"),
            _ => None,
        })
        .unwrap_or_else(|| {
            let path = media_url
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if item.get("is_video").and_then(Value::as_bool) == Some(true)
                || has_video_source
                || path.ends_with(".mp4")
                || path.ends_with(".mov")
                || path.ends_with(".webm")
            {
                "video"
            } else {
                "photo"
            }
        });

    Some(InstagramStory {
        id: ["id", "pk", "shortcode"]
            .iter()
            .find_map(|key| match item.get(*key)? {
                Value::String(id) => {
                    let t = id.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                }
                Value::Number(id) => Some(id.to_string()),
                _ => None,
            }),
        media_type: media_type.to_owned(),
        media_url: media_url.to_owned(),
        taken_at: parse_story_taken_at(item),
    })
}

#[derive(Default)]
struct StoriesExtractState {
    stories: Vec<InstagramStory>,
    saw_highlights: bool,
    saw_empty_container: bool,
    saw_unparsed_items: bool,
    saw_unknown_nested: bool,
}

fn is_highlights_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("highlights") || key.eq_ignore_ascii_case("highlight_reels")
}

fn is_media_variant_key(key: &str) -> bool {
    matches!(
        key,
        "video_versions" | "image_versions2" | "display_resources" | "candidates"
    )
}

fn is_non_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::String(s) => !s.trim().is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

fn collect_stories(v: &Value, depth: usize, state: &mut StoriesExtractState) {
    if depth > SCRAPERAPI_STORIES_MAX_DEPTH {
        if is_non_empty_value(v) {
            state.saw_unparsed_items = true;
        }
        return;
    }

    match v {
        Value::Array(arr) => {
            if arr.is_empty() {
                state.saw_empty_container = true;
                return;
            }
            for el in arr {
                let Some(obj) = el.as_object() else {
                    state.saw_unparsed_items = true;
                    continue;
                };
                // 1. GraphQL edge: { "node": { ... } }
                if let Some(node) = obj.get("node").filter(|n| n.is_object()) {
                    let has_sub = ["items", "stories", "edges", "tray", "reels", "reel"]
                        .iter()
                        .any(|k| node.get(*k).is_some());
                    if has_sub {
                        collect_stories(node, depth + 1, state);
                    } else if let Some(story) = extract_story_item(node) {
                        state.stories.push(story);
                    } else {
                        let before = state.stories.len();
                        let before_empty = state.saw_empty_container;
                        collect_stories(node, depth + 1, state);
                        if state.stories.len() == before
                            && state.saw_empty_container == before_empty
                        {
                            state.saw_unparsed_items = true;
                        }
                    }
                    continue;
                }
                // 2. Tray / reel wrapper: { "items": [...] } (jangan ambil thumbnail tray sebagai story)
                if obj.contains_key("items")
                    || obj.contains_key("stories")
                    || obj.contains_key("edges")
                {
                    for wrapper_key in ["items", "stories", "edges"] {
                        if let Some(sub) = obj.get(wrapper_key) {
                            match sub {
                                Value::Null => state.saw_empty_container = true,
                                Value::Array(a) if a.is_empty() => {
                                    state.saw_empty_container = true;
                                }
                                Value::Object(m) if m.is_empty() => {
                                    state.saw_empty_container = true;
                                }
                                Value::Array(_) | Value::Object(_) => {
                                    collect_stories(sub, depth + 1, state);
                                }
                                _ => state.saw_unparsed_items = true,
                            }
                        }
                    }
                    continue;
                }
                // 3. Item story langsung
                if let Some(story) = extract_story_item(el) {
                    state.stories.push(story);
                    continue;
                }
                // 4. Objek tak dikenal di dalam array
                if !obj.is_empty() {
                    let before = state.stories.len();
                    let before_empty = state.saw_empty_container;
                    collect_stories(el, depth + 1, state);
                    if state.stories.len() == before && state.saw_empty_container == before_empty {
                        state.saw_unparsed_items = true;
                    }
                } else {
                    state.saw_unparsed_items = true;
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                state.saw_empty_container = true;
                return;
            }
            // Telusuri kunci wadah dikenal lebih dulu, lalu kunci lain (kecuali highlights).
            let mut known_entries = Vec::new();
            let mut other_entries = Vec::new();
            for (k, val) in map {
                if is_highlights_key(k) {
                    if is_non_empty_value(val) {
                        state.saw_highlights = true;
                    }
                    continue;
                }
                if is_media_variant_key(k) {
                    continue;
                }
                if KNOWN_STORY_CONTAINERS.contains(&k.as_str()) {
                    known_entries.push(val);
                } else {
                    other_entries.push(val);
                }
            }
            for val in known_entries {
                match val {
                    Value::Null => state.saw_empty_container = true,
                    Value::Array(a) if a.is_empty() => state.saw_empty_container = true,
                    Value::Object(m) if m.is_empty() => state.saw_empty_container = true,
                    Value::Array(_) | Value::Object(_) => collect_stories(val, depth + 1, state),
                    _ => {}
                }
            }
            for val in other_entries {
                match val {
                    Value::Array(a) if !a.is_empty() => {
                        let before = state.stories.len();
                        let before_empty = state.saw_empty_container;
                        collect_stories(val, depth + 1, state);
                        if state.stories.len() == before
                            && state.saw_empty_container == before_empty
                        {
                            state.saw_unknown_nested = true;
                        }
                    }
                    Value::Object(m) if !m.is_empty() => {
                        let before = state.stories.len();
                        let before_empty = state.saw_empty_container;
                        collect_stories(val, depth + 1, state);
                        if state.stories.len() == before
                            && state.saw_empty_container == before_empty
                        {
                            state.saw_unknown_nested = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Parse respons `POST /scrape/instagram-scraper/stories` (scraperapi.to) secara generik & toleran.
/// Mendukung array datar, wadah objek (`stories.items`, `data.tray.items`, `data.user.stories`),
/// GraphQL `edges[].node[.items[]]`, array tray, serta berbagai nama kunci media/timestamp.
/// Respons kosong (`{}`, `data: null`, `stories: null`, `[]`, highlights-only) → `Ok(vec![])`.
/// Error API jujur diteruskan setelah sanitasi; bentuk tak dikenal memuat sketsa nama kunci saja.
pub fn parse_scraperapi_stories_json(v: &Value) -> Result<Vec<InstagramStory>> {
    match v {
        Value::String(s) => {
            if is_scraperapi_quota_error(s) {
                return Err(anyhow!("Kuota layanan untuk story Instagram telah habis."));
            }
            return Err(unrecognized_stories_shape_error(v));
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            return Err(unrecognized_stories_shape_error(v));
        }
        Value::Object(obj) => {
            if let Some(err_val) = obj.get("error") {
                if value_has_quota_error(err_val) {
                    return Err(anyhow!("Kuota layanan untuk story Instagram telah habis."));
                }
                if let Some(msg) = extract_error_field_message(err_val) {
                    return Err(anyhow!("layanan: {}", sanitize_scraperapi_error_msg(&msg)));
                }
            }
            if obj.get("success").and_then(Value::as_bool) == Some(false) {
                if obj.get("error").is_some_and(value_has_quota_error)
                    || obj.get("message").is_some_and(value_has_quota_error)
                {
                    return Err(anyhow!("Kuota layanan untuk story Instagram telah habis."));
                }
                if let Some(msg) = obj
                    .get("message")
                    .and_then(extract_error_field_message)
                    .or_else(|| obj.get("error").and_then(extract_error_field_message))
                {
                    return Err(anyhow!("layanan: {}", sanitize_scraperapi_error_msg(&msg)));
                }
                return Err(anyhow!("Layanan menolak permintaan story Instagram."));
            }
        }
        Value::Array(_) => {}
    }

    let mut state = StoriesExtractState::default();
    collect_stories(v, 0, &mut state);

    if !state.stories.is_empty() {
        return Ok(state.stories);
    }

    if let Some(obj) = v.as_object() {
        if obj.get("success").and_then(Value::as_bool) != Some(true) {
            if let Some(msg) = obj.get("message").and_then(extract_error_field_message) {
                if is_scraperapi_quota_error(&msg) {
                    return Err(anyhow!("Kuota layanan untuk story Instagram telah habis."));
                }
                return Err(anyhow!("layanan: {}", sanitize_scraperapi_error_msg(&msg)));
            }
        }
    }

    if state.saw_highlights && !state.saw_unparsed_items {
        tracing::info!(
            "scraperapi.to stories: tidak ada story aktif, hanya highlights tersedia (diabaikan)"
        );
        return Ok(Vec::new());
    }

    if state.saw_unparsed_items || (!state.saw_empty_container && state.saw_unknown_nested) {
        return Err(unrecognized_stories_shape_error(v));
    }

    Ok(Vec::new())
}

/// Parse respons `POST /scrape/instagram-scraper/userInfo` (scraperapi.to) menjadi
/// `PublicProfile` untuk fallback `/stalk ig`. Toleran terhadap bentuk datar maupun
/// bersarang (`data.user`, `user.userInfo`, `user`, `data`, `result`).
pub fn parse_scraperapi_user_info_json(
    v: &Value,
    requested_username: &str,
) -> Result<PublicProfile> {
    if let Some(error) = v
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| v.as_str())
    {
        if error.starts_with("payment_required") || error.starts_with("plan_limit_reached") {
            return Err(anyhow!(
                "Kuota scraperapi.to untuk profil Instagram telah habis."
            ));
        }
        bail!(
            "scraperapi.to menolak permintaan: {}",
            errsafe::sanitize(error)
        );
    }

    let user = [
        v.pointer("/data/user"),
        v.pointer("/user/userInfo"),
        v.get("user"),
        v.get("data"),
        v.get("result"),
        Some(v),
    ]
    .into_iter()
    .flatten()
    .find(|cand| {
        cand.is_object()
            && [
                "username",
                "full_name",
                "fullName",
                "follower_count",
                "followers",
                "edge_followed_by",
                "biography",
            ]
            .iter()
            .any(|k| cand.get(*k).is_some())
    })
    .ok_or_else(|| anyhow!("Format respons profil Instagram dari scraperapi.to tidak dikenali."))?;

    let pick_str = |keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| {
            user.get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
    };
    let pick_u64 = |keys: &[&str], nested: Option<&str>| -> Option<u64> {
        keys.iter()
            .find_map(|k| json_u64(user, k))
            .or_else(|| nested.and_then(|p| user.pointer(p)).and_then(Value::as_u64))
    };

    let username = pick_str(&["username"]).unwrap_or_else(|| requested_username.to_string());
    let display_name =
        pick_str(&["full_name", "fullName", "name"]).unwrap_or_else(|| username.clone());
    let id = ["id", "pk"].iter().find_map(|k| match user.get(*k)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    let bio = pick_str(&["biography", "bio"]);
    let avatar_url = pick_str(&[
        "profile_pic_url_hd",
        "profile_pic_url",
        "profilePicUrlHd",
        "profilePicUrl",
        "avatar",
    ])
    .and_then(|u| omniget::validate_url(&u).ok());
    let is_private = user
        .get("is_private")
        .or_else(|| user.get("isPrivate"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_verified = user
        .get("is_verified")
        .or_else(|| user.get("isVerified"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut fields = Vec::new();
    if is_verified {
        fields.push(("Terverifikasi".into(), "Ya ✓".into()));
    }
    if let Some(cat) = pick_str(&["category_name", "category"]) {
        fields.push(("Kategori".into(), cat));
    }
    if let Some(n) = pick_u64(
        &["follower_count", "followers", "followers_count"],
        Some("/edge_followed_by/count"),
    ) {
        fields.push(("Followers".into(), format_id_number(n)));
    }
    if let Some(n) = pick_u64(
        &["following_count", "following", "followings_count"],
        Some("/edge_follow/count"),
    ) {
        fields.push(("Following".into(), format_id_number(n)));
    }
    if let Some(n) = pick_u64(
        &["media_count", "posts", "posts_count"],
        Some("/edge_owner_to_timeline_media/count"),
    ) {
        fields.push(("Postingan".into(), format_id_number(n)));
    }
    if let Some(ext) =
        pick_str(&["external_url", "externalUrl"]).and_then(|u| omniget::validate_url(&u).ok())
    {
        fields.push(("Tautan".into(), ext));
    }

    Ok(PublicProfile {
        platform_label: "Instagram".into(),
        display_name,
        username: Some(username.clone()),
        id,
        bio,
        avatar_url: avatar_url.clone(),
        avatar_hd_url: avatar_url,
        banner_url: None,
        profile_url: Some(format!("https://www.instagram.com/{username}/")),
        is_private,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: Some(
            "Profil publik via scraperapi.to (tanpa login; untuk story aktif gunakan /igstory)."
                .into(),
        ),
    })
}

pub fn parse_tikwm_user_info_json(v: &Value, requested_username: &str) -> Result<PublicProfile> {
    if v.get("code").and_then(Value::as_i64) != Some(0) {
        let msg = v
            .get("msg")
            .and_then(Value::as_str)
            .map(errsafe::sanitize)
            .unwrap_or_else(|| "Profil TikTok tidak tersedia di layanan cadangan.".into());
        bail!("{msg}");
    }
    let Some(data) = v.get("data").filter(|d| d.is_object()) else {
        bail!("Respons layanan cadangan tidak memuat data profil.");
    };
    let Some(user) = data.get("user").filter(|u| u.is_object()) else {
        bail!("Respons layanan cadangan tidak memuat objek user.");
    };
    let stats = data.get("stats").filter(|s| s.is_object());
    let unique_id = user
        .get("uniqueId")
        .or_else(|| user.get("unique_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(requested_username)
        .to_string();
    let nickname = user
        .get("nickname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&unique_id)
        .to_string();
    let user_id = user
        .get("id")
        .and_then(|x| {
            x.as_str()
                .map(str::to_string)
                .or_else(|| x.as_u64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty());
    let bio = user
        .get("signature")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let verified = user.get("verified").and_then(Value::as_bool);
    let is_private = user.get("privateAccount").and_then(Value::as_bool);
    let avatar_url = user
        .get("avatarLarger")
        .or_else(|| user.get("avatarMedium"))
        .or_else(|| user.get("avatarThumb"))
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok());
    let resp = TikTokProfileApiResponse {
        username: unique_id.clone(),
        user_id,
        display_name: nickname,
        bio,
        verified,
        is_private,
        avatar_url,
        profile_url: format!("https://www.tiktok.com/@{unique_id}"),
        followers: stats.and_then(|s| json_u64(s, "followerCount")),
        following: stats.and_then(|s| json_u64(s, "followingCount")),
        likes: stats.and_then(|s| json_u64(s, "heartCount").or_else(|| json_u64(s, "heart"))),
        video_count: stats.and_then(|s| json_u64(s, "videoCount")),
        recent_videos: Vec::new(),
    };
    Ok(tiktok_api_to_profile(resp))
}

pub fn parse_instagram_public_html(html: &str, requested_username: &str) -> Result<PublicProfile> {
    let og_title = extract_meta_content(html, "og:title");
    let og_image =
        extract_meta_content(html, "og:image").and_then(|u| omniget::validate_url(&u).ok());
    let og_desc = extract_meta_content(html, "og:description");
    let meta_desc = extract_meta_content(html, "description");

    let primary_desc = meta_desc.as_deref().or(og_desc.as_deref()).unwrap_or("");
    let title_str = og_title.as_deref().unwrap_or("");
    let has_profile_marker = title_str.contains("(@")
        || (primary_desc.contains("Followers") && primary_desc.contains("Following"));
    if !has_profile_marker {
        bail!(
            "Profil publik Instagram '@{requested_username}' tidak ditemukan atau dibatasi login."
        );
    }

    let (display_name, parsed_user) = if let Some(at_idx) = title_str.find("(@") {
        let name = title_str[..at_idx].trim().to_string();
        let after_at = &title_str[at_idx + 2..];
        let uname = after_at
            .find(')')
            .map(|end| after_at[..end].trim().to_string())
            .filter(|s| !s.is_empty());
        let display = if name.is_empty() {
            uname
                .clone()
                .unwrap_or_else(|| requested_username.to_string())
        } else {
            name
        };
        (display, uname)
    } else {
        (requested_username.to_string(), None)
    };
    let username = parsed_user.unwrap_or_else(|| requested_username.to_string());

    let mut fields = Vec::new();
    if let Some(stats_part) = primary_desc.split(" - ").next() {
        for segment in stats_part.split(", ") {
            let seg = segment.trim();
            if let Some(val) = seg.strip_suffix(" Followers") {
                fields.push(("Followers".into(), val.trim().to_string()));
            } else if let Some(val) = seg.strip_suffix(" Following") {
                fields.push(("Following".into(), val.trim().to_string()));
            } else if let Some(val) = seg
                .strip_suffix(" Posts")
                .or_else(|| seg.strip_suffix(" Post"))
            {
                fields.push(("Postingan".into(), val.trim().to_string()));
            }
        }
    }
    let bio = meta_desc.as_deref().and_then(|d| {
        let marker = "on Instagram: \"";
        let pos = d.find(marker)?;
        let tail = &d[pos + marker.len()..];
        let stripped = tail.strip_suffix('"').unwrap_or(tail).trim();
        (!stripped.is_empty()).then(|| stripped.to_string())
    });

    Ok(PublicProfile {
        platform_label: "Instagram".into(),
        display_name,
        username: Some(username.clone()),
        id: None,
        bio,
        avatar_url: og_image.clone(),
        avatar_hd_url: og_image,
        banner_url: None,
        profile_url: Some(format!("https://www.instagram.com/{username}/")),
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: Some(
            "Profil publik saja (tanpa login; akun privat & Stories tidak tersedia).".into(),
        ),
    })
}

pub fn decode_discord_snowflake_date(id: &str) -> Option<String> {
    const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;
    let snowflake = id.parse::<u64>().ok()?;
    let ts_ms = (snowflake >> 22).checked_add(DISCORD_EPOCH_MS)?;
    let secs = (ts_ms / 1000) as i64;
    let (y, m, d, hh, mm, ss) = unix_secs_to_utc_ymdhms(secs)?;
    Some(format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z"))
}

fn unix_secs_to_utc_ymdhms(secs: i64) -> Option<(i64, u32, u32, u32, u32, u32)> {
    if secs < 0 {
        return None;
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;

    // Howard Hinnant civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if m <= 2 { y + 1 } else { y };
    Some((year, m, d, hh, mm, ss))
}

pub fn parse_discord_user_response(v: &Value) -> Result<PublicProfile> {
    let d = v.get("data").unwrap_or(v);
    if let Some(code) = d.get("code").and_then(Value::as_u64) {
        if code == 10013 {
            bail!("Pengguna Discord tidak ditemukan.");
        }
        bail!("Discord mengembalikan kode error {code}.");
    }
    if let Some(err) = v.get("error").and_then(Value::as_str) {
        bail!("Gagal mengambil profil Discord: {err}");
    }
    let id = d
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| (17..=19).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| anyhow!("ID pengguna Discord tidak ditemukan di respons."))?
        .to_string();
    let username = d
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Username Discord tidak ditemukan di respons."))?
        .to_string();
    let global_name = d
        .get("global_name")
        .or_else(|| d.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let discriminator = d
        .get("discriminator")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let display_name = global_name.clone().unwrap_or_else(|| username.clone());
    let full_username = match discriminator {
        Some(disc) if disc != "0" && disc != "0000" => format!("{username}#{disc}"),
        _ => username.clone(),
    };
    let avatar_hash = d
        .get("avatar")
        .and_then(Value::as_str)
        .filter(|h| is_safe_discord_hash(h));
    let (avatar_url, avatar_hd_url) = if let Some(hash) = avatar_hash {
        let ext = if hash.starts_with("a_") { "gif" } else { "png" };
        (
            format!("https://cdn.discordapp.com/avatars/{id}/{hash}.{ext}?size=256"),
            format!("https://cdn.discordapp.com/avatars/{id}/{hash}.{ext}?size=1024"),
        )
    } else {
        let default_idx = match discriminator {
            Some(disc) if disc != "0" && disc != "0000" => {
                disc.parse::<u64>().map(|n| n % 5).unwrap_or(0)
            }
            _ => id.parse::<u64>().map(|n| (n >> 22) % 6).unwrap_or(0),
        };
        let def = format!("https://cdn.discordapp.com/embed/avatars/{default_idx}.png");
        (def.clone(), def)
    };
    let banner_url = d
        .get("banner")
        .and_then(Value::as_str)
        .filter(|h| is_safe_discord_hash(h))
        .map(|hash| {
            let ext = if hash.starts_with("a_") { "gif" } else { "png" };
            format!("https://cdn.discordapp.com/banners/{id}/{hash}.{ext}?size=1024")
        });
    let avatar_decoration_url = d
        .get("avatar_decoration_data")
        .and_then(|dec| dec.get("asset"))
        .and_then(Value::as_str)
        .filter(|a| is_safe_discord_hash(a))
        .map(|asset| {
            format!("https://cdn.discordapp.com/avatar-decoration-presets/{asset}.png?size=256")
        });
    let accent_color = d
        .get("accent_color")
        .and_then(Value::as_u64)
        .map(|c| format!("#{:06X}", c & 0xFF_FFFF))
        .or_else(|| {
            d.get("banner_color")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let is_bot = d.get("bot").and_then(Value::as_bool).unwrap_or(false);
    let is_system = d.get("system").and_then(Value::as_bool).unwrap_or(false);
    let flags = d
        .get("public_flags")
        .or_else(|| d.get("flags"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let resp = DiscordProfileApiResponse {
        id: id.clone(),
        username,
        full_username,
        global_name,
        display_name,
        is_bot,
        is_system,
        created_at_utc: decode_discord_snowflake_date(&id),
        badges: decode_discord_badges(flags),
        avatar_url,
        avatar_hd_url,
        banner_url,
        accent_color,
        avatar_decoration_url,
    };
    Ok(discord_api_to_profile(resp))
}

fn decode_discord_badges(flags: u64) -> Vec<String> {
    const BADGES: &[(u64, &str)] = &[
        (1 << 0, "Discord Staff"),
        (1 << 1, "Partner"),
        (1 << 2, "HypeSquad Events"),
        (1 << 3, "Bug Hunter Lv.1"),
        (1 << 6, "HypeSquad Bravery"),
        (1 << 7, "HypeSquad Brilliance"),
        (1 << 8, "HypeSquad Balance"),
        (1 << 9, "Early Supporter"),
        (1 << 14, "Bug Hunter Lv.2"),
        (1 << 16, "Verified Bot"),
        (1 << 17, "Early Verified Bot Developer"),
        (1 << 18, "Certified Moderator"),
        (1 << 22, "Active Developer"),
    ];
    BADGES
        .iter()
        .filter(|&&(bit, _)| flags & bit != 0)
        .map(|&(_, name)| name.to_string())
        .collect()
}

fn is_safe_discord_hash(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn parse_terabox_shorturlinfo(v: &Value) -> Result<TeraboxInfo> {
    if let Some(errno) = v.get("errno").and_then(Value::as_i64) {
        if errno != 0 {
            let msg = v
                .get("errmsg")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("tautan tidak ditemukan atau butuh login/verifikasi");
            bail!("Terabox mengembalikan error ({errno}): {msg}");
        }
    }
    let list = v
        .get("list")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Daftar file Terabox tidak ditemukan di respons."))?;
    let mut files = Vec::new();
    for item in list {
        let filename = item
            .get("server_filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("terabox_file")
            .to_string();
        let size_bytes = item
            .get("size")
            .and_then(|x| x.as_u64().or_else(|| x.as_str()?.parse().ok()))
            .unwrap_or(0);
        let is_dir = item
            .get("isdir")
            .and_then(|x| x.as_u64().or_else(|| x.as_str()?.parse().ok()))
            .unwrap_or(0)
            == 1;
        let dlink = item
            .get("dlink")
            .and_then(Value::as_str)
            .and_then(|u| omniget::validate_url(u).ok());
        files.push(TeraboxFile {
            filename,
            size_bytes,
            dlink,
            is_dir,
        });
    }
    if files.is_empty() {
        bail!("Tidak ada file di dalam tautan Terabox ini.");
    }
    Ok(TeraboxInfo {
        share_url: String::new(),
        surl: String::new(),
        files,
    })
}

pub fn parse_clooud_upload_detail(v: &Value) -> Result<ClooudUploadResult> {
    let first = v
        .get("files")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .or_else(|| v.get("data"))
        .unwrap_or(v);
    let url = first
        .get("url")
        .or_else(|| first.get("link"))
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok())
        .ok_or_else(|| anyhow!("Server uploader tidak mengembalikan tautan file yang valid."))?;
    let name = first
        .get("name")
        .or_else(|| first.get("filename"))
        .and_then(Value::as_str)
        .unwrap_or("file")
        .to_string();
    let mime = first
        .get("mime")
        .or_else(|| first.get("mimetype"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let size_bytes = first
        .get("size")
        .and_then(|x| x.as_u64().or_else(|| x.as_str()?.parse().ok()));
    let expires_in = first
        .get("expires_in")
        .or_else(|| first.get("expired"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let uploaded_at = first
        .get("uploaded_at")
        .and_then(Value::as_str)
        .map(str::to_string);

    Ok(ClooudUploadResult {
        url,
        name,
        mime,
        size_bytes,
        expires_in,
        uploaded_at,
    })
}

fn extract_clooud_error(v: &Value) -> Option<String> {
    v.get("error")
        .or_else(|| v.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

// ============================================================================
// Low-level HTTP / HTML / Formatting Helpers
// ============================================================================

pub(crate) async fn read_bytes_limited(
    resp: Response,
    max_bytes: u64,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    if let Some(len) = response_content_length(&resp) {
        check_size_limit(len, max_bytes)?;
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.context("Gagal membaca body respons HTTP")?;
        let new_len = (out.len() as u64).saturating_add(chunk.len() as u64);
        check_size_limit(new_len, max_bytes)?;
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn response_content_type(resp: &Response) -> String {
    resp.headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn response_content_length(resp: &Response) -> Option<u64> {
    resp.headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| resp.content_length())
}

fn ext_from_image_meta(ctype: &str, bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        return "png";
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "jpg";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "gif";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "webp";
    }
    if ctype.contains("png") {
        "png"
    } else if ctype.contains("gif") {
        "gif"
    } else if ctype.contains("webp") {
        "webp"
    } else {
        "jpg"
    }
}

fn detect_media_ext(ctype: &str, url: &str, default_ext: &str) -> String {
    if ctype.contains("audio/mpeg") || ctype.contains("audio/mp3") {
        return "mp3".into();
    }
    if ctype.contains("audio/mp4") || ctype.contains("audio/m4a") {
        return "m4a".into();
    }
    if ctype.contains("video/mp4") {
        return "mp4".into();
    }
    if ctype.contains("video/webm") {
        return "webm".into();
    }
    if ctype.contains("image/png") {
        return "png".into();
    }
    if ctype.contains("image/webp") {
        return "webp".into();
    }
    if ctype.contains("image/jpeg") {
        return "jpg".into();
    }
    if let Some(ext) = url
        .split('?')
        .next()
        .and_then(|p| p.rsplit('/').next())
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
        .filter(|e| {
            matches!(
                e.as_str(),
                "mp4"
                    | "mp3"
                    | "m4a"
                    | "webm"
                    | "mkv"
                    | "mov"
                    | "jpg"
                    | "jpeg"
                    | "png"
                    | "webp"
                    | "gif"
            )
        })
    {
        return ext;
    }
    default_ext.to_string()
}

fn sanitize_stem(hint: &str) -> String {
    let cleaned: String = hint
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "media".into()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn fmt_short_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn last_non_empty_line(text: &str) -> Option<&str> {
    text.lines().rev().map(str::trim).find(|l| !l.is_empty())
}

fn extract_script_json(html: &str, marker: &str) -> Option<Value> {
    let pos = html.find(marker)?;
    let after = &html[pos..];
    let gt = after.find('>')?;
    let body = &after[gt + 1..];
    let end = body.find("</script>")?;
    serde_json::from_str(body[..end].trim()).ok()
}

fn json_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key)
        .and_then(|x| x.as_u64().or_else(|| x.as_str()?.parse().ok()))
}

pub(crate) fn html_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&i| i <= 12) {
            let ent = &after[..semi];
            let decoded_char: Option<char> = match ent {
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "nbsp" => Some(' '),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded_char {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    // JSON-escape yang kadang muncul di HTML hasil scrape (mis. URL di
    // dalam JSON): samakan dengan perilaku lama tools::html_unescape.
    out.replace("\\u002F", "/")
        .replace("\\u0026", "&")
        .replace("\\/", "/")
}

pub(crate) fn extract_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    for quote in ['"', '\''] {
        let needle = format!("{attr}={quote}");
        if let Some(pos) = lower.find(&needle) {
            let start = pos + needle.len();
            if let Some(end) = tag[start..].find(quote) {
                return Some(&tag[start..start + end]);
            }
        }
    }
    None
}

pub(crate) fn extract_meta_content(html: &str, prop: &str) -> Option<String> {
    let prop_lower = prop.to_ascii_lowercase();
    let mut rest = html;
    while let Some(idx) = rest.to_ascii_lowercase().find("<meta") {
        let after = &rest[idx..];
        let Some(end) = after.find('>') else {
            break;
        };
        let tag = &after[..=end];
        let tag_lower = tag.to_ascii_lowercase();
        let matches_prop = tag_lower.contains(&format!("property=\"{prop_lower}\""))
            || tag_lower.contains(&format!("property='{prop_lower}'"))
            || tag_lower.contains(&format!("name=\"{prop_lower}\""))
            || tag_lower.contains(&format!("name='{prop_lower}'"));
        if matches_prop {
            if let Some(val) = extract_attr(tag, "content") {
                let decoded = html_unescape(val.trim());
                if !decoded.is_empty() {
                    return Some(decoded);
                }
            }
        }
        rest = &after[end + 1..];
    }
    None
}

// ============================================================================
// Unit & Local Mock HTTP Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn fetch_ig_stories_without_key_errors_honestly() {
        let client =
            TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into()).unwrap();
        let cancel = CancellationToken::new();
        let err = client
            .fetch_ig_stories("instagram", &cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("belum dikonfigurasi"), "{err}");
    }

    #[tokio::test]
    async fn fetch_ig_stories_serves_cache_without_key() {
        let client =
            TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into()).unwrap();
        let story = InstagramStory {
            id: Some("1".into()),
            media_type: "photo".into(),
            media_url: "https://example.com/s.jpg".into(),
            taken_at: Some(1_700_000_000),
        };
        client
            .stalk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put_ig_stories("instagram".into(), vec![story], Instant::now());
        let cancel = CancellationToken::new();
        let got = client.fetch_ig_stories("instagram", &cancel).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].media_url, "https://example.com/s.jpg");
        assert_eq!(got[0].media_type, "photo");
    }

    static SCRAPERAPI_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn ig_stories_daily_guard_limits_upstream_calls() {
        let _guard = SCRAPERAPI_TEST_LOCK.lock().await;
        let today = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() / 86_400)
            .unwrap_or(0);
        *IG_STORIES_DAILY_CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (today, 0);
        for _ in 0..IG_STORIES_MAX_DAILY_CALLS {
            assert!(ig_stories_reserve_daily_call());
        }
        assert!(!ig_stories_reserve_daily_call());
        *IG_STORIES_DAILY_CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (today, 0);
    }

    #[test]
    fn parse_scraperapi_stories_array_form() {
        let response = serde_json::json!([
            {
                "id": 123,
                "media_type": "video",
                "video_url": "https://cdn.example/story.mp4",
                "media_url": "https://cdn.example/ignored.jpg",
                "taken_at": 1700000000,
                "timestamp": 1700000099
            },
            {
                "pk": "photo-1",
                "type": "image",
                "video_url": "",
                "media_url": null,
                "image_url": "https://cdn.example/story.jpg",
                "timestamp": "1700000001"
            }
        ]);
        let stories = parse_scraperapi_stories_json(&response).unwrap();

        assert_eq!(stories.len(), 2);
        assert_eq!(stories[0].id.as_deref(), Some("123"));
        assert_eq!(stories[0].media_type, "video");
        assert_eq!(stories[0].media_url, "https://cdn.example/story.mp4");
        assert_eq!(stories[0].taken_at, Some(1700000000));
        assert_eq!(stories[1].id.as_deref(), Some("photo-1"));
        assert_eq!(stories[1].media_type, "photo");
        assert_eq!(stories[1].media_url, "https://cdn.example/story.jpg");
        assert_eq!(stories[1].taken_at, Some(1700000001));

        assert!(parse_scraperapi_stories_json(&serde_json::json!([]))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn parse_scraperapi_stories_object_forms() {
        for key in ["stories", "data", "items", "result"] {
            let response = serde_json::json!({
                (key): [{
                    "id": null,
                    "pk": false,
                    "shortcode": "story-code",
                    "url": "https://cdn.example/story.jpg",
                    "taken_at": -1,
                    "timestamp": "invalid",
                    "created_at": "1700000002"
                }]
            });
            let stories = parse_scraperapi_stories_json(&response).unwrap();

            assert_eq!(stories.len(), 1);
            assert_eq!(stories[0].id.as_deref(), Some("story-code"));
            assert_eq!(stories[0].media_type, "photo");
            assert_eq!(stories[0].media_url, "https://cdn.example/story.jpg");
            assert_eq!(stories[0].taken_at, Some(1700000002));
        }

        for response in [
            serde_json::json!({"stories": []}),
            serde_json::json!({"stories": {}, "data": []}),
        ] {
            assert!(parse_scraperapi_stories_json(&response).unwrap().is_empty());
        }
    }

    #[test]
    fn parse_scraperapi_stories_quota_and_unknown_shape() {
        for response in [
            serde_json::json!({"error": "payment_required: kuota habis", "stories": []}),
            serde_json::json!({"error": "plan_limit_reached"}),
            serde_json::json!("payment_required: kuota habis"),
            serde_json::json!("plan_limit_reached"),
        ] {
            let error = parse_scraperapi_stories_json(&response).unwrap_err();
            assert!(error.to_string().contains("Kuota"));
        }

        for response in [
            serde_json::json!(null),
            serde_json::json!("unknown"),
            serde_json::json!(42),
            serde_json::json!({"unknown_root": {"nested_a": 1, "nested_b": "val"}}),
        ] {
            let error = parse_scraperapi_stories_json(&response).unwrap_err();
            assert!(error.to_string().contains("tidak dikenali"), "{error}");
        }

        let response = serde_json::json!([
            null,
            42,
            "invalid",
            {},
            {"id": "missing-url"},
            {"video_url": ""},
            {"url": false},
            {"thumbnail_url": "https://cdn.example/thumbnail.jpg"}
        ]);
        let stories = parse_scraperapi_stories_json(&response).unwrap();
        assert_eq!(stories.len(), 1);
        assert_eq!(stories[0].media_url, "https://cdn.example/thumbnail.jpg");
        assert_eq!(stories[0].media_type, "photo");
        assert!(stories[0].id.is_none());
        assert!(stories[0].taken_at.is_none());
    }

    #[test]
    fn parse_scraperapi_stories_media_fallbacks() {
        for (item, expected_type) in [
            (
                serde_json::json!({"url": "https://cdn.example/story.MP4?token=123"}),
                "video",
            ),
            (
                serde_json::json!({"display_url": "https://cdn.example/story.mov#frame"}),
                "video",
            ),
            (
                serde_json::json!({"media_url": "https://cdn.example/story.webm"}),
                "video",
            ),
            (
                serde_json::json!({"thumbnail_url": "https://cdn.example/story.jpg"}),
                "photo",
            ),
            (
                serde_json::json!({
                    "media_type": "video",
                    "image_url": "https://cdn.example/story.jpg"
                }),
                "video",
            ),
            (
                serde_json::json!({
                    "media_type": "image",
                    "is_video": true,
                    "url": "https://cdn.example/story.mp4"
                }),
                "photo",
            ),
            (
                serde_json::json!({
                    "type": "photo",
                    "video_url": "https://cdn.example/story.mp4"
                }),
                "photo",
            ),
            (
                serde_json::json!({
                    "media_type": "unknown",
                    "type": "video",
                    "url": "https://cdn.example/story.jpg"
                }),
                "video",
            ),
            (
                serde_json::json!({
                    "is_video": true,
                    "url": "https://cdn.example/story.jpg"
                }),
                "video",
            ),
            (
                serde_json::json!({
                    "is_video": false,
                    "url": "https://cdn.example/story.mp4"
                }),
                "video",
            ),
        ] {
            let response = serde_json::json!([item]);
            let stories = parse_scraperapi_stories_json(&response).unwrap();
            assert_eq!(stories.len(), 1);
            assert_eq!(stories[0].media_type, expected_type);
        }
    }

    async fn spawn_mock_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(String, usize) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let count = counter.fetch_add(1, Ordering::SeqCst);
                let h = handler.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let (status, extra_headers, body) = h(req_str, count);
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let mut hdrs = String::new();
                    for (k, v) in extra_headers {
                        hdrs.push_str(&format!("{k}: {v}\r\n"));
                    }
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{hdrs}\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn client_sends_bearer_auth_and_parses_all_v1_endpoints() {
        let key = "tz_live_0123456789abcdef0123456789abcdef";
        let expected_auth = format!("authorization: bearer {key}");
        let (base_url, srv) = spawn_mock_server(move |req, _| {
            let lower = req.to_ascii_lowercase();
            let first_line = req.lines().next().unwrap_or("");
            if first_line.starts_with("GET /health ") {
                return (
                    200,
                    vec![],
                    r#"{"status":"ok","service":"tiiezhu-api","version":"0.1.0","time_wib":"2026-11-30T20:00:00+07:00"}"#.into(),
                );
            }
            assert!(
                lower.contains(&expected_auth),
                "Header Authorization Bearer wajib terkirim: {req}"
            );
            if first_line.starts_with("GET /v1/usage/me") {
                (
                    200,
                    vec![],
                    r#"{"key":{"name":"bot","masked_key":"tz_live_01234567...","revoked":false},"quota":{"date_wib":"2026-11-30","daily_limit":30,"requests_today":5,"remaining_today":25,"reset_at_wib":"2026-12-01T00:00:00+07:00","burst_limit_per_minute":10,"burst_used_last_minute":1},"total_requests":42}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/stalk/tiktok") {
                (
                    200,
                    vec![],
                    r#"{"platform":"tiktok","username":"demo","user_id":"99","display_name":"Demo User","bio":"Halo","verified":true,"is_private":false,"avatar_url":"https://example.com/av.jpg","profile_url":"https://www.tiktok.com/@demo","followers":1200,"following":10,"likes":5500,"video_count":12,"recent_videos":[{"id":"1","title":"Vid 1","url":"https://www.tiktok.com/@demo/video/1","duration_seconds":15,"view_count":900}],"source":"tiktok_public_html"}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/stalk/instagram") {
                (
                    200,
                    vec![],
                    r#"{"platform":"instagram","username":"igdemo","display_name":"IG Demo","bio":"Bio","followers_text":"10K","following_text":"100","posts_text":"50","avatar_url":"https://example.com/ig.jpg","profile_url":"https://www.instagram.com/igdemo/","note":"Profil publik saja","source":"instagram_public_html"}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/stalk/discord") {
                (
                    200,
                    vec![],
                    r##"{"platform":"discord","id":"123456789012345678","username":"dcuser","full_username":"dcuser","global_name":"DC Global","display_name":"DC Global","is_bot":false,"is_system":false,"created_at_utc":"2015-12-06T00:00:00Z","badges":["Active Developer"],"avatar_url":"https://cdn.discordapp.com/embed/avatars/0.png","avatar_hd_url":"https://cdn.discordapp.com/embed/avatars/0.png","banner_url":null,"accent_color":"#5865F2","avatar_decoration_url":null,"source":"japi_rest"}"##.into(),
                )
            } else if first_line.starts_with("GET /v1/capcut") {
                (
                    200,
                    vec![],
                    r#"{"platform":"capcut","title":"Template Keren","source_url":"https://www.capcut.com/t/abc","resolved_url":"https://www.capcut.com/t/abc","video_url":"https://cdn.capcut.com/v.mp4","thumbnail_url":null,"duration_seconds":12,"source":"capcut_html"}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/mediafire") {
                (
                    200,
                    vec![],
                    r#"{"platform":"mediafire","quick_key":"abcd1234ef56","filename":"demo.zip","size_bytes":2048,"size_human":"2 KB","file_type":"application/zip","direct_url":"https://download123.mediafire.com/demo.zip","source_url":"https://www.mediafire.com/file/abcd1234ef56/demo.zip/file"}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/spotify") {
                (
                    200,
                    vec![],
                    r#"{"platform":"spotify","track_id":"4cOdK2wGLETKBW3PvgPWqT","title":"Song X","artists":["Artist A"],"artist_display":"Artist A","duration_ms":200000,"cover_url":null,"preview_audio_url":null,"track_url":"https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT","search_query":"Artist A - Song X official audio","youtube_match_url":null,"source":"spotify_embed"}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/pinterest") {
                (
                    200,
                    vec![],
                    r#"{"platform":"pinterest","title":"Pin Keren","description":null,"source_url":"https://pin.it/abc","resolved_url":"https://www.pinterest.com/pin/1/","image_url":"https://i.pinimg.com/736x/a.jpg","original_image_url":"https://i.pinimg.com/originals/a.jpg","video_url":null,"source":"pinterest_html"}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/download/capcut") {
                (
                    200,
                    vec![],
                    r#"{"platform":"capcut","template_id":"7317240207450615041","title":"Template Keren","author":"Kreator Demo","video_url":"https://cdn.capcut.com/v.mp4","cover_url":"https://cdn.capcut.com/c.jpg","source_url":"https://www.capcut.com/t/abc","resolved_url":"https://www.capcut.com/t/abc","preview_only":true,"source":"capcut_html"}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/download/tiktok-mp3") {
                (
                    200,
                    vec![],
                    r#"{"platform":"tiktok","video_id":"7106594312292453675","title":"Lagu Viral","author_username":"kreator","author_nickname":"Kreator","duration_seconds":30,"play_count":1000,"cover_url":"https://p16-sign.tiktokcdn.com/c.jpg","audio_url":"https://sf16-ies-music.tiktokcdn.com/a.mp3","music_title":"Lagu Viral","source":"tikwm"}"#.into(),
                )
            } else if first_line.starts_with("GET /v1/download") {
                (
                    200,
                    vec![],
                    r#"{"id":"abc","title":"Video Demo","uploader":"Uploader","channel":"Chan","extractor":"Youtube","webpage_url":"https://youtu.be/abc","duration_seconds":90,"view_count":10,"like_count":2,"thumbnail":null,"direct_url":"https://cdn.example.com/v.mp4","formats_count":1,"formats":[{"format_id":"18","ext":"mp4","resolution":"360p","height":360,"fps":30.0,"filesize_bytes":5000,"vcodec":"avc1","acodec":"mp4a","url":"https://cdn.example.com/v.mp4"}]}"#.into(),
                )
            } else {
                (404, vec![], r#"{"error":{"code":"not_found","message":"not found","status":404}}"#.into())
            }
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        assert!(client.is_configured());
        let cancel = CancellationToken::new();

        let h = client.health(&cancel).await.unwrap();
        assert_eq!(h.status, "ok");

        let usage = client.usage_me(&cancel).await.unwrap();
        assert_eq!(usage.quota.remaining_today, 25);

        let tt = client.stalk_tiktok_api("demo", &cancel).await.unwrap();
        assert_eq!(tt.display_name, "Demo User");
        assert_eq!(tt.media_items.len(), 1);

        let ig = client.stalk_instagram_api("igdemo", &cancel).await.unwrap();
        assert_eq!(ig.display_name, "IG Demo");

        let dc = client
            .stalk_discord_api("123456789012345678", &cancel)
            .await
            .unwrap();
        assert_eq!(dc.display_name, "DC Global");

        // URL tes memakai IP literal publik 93.184.216.34 (example.com):
        // DNS VM memetakan semua hostname ke 198.18.243.x (benchmarking)
        // sehingga validate_public_url menolaknya; mock mengabaikan isi URL.
        let cc = client
            .resolve_capcut("https://93.184.216.34/t/abc", &cancel)
            .await
            .unwrap();
        assert_eq!(cc.title, "Template Keren");
        // v44: endpoint baru `/v1/download/capcut` mengembalikan bentuk
        // baru (template_id + preview_only).
        assert!(cc.preview_only);
        assert_eq!(cc.template_id, "7317240207450615041");

        let mp3 = client
            .resolve_tiktok_mp3(
                "https://www.tiktok.com/@kreator/video/7106594312292453675",
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(mp3.title, "Lagu Viral");
        assert_eq!(mp3.audio_url, "https://sf16-ies-music.tiktokcdn.com/a.mp3");

        let mf = client
            .resolve_mediafire(
                "https://93.184.216.34/file/abcd1234ef56/demo.zip/file",
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(mf.filename, "demo.zip");

        let sp = client
            .resolve_spotify(
                "https://93.184.216.34/track/4cOdK2wGLETKBW3PvgPWqT",
                false,
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(sp.artist_display, "Artist A");

        let pin = client
            .resolve_pinterest("https://93.184.216.34/abc", &cancel)
            .await
            .unwrap();
        assert_eq!(
            pin.original_image_url.as_deref(),
            Some("https://i.pinimg.com/originals/a.jpg")
        );

        let dl = client
            .download_info("https://93.184.216.34/abc", &cancel)
            .await
            .unwrap();
        assert_eq!(dl.title, "Video Demo");
        assert_eq!(dl.formats_count, 1);

        srv.abort();
    }

    /// v31: endpoint anggota memakai token sesi `tzmbr_` (bukan key layanan)
    /// dan mem-parse bentuk respons kontrak v1.23/v1.24.
    #[tokio::test]
    async fn member_endpoints_use_session_token_and_parse_v124_contract() {
        let service_key = "tz_live_servicekey0123456789abcdef";
        let (base_url, srv) = spawn_mock_server(move |req, _| {
            let first = req.lines().next().unwrap_or("");
            let lower = req.to_ascii_lowercase();
            // Sesi diterbitkan dengan key layanan; semua endpoint anggota
            // dengan token sesi.
            if first.starts_with("POST /v1/bot/members/42/session") {
                assert!(
                    lower.contains("authorization: bearer tz_live_servicekey0123456789abcdef"),
                    "issue session harus pakai key layanan: {req}"
                );
                return (
                    200,
                    vec![],
                    r#"{"token":"tzmbr_testtoken0123456789abcdef0123456789abcdef","expires_at_wib":"2027-01-01T00:00:00+07:00","member_id":7,"username":"alice"}"#.into(),
                );
            }
            assert!(
                lower.contains("authorization: bearer tzmbr_testtoken0123456789abcdef0123456789abcdef"),
                "endpoint anggota harus pakai token sesi: {req}"
            );
            if first.starts_with("GET /v1/members/me") {
                (
                    200,
                    vec![],
                    r#"{"member":{"id":7,"telegram_user_id":42,"username":"alice","first_name":"Alice","status":"Aktif","created_at_wib":"2026-12-01T10:00:00+07:00","last_seen_wib":null,"blacklist_reason":null,"blacklisted_at_wib":null},"keys":[{"id":"k1","name":"Utama","key_prefix":"abc123","masked_key":"tz_live_abc123...","scopes":["all"],"daily_limit":50,"revoked":false,"created_at_wib":"2026-12-01T10:00:00+07:00","last_used_at_wib":null,"expires_at_wib":null,"requests_today":3,"kind":"Normal","quota_mode":"Daily","total_limit":null,"total_used":0}],"quota_wallet":{"daily_remaining_total":25,"gift_friend_remaining":10,"gift_owner_remaining":5,"gift_total_remaining":15,"forecast_hours":12.5}}"#.into(),
                )
            } else if first.starts_with("POST /v1/members/quota-gifts") {
                (
                    200,
                    vec![],
                    r#"{"id":"g1","from_member_id":7,"to_member_id":8,"amount":10,"source":"daily","funded_from":"daily","created_at_wib":"2026-12-03T10:00:00+07:00","from_member_name":"alice"}"#.into(),
                )
            } else if first.starts_with("POST /v1/members/quota-requests/friend/r2/respond") {
                // v31: path respond yang benar (kontrak API v1.23) — HARUS dicek
                // SEBELUM arm create di bawah karena prefix-nya tumpang tindih.
                (
                    200,
                    vec![],
                    r#"{"id":"r2","requester_member_id":9,"target_member_id":7,"amount":3,"note":null,"status":"approved","created_at_wib":"2026-12-03T09:00:00+07:00","decided_at_wib":"2026-12-03T10:00:00+07:00","decided_by":"alice","requester_name":"carol","target_name":"alice"}"#.into(),
                )
            } else if first.starts_with("POST /v1/members/quota-requests/friend") {
                (
                    200,
                    vec![],
                    r#"{"id":"r1","requester_member_id":7,"target_member_id":8,"amount":5,"note":"tolong","status":"pending","created_at_wib":"2026-12-03T10:00:00+07:00","decided_at_wib":null,"decided_by":null,"requester_name":"alice","target_name":"budi"}"#.into(),
                )
            } else if first.starts_with("GET /v1/members/quota-requests/friend/incoming") {
                (
                    200,
                    vec![],
                    r#"[{"id":"r2","requester_member_id":9,"target_member_id":7,"amount":3,"note":null,"status":"pending","created_at_wib":"2026-12-03T09:00:00+07:00","decided_at_wib":null,"decided_by":null,"requester_name":"carol","target_name":"alice"}]"#.into(),
                )
            } else if first.starts_with("POST /v1/members/redeem") {
                (
                    200,
                    vec![],
                    r#"{"id":"g2","from_member_id":0,"to_member_id":7,"amount":20,"source":"redeem","funded_from":"redeem","created_at_wib":"2026-12-03T10:00:00+07:00","from_member_name":null}"#.into(),
                )
            } else if first.starts_with("POST /v1/members/bug-reports") {
                (200, vec![], r#"{"id":"b1","status":"open"}"#.into())
            } else if first.starts_with("GET /v1/members/daily-bonus") {
                (
                    200,
                    vec![],
                    r#"{"can_claim":true,"streak":6,"last_claim_date_wib":"2026-12-02","next_claim_at_wib":"2026-12-04T00:00:00+07:00","today_amount":15}"#.into(),
                )
            } else if first.starts_with("POST /v1/members/daily-bonus") {
                (
                    200,
                    vec![],
                    r#"{"claimed_amount":15,"streak":7,"next_claim_at_wib":"2026-12-04T00:00:00+07:00","quota_wallet":{"daily_remaining_total":25,"gift_friend_remaining":10,"gift_owner_remaining":20,"gift_total_remaining":30,"forecast_hours":12.5}}"#.into(),
                )
            } else if first.starts_with("POST /v1/members/keys/k1/reveal") {
                (
                    200,
                    vec![],
                    r#"{"key":"tz_live_abc123fullkeyhere","key_prefix":"abc123"}"#.into(),
                )
            } else if first.starts_with("POST /v1/members/keys/k1/rotate") {
                (
                    200,
                    vec![],
                    r#"{"id":"k1","prefix":"xyz789","masked_key":"tz_live_xyz789...","key":"tz_live_xyz789newkeyhere","manage_token":"tzmt_abc","name":"Utama","scopes":["all"],"daily_limit":50}"#.into(),
                )
            } else {
                (
                    404,
                    vec![],
                    r#"{"error":{"code":"not_found","message":"not found","status":404}}"#.into(),
                )
            }
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some(service_key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        let session = client.issue_member_session(42, &cancel).await.unwrap();
        assert_eq!(session.member_id, 7);
        assert_eq!(session.username.as_deref(), Some("alice"));
        assert!(session.token.starts_with("tzmbr_"));

        let token = session.token.clone();
        let me = client.member_me(&token, &cancel).await.unwrap();
        assert_eq!(me.member.id, 7);
        assert_eq!(me.keys.len(), 1);
        assert_eq!(me.keys[0].masked_key, "tz_live_abc123...");
        assert_eq!(me.quota_wallet.gift_total_remaining, 15);

        let gift = client
            .member_send_gift(&token, "budi", 10, &cancel)
            .await
            .unwrap();
        assert_eq!(gift.amount, 10);
        let req = client
            .member_request_quota(&token, "budi", 5, Some("tolong"), &cancel)
            .await
            .unwrap();
        assert_eq!(req.status, "pending");
        let incoming = client
            .member_incoming_requests(&token, &cancel)
            .await
            .unwrap();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].requester_name.as_deref(), Some("carol"));
        let decided = client
            .member_respond_request(&token, "r2", "approve", &cancel)
            .await
            .unwrap();
        assert_eq!(decided.status, "approved");
        let redeemed = client
            .member_redeem(&token, "TIIEZHU-ABCD-1234", &cancel)
            .await
            .unwrap();
        assert_eq!(redeemed.amount, 20);
        client
            .member_bug_report(&token, "Kirim Kuota", "tombol error", None, &cancel)
            .await
            .unwrap();
        let status = client
            .member_daily_bonus_status(&token, &cancel)
            .await
            .unwrap();
        assert!(status.can_claim);
        assert_eq!(status.today_amount, 15);
        let claim = client
            .member_claim_daily_bonus(&token, &cancel)
            .await
            .unwrap();
        assert_eq!(claim.claimed_amount, 15);
        assert_eq!(claim.streak, 7);
        let revealed = client
            .member_reveal_key(&token, "k1", &cancel)
            .await
            .unwrap();
        assert_eq!(revealed.key_prefix, "abc123");
        let rotated = client
            .member_rotate_key(&token, "k1", &cancel)
            .await
            .unwrap();
        assert_eq!(rotated.prefix, "xyz789");
        assert!(!rotated.key.is_empty());

        // Error: member tidak ditemukan → kode diteruskan untuk klasifikasi.
        let (base2, srv2) = spawn_mock_server(|req, _| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("POST /v1/bot/members/99/session") {
                return (
                    404,
                    vec![],
                    r#"{"error":{"code":"member_not_found","message":"Member tidak ditemukan.","status":404}}"#.into(),
                );
            }
            (
                404,
                vec![],
                r#"{"error":{"code":"not_found","message":"not found","status":404}}"#.into(),
            )
        })
        .await;
        let client2 = TiiezhuApiClient::new(
            Some(base2),
            Some(service_key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let e = client2.issue_member_session(99, &cancel).await.unwrap_err();
        let ce = e.downcast_ref::<TiiezhuClientError>().unwrap();
        assert_eq!(ce.code.as_deref(), Some("member_not_found"));
        assert_eq!(ce.status, 404);

        srv.abort();
        srv2.abort();
    }

    /// v34: AM Generator memakai key layanan bot (Bearer `TIIEZHU_API_KEY`)
    /// ke `POST /v1/am/send` & `/v1/am/verif`, mem-parse kontrak API,
    /// dan `result` upstream yang mengandung token TIDAK PERNAH lolos
    /// sanitasi (sanitasi diuji penuh di tools.rs; di sini diikat ke respons
    /// client agar tidak ada jalur yang menampilkan `result` mentah).
    #[tokio::test]
    async fn am_send_and_am_verif_use_service_key_and_parse_v1261_contract() {
        let service_key = "tz_live_servicekey0123456789abcdef";
        let expected_auth = format!("authorization: bearer {service_key}");
        let (base_url, srv) = spawn_mock_server(move |req, _| {
            let first = req.lines().next().unwrap_or("");
            let lower = req.to_ascii_lowercase();
            assert!(
                lower.contains(&expected_auth),
                "endpoint AM harus pakai key layanan bot: {req}"
            );
            if first.starts_with("POST /v1/am/send") {
                assert!(req.contains("kamu@email.com"), "body send: {req}");
                assert!(
                    req.contains("\"telegram_user_id\":42"),
                    "body send harus bawa telegram_user_id: {req}"
                );
                assert!(
                    req.contains("\"is_owner\":false"),
                    "body send member harus is_owner=false: {req}"
                );
                return (
                    200,
                    vec![],
                    r#"{"status":true,"result":"Magic link terkirim."}"#.into(),
                );
            }
            if first.starts_with("POST /v1/am/verif") {
                assert!(req.contains("kamu@email.com"), "body verif: {req}");
                assert!(req.contains("firebaseapp.com"), "body verif: {req}");
                assert!(
                    req.contains("\"telegram_user_id\":7"),
                    "body verif harus bawa telegram_user_id: {req}"
                );
                assert!(
                    req.contains("\"is_owner\":true"),
                    "body verif owner harus is_owner=true: {req}"
                );
                return (
                    200,
                    vec![],
                    r#"{"status":true,"result":{"email":"kamu@email.com","status":true,"message":"ok","idToken":"SECRET_ID_TOKEN","oobCode":"SECRET_OOB","refreshToken":"SECRET_REFRESH"}}"#.into(),
                );
            }
            (
                404,
                vec![],
                r#"{"error":{"code":"not_found","message":"not found","status":404}}"#.into(),
            )
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some(service_key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        let sent = client
            .am_send("kamu@email.com", 42, false, &cancel)
            .await
            .unwrap();
        assert!(sent.status);
        assert_eq!(sent.result.as_str(), Some("Magic link terkirim."));

        let verified = client
            .am_verif(
                "kamu@email.com",
                "https://alight-creative.firebaseapp.com/__/auth/links?link=https://alightcreative.com/auth_action/?apiKey=x",
                7,
                true,
                &cancel,
            )
            .await
            .unwrap();
        assert!(verified.status);
        // Client meneruskan `result` apa adanya; sanitasi WAJIB terjadi di
        // handler sebelum tampil ke chat — buktikan token tidak lolos sana.
        let clean = crate::tools::sanitize_am_result(&verified.result);
        assert!(!clean.contains("SECRET_ID_TOKEN"), "{clean}");
        assert!(!clean.contains("SECRET_OOB"), "{clean}");
        assert!(!clean.contains("SECRET_REFRESH"), "{clean}");
        assert!(clean.contains("email: kamu@email.com"), "{clean}");

        srv.abort();
    }

    /// v34: error AM diteruskan dengan kode + status utuh (429 rate limit
    /// TIDAK di-retry; 400 upstream-false; 503 upstream belum dikonfigurasi
    /// bukan gangguan transien; 429 am_daily_limit / am_global_limit dan
    /// 403 am_member_required diteruskan dengan kodenya untuk pesan ramah).
    #[tokio::test]
    async fn am_send_forwards_400_429_and_503_codes_without_retry() {
        // Server 429: attempt pertama 429, attempt berikutnya 200 — bila
        // client me-retry, panggilan ini akan sukses; harus tetap Err 429.
        let (base429, srv429) = spawn_mock_server(|req, attempt| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("POST /v1/am/send") && attempt == 0 {
                return (
                    429,
                    vec![("Retry-After".into(), "60".into())],
                    r#"{"error":{"code":"am_rate_limited","message":"Batas 5 kirim per jam tercapai.","status":429}}"#.into(),
                );
            }
            (
                200,
                vec![],
                r#"{"status":true,"result":"ok"}"#.into(),
            )
        })
        .await;
        let client429 = TiiezhuApiClient::new(
            Some(base429),
            Some("tz_live_servicekey0123456789abcdef".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let e = client429
            .am_send("kamu@email.com", 42, false, &cancel)
            .await
            .unwrap_err();
        let ce = e.downcast_ref::<TiiezhuClientError>().unwrap();
        assert_eq!(ce.code.as_deref(), Some("am_rate_limited"));
        assert_eq!(ce.status, 429);
        srv429.abort();

        // Server 400 + 503 keyed by email di body.
        let (base_url, srv) = spawn_mock_server(|req, _| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("POST /v1/am/send") && req.contains("rejected@email.com") {
                return (
                    400,
                    vec![],
                    r#"{"error":{"code":"am_upstream_rejected","message":"Upstream menolak permintaan.","status":400}}"#.into(),
                );
            }
            if first.starts_with("POST /v1/am/send") && req.contains("daily@email.com") {
                return (
                    429,
                    vec![],
                    r#"{"error":{"code":"am_daily_limit","message":"Jatah harian member habis.","status":429}}"#.into(),
                );
            }
            if first.starts_with("POST /v1/am/send") && req.contains("guest@email.com") {
                return (
                    403,
                    vec![],
                    r#"{"error":{"code":"am_member_required","message":"Bukan member.","status":403}}"#.into(),
                );
            }
            if first.starts_with("POST /v1/am/verif") && req.contains("nocfg@email.com") {
                return (
                    503,
                    vec![],
                    r#"{"error":{"code":"am_upstream_not_configured","message":"Upstream AM belum dikonfigurasi.","status":503}}"#.into(),
                );
            }
            if first.starts_with("POST /v1/am/verif") && req.contains("global@email.com") {
                return (
                    429,
                    vec![],
                    r#"{"error":{"code":"am_global_limit","message":"Batas global habis.","status":429}}"#.into(),
                );
            }
            (
                200,
                vec![],
                r#"{"status":true,"result":"ok"}"#.into(),
            )
        })
        .await;
        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some("tz_live_servicekey0123456789abcdef".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let e = client
            .am_send("rejected@email.com", 42, false, &cancel)
            .await
            .unwrap_err();
        let ce = e.downcast_ref::<TiiezhuClientError>().unwrap();
        assert_eq!(ce.code.as_deref(), Some("am_upstream_rejected"));
        assert_eq!(ce.status, 400);

        // Jatah harian member habis → 429 am_daily_limit diteruskan utuh.
        let e = client
            .am_send("daily@email.com", 42, false, &cancel)
            .await
            .unwrap_err();
        let ce = e.downcast_ref::<TiiezhuClientError>().unwrap();
        assert_eq!(ce.code.as_deref(), Some("am_daily_limit"));
        assert_eq!(ce.status, 429);

        // Bukan member → 403 am_member_required diteruskan utuh.
        let e = client
            .am_send("guest@email.com", 42, false, &cancel)
            .await
            .unwrap_err();
        let ce = e.downcast_ref::<TiiezhuClientError>().unwrap();
        assert_eq!(ce.code.as_deref(), Some("am_member_required"));
        assert_eq!(ce.status, 403);

        let e = client
            .am_verif(
                "nocfg@email.com",
                "https://alightcreative.com/auth_action/?x=1",
                42,
                false,
                &cancel,
            )
            .await
            .unwrap_err();
        let ce = e.downcast_ref::<TiiezhuClientError>().unwrap();
        assert_eq!(ce.code.as_deref(), Some("am_upstream_not_configured"));
        assert_eq!(ce.status, 503);
        // 503 non-fallback: should_fallback() harus false.
        assert!(!ce.should_fallback());

        // Batas global habis → 429 am_global_limit diteruskan utuh.
        let e = client
            .am_verif(
                "global@email.com",
                "https://alightcreative.com/auth_action/?x=1",
                43,
                false,
                &cancel,
            )
            .await
            .unwrap_err();
        let ce = e.downcast_ref::<TiiezhuClientError>().unwrap();
        assert_eq!(ce.code.as_deref(), Some("am_global_limit"));
        assert_eq!(ce.status, 429);

        srv.abort();
    }

    #[tokio::test]
    async fn client_retries_transient_503_and_redacts_key_and_url_on_errors() {
        let key = "tz_live_secretkey998877665544332211";
        let (base_url, srv) = spawn_mock_server(|req, attempt| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/usage/me") {
                if attempt == 0 {
                    return (
                        503,
                        vec![],
                        r#"{"error":{"code":"busy","message":"sementara sibuk","status":503}}"#.into(),
                    );
                }
                return (
                    200,
                    vec![],
                    r#"{"key":{"name":"bot","masked_key":"tz_live_secretke...","revoked":false},"quota":{"date_wib":"2026-11-30","daily_limit":30,"requests_today":1,"remaining_today":29,"reset_at_wib":"2026-12-01T00:00:00+07:00","burst_limit_per_minute":10,"burst_used_last_minute":1},"total_requests":1}"#.into(),
                );
            }
            if first.starts_with("GET /v1/stalk/tiktok") {
                return (
                    429,
                    vec![("Retry-After".into(), "45".into())],
                    r#"{"error":{"code":"burst_rate_limit_exceeded","message":"key tz_live_secretkey998877665544332211 di http://127.0.0.1:8080 penuh","status":429}}"#.into(),
                );
            }
            if first.starts_with("GET /v1/stalk/instagram") {
                return (
                    302,
                    vec![("Location".into(), "https://evil.example.com/steal".into())],
                    String::new(),
                );
            }
            (
                401,
                vec![],
                r#"{"error":{"code":"key_revoked","message":"key revoked","status":401}}"#.into(),
            )
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url.clone()),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        // 503 pada attempt 0 -> retry sukses pada attempt 1.
        let usage = client.usage_me(&cancel).await.unwrap();
        assert_eq!(usage.quota.remaining_today, 29);

        // 429 tidak bocor key/URL dan tidak fallback.
        let err_429 = client.stalk_tiktok_api("demo", &cancel).await.unwrap_err();
        let msg_429 = err_429.to_string();
        assert!(msg_429.contains("45 detik"), "{msg_429}");
        assert!(!msg_429.contains(key), "{msg_429}");
        assert!(!msg_429.contains(&base_url), "{msg_429}");
        assert!(!can_fallback_after_api_err(&err_429));

        // 302 redirect ditolak (Bearer token tidak ikut redirect).
        let err_302 = client
            .stalk_instagram_api("demo", &cancel)
            .await
            .unwrap_err();
        assert!(err_302.to_string().contains("302"), "{err_302}");

        // 401 key_revoked tidak bocor key dan tidak fallback.
        let err_401 = client
            .stalk_discord_api("123456789012345678", &cancel)
            .await
            .unwrap_err();
        assert!(err_401.to_string().contains("dicabut"), "{err_401}");
        assert!(!err_401.to_string().contains(key));
        assert!(!can_fallback_after_api_err(&err_401));

        // Debug struct tidak membocorkan URL maupun key.
        let dbg = format!("{client:?}");
        assert!(!dbg.contains(&base_url));
        assert!(!dbg.contains(key));

        srv.abort();
    }

    #[test]
    fn parses_ytdlp_search_playlist_github_discord_and_terabox() {
        let search_out =
            r#"{"id":"dQw4w9WgXcQ","title":"Sample Song","channel":"Artist","duration":213}"#;
        let results = parse_ytdlp_search_jsonl(search_out, 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].duration, "3:33");
        assert_eq!(
            results[0].url,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );

        let pl_out = r#"{"playlist_title":"Mix 1","playlist_uploader":"DJ","id":"abc","title":"Track 1","channel":"Ch","duration":65}"#;
        let pl = parse_ytdlp_playlist_jsonl(pl_out).unwrap();
        assert_eq!(pl.title, "Mix 1");
        assert_eq!(pl.tracks.len(), 1);
        assert_eq!(pl.tracks[0].duration.as_deref(), Some("1:05"));

        let gh = serde_json::json!({
            "login": "torvalds",
            "id": 1024025,
            "name": "Linus Torvalds",
            "followers": 200000,
            "following": 0,
            "public_repos": 7,
            "avatar_url": "https://avatars.githubusercontent.com/u/1024025",
            "html_url": "https://github.com/torvalds"
        });
        let prof = parse_github_profile(&gh).unwrap();
        assert_eq!(prof.display_name, "Linus Torvalds");
        assert!(prof
            .fields
            .iter()
            .any(|(k, v)| k == "Followers" && v == "200.000"));

        assert_eq!(
            validate_discord_input("<@!123456789012345678>").unwrap(),
            "123456789012345678"
        );
        assert_eq!(
            validate_discord_input("https://discord.com/users/123456789012345678").unwrap(),
            "123456789012345678"
        );
        assert!(validate_discord_input("username_biasa").is_err());

        let (tb_url, surl) = validate_terabox_url("https://1024terabox.com/s/1AbCdEf123").unwrap();
        assert!(tb_url.contains("1024terabox.com"));
        assert_eq!(surl, "AbCdEf123");
    }

    #[tokio::test]
    async fn client_calls_all_v17_endpoints_with_exact_handler_contracts() {
        let key = "tz_test_v17fullcontract0123456789ab";
        let expected_auth = format!("authorization: bearer {key}");
        let (base_url, srv) = spawn_mock_server(move |req, _| {
            let lower = req.to_ascii_lowercase();
            let first = req.lines().next().unwrap_or("");
            assert!(
                lower.contains(&expected_auth),
                "Header Authorization Bearer wajib terkirim: {req}"
            );
            if first.starts_with("GET /v1/facebook?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"facebook","id":"10153231379946729","title":"FB Public Video","uploader":"Facebook","duration_seconds":74,"view_count":5000,"thumbnail_url":"https://scontent.fbcdn.net/t.jpg","webpage_url":"https://www.facebook.com/watch/?v=10153231379946729","best_video_url":"https://video.fbcdn.net/v.mp4","formats_count":1,"formats":[{"format_id":"hd","ext":"mp4","resolution":"720p","height":720,"fps":30.0,"filesize_bytes":2048000,"vcodec":"avc1","acodec":"mp4a","url":"https://video.fbcdn.net/v.mp4"}],"source":"yt-dlp"}"#.into(),
                )
            } else if first.starts_with("GET /v1/download/x-video?") {
                // v44: `/v1/download/x-video` = alias `/v1/twitter`
                // (resolver yang sama) — mock mengembalikan bentuk yang sama.
                (
                    200,
                    vec![],
                    r#"{"platform":"twitter","tweet_id":"1845442658397049011","author_username":"SpaceX","author_name":"SpaceX","text":"Starship launch","tweet_url":"https://x.com/SpaceX/status/1845442658397049011","likes":12000,"retweets":3400,"views":500000,"videos":[{"id":"v1","url":"https://video.twimg.com/ext/1080.mp4","thumbnail_url":"https://pbs.twimg.com/thumb.jpg","duration_seconds":42,"width":1920,"height":1080,"variants":[{"url":"https://video.twimg.com/ext/1080.mp4","content_type":"video/mp4","bitrate":2176000}]}],"photos":[],"source":"api.fxtwitter.com"}"#.into(),
                )
            } else if first.starts_with("GET /v1/twitter?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"twitter","tweet_id":"1845442658397049011","author_username":"SpaceX","author_name":"SpaceX","text":"Starship launch","tweet_url":"https://x.com/SpaceX/status/1845442658397049011","likes":12000,"retweets":3400,"views":500000,"videos":[{"id":"v1","url":"https://video.twimg.com/ext/1080.mp4","thumbnail_url":"https://pbs.twimg.com/thumb.jpg","duration_seconds":42,"width":1920,"height":1080,"variants":[{"url":"https://video.twimg.com/ext/1080.mp4","content_type":"video/mp4","bitrate":2176000}]}],"photos":[],"source":"api.fxtwitter.com"}"#.into(),
                )
            } else if first.starts_with("GET /v1/soundcloud?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"soundcloud","id":"293","title":"Flickermood","artist":"Forss","duration_seconds":214,"play_count":90000,"like_count":1200,"thumbnail_url":"https://i1.sndcdn.com/art.jpg","track_url":"https://soundcloud.com/forss/flickermood","stream_url":"https://cf-media.sndcdn.com/track.mp3","streams":[{"format_id":"http_mp3_128","ext":"mp3","abr_kbps":128,"protocol":"http","url":"https://cf-media.sndcdn.com/track.mp3"}],"source":"yt-dlp"}"#.into(),
                )
            } else if first.starts_with("GET /v1/gdrive?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"gdrive","file_id":"0B6wwyazyzml-OGQ3VUo0Z2thdmc","filename":"sample.jpg","mime_type":"image/jpeg","size_bytes":102400,"size_human":"100 KB","direct_download_url":"https://drive.usercontent.google.com/download?id=0B6wwyazyzml-OGQ3VUo0Z2thdmc&export=download&confirm=t","view_url":"https://drive.google.com/file/d/0B6wwyazyzml-OGQ3VUo0Z2thdmc/view","is_google_workspace_doc":false,"source":"drive.usercontent.google.com"}"#.into(),
                )
            } else if first.starts_with("GET /v1/stalk/youtube?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"youtube","channel_id":"UC_x5XG1OV2P6uZZ5FSM9Ttw","handle":"@GoogleDevelopers","title":"Google for Developers","description":"Official channel","subscriber_count_text":"2.69M subscribers","video_count_text":"6.1K videos","avatar_url":"https://yt3.googleusercontent.com/av.jpg","channel_url":"https://www.youtube.com/@GoogleDevelopers","recent_videos":[{"video_id":"WN5O4vWCa54","title":"Keynote","url":"https://www.youtube.com/watch?v=WN5O4vWCa54","published_at":"2026-11-01","thumbnail_url":null,"views":15000}],"source":"youtube_public_html+rss"}"#.into(),
                )
            } else if first.starts_with("GET /v1/stalk/spotify?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"spotify","profile_type":"artist","id":"0OdUWJ0sBjDrqHygGUXeCF","display_name":"Band of Horses","description":"Indie rock","monthly_listeners_text":"3.5M monthly listeners","avatar_url":"https://i.scdn.co/image/abc","profile_url":"https://open.spotify.com/artist/0OdUWJ0sBjDrqHygGUXeCF","top_tracks":[{"title":"The Funeral","duration_seconds":322,"track_url":"https://open.spotify.com/track/5lRzWDEe7UuedU2QPsFg0K"}],"note":"Profil publik Spotify","source":"spotify_embed"}"#.into(),
                )
            } else if first.starts_with("GET /v1/stalk/telegram?username=") {
                (
                    200,
                    vec![],
                    r#"{"platform":"telegram","username":"telegram","display_name":"Telegram News","entity_type":"channel","bio":"Official channel","stats_text":"9 023 906 subscribers","verified":true,"avatar_url":"https://cdn4.telesco.pe/file/av.jpg","profile_url":"https://t.me/telegram","channel_preview_url":"https://t.me/s/telegram","note":"Mode preview publik t.me","source":"t.me_public_preview"}"#.into(),
                )
            } else if first.starts_with("GET /v1/stalk/telegram/phone?phone=") {
                (
                    200,
                    vec![],
                    r#"{"platform":"telegram","lookup_mode":"phone","entity_type":"user","user_id":777000,"chat_id":null,"username":"telegram","display_name":"Telegram","first_name":"Telegram","last_name":null,"phone":"+6281234567890","bio":"Official","verified":true,"premium":false,"bot":false,"scam":false,"fake":false,"deleted":false,"status":"recently","common_chats_count":0,"access_hash_cached":true,"profile_url":"https://t.me/telegram","note":"MTProto lookup","source":"telegram_mtproto"}"#.into(),
                )
            } else if first.starts_with("GET /v1/stalk/telegram/id?id=") {
                (
                    200,
                    vec![],
                    r#"{"platform":"telegram","lookup_mode":"id","entity_type":"user","user_id":777000,"chat_id":null,"username":"telegram","display_name":"Telegram","first_name":"Telegram","last_name":null,"phone":null,"bio":"Official Telegram account","verified":true,"premium":false,"bot":false,"scam":false,"fake":false,"deleted":false,"status":"online","common_chats_count":1,"access_hash_cached":true,"profile_url":"https://t.me/telegram","note":"MTProto lookup","source":"telegram_mtproto"}"#.into(),
                )
            } else if first.starts_with("GET /v1/stalk/github?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"github","username":"torvalds","display_name":"Linus Torvalds","bio":"Linux creator","company":"Linux Foundation","location":"Portland, OR","blog":null,"followers":220000,"following":0,"public_repos":7,"public_gists":0,"avatar_url":"https://avatars.githubusercontent.com/u/1024025","profile_url":"https://github.com/torvalds","created_at":"2011-09-03","source":"api.github.com"}"#.into(),
                )
            } else if first.starts_with("GET /v1/terabox?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"terabox","shorturl":"1AbCdEfGhIjK","share_id":"123","uk":"456","title":"DemoVideo.mp4","filename":"DemoVideo.mp4","size_bytes":15728640,"size_human":"15.0 MB","thumbnail_url":"https://data.1024terabox.com/t.jpg","direct_download_url":"https://d.1024terabox.com/file/demo.mp4","files_count":1,"files":[{"fs_id":"999","filename":"DemoVideo.mp4","size_bytes":15728640,"size_human":"15.0 MB","is_dir":false,"md5":null,"thumbnail_url":null,"direct_download_url":"https://d.1024terabox.com/file/demo.mp4"}],"share_url":"https://1024terabox.com/s/1AbCdEfGhIjK","note":"OK","source":"terabox_shorturlinfo"}"#.into(),
                )
            } else {
                (
                    404,
                    vec![],
                    r#"{"error":{"code":"not_found","message":"not found","status":404}}"#.into(),
                )
            }
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        let fb = client
            .resolve_facebook(
                "https://www.facebook.com/watch/?v=10153231379946729",
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(fb.title, "FB Public Video");
        assert_eq!(
            fb.best_video_url.as_deref(),
            Some("https://video.fbcdn.net/v.mp4")
        );

        let tw = client
            .resolve_twitter("https://x.com/SpaceX/status/1845442658397049011", &cancel)
            .await
            .unwrap();
        assert_eq!(tw.author_username, "SpaceX");
        assert_eq!(tw.videos.len(), 1);

        let sc = client
            .resolve_soundcloud("https://soundcloud.com/forss/flickermood", &cancel)
            .await
            .unwrap();
        assert_eq!(sc.title, "Flickermood");
        assert_eq!(sc.artist.as_deref(), Some("Forss"));

        let gd = client
            .resolve_gdrive(
                "https://drive.google.com/file/d/0B6wwyazyzml-OGQ3VUo0Z2thdmc/view",
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(gd.filename, "sample.jpg");
        assert_eq!(gd.size_bytes, Some(102400));

        let yt = client
            .stalk_social(SocialPlatform::YouTube, "@GoogleDevelopers", &cancel)
            .await
            .unwrap();
        assert_eq!(yt.display_name, "Google for Developers");
        assert_eq!(yt.media_items.len(), 1);
        assert!(yt.media_items[0].downloadable);

        let sp = client
            .stalk_social(SocialPlatform::Spotify, "0OdUWJ0sBjDrqHygGUXeCF", &cancel)
            .await
            .unwrap();
        assert_eq!(sp.display_name, "Band of Horses");
        assert_eq!(sp.media_items.len(), 1);

        let tg_u = client
            .stalk_social(SocialPlatform::Telegram, "@telegram", &cancel)
            .await
            .unwrap();
        assert_eq!(tg_u.display_name, "Telegram News");

        let tg_p = client
            .stalk_social(SocialPlatform::Telegram, "+6281234567890", &cancel)
            .await
            .unwrap();
        assert_eq!(tg_p.display_name, "Telegram");
        assert_eq!(tg_p.id.as_deref(), Some("777000"));

        let tg_i = client
            .stalk_social(SocialPlatform::Telegram, "777000", &cancel)
            .await
            .unwrap();
        assert_eq!(tg_i.id.as_deref(), Some("777000"));

        let gh = client
            .stalk_social(SocialPlatform::GitHub, "torvalds", &cancel)
            .await
            .unwrap();
        assert_eq!(gh.display_name, "Linus Torvalds");
        assert!(gh
            .fields
            .iter()
            .any(|(k, v)| k == "Followers" && v == "220.000"));

        let tb = client
            .fetch_terabox_info("https://1024terabox.com/s/1AbCdEfGhIjK", &cancel)
            .await
            .unwrap();
        assert_eq!(tb.files.len(), 1);
        assert_eq!(tb.files[0].filename, "DemoVideo.mp4");
        assert_eq!(
            tb.files[0].dlink.as_deref(),
            Some("https://d.1024terabox.com/file/demo.mp4")
        );

        srv.abort();
    }

    /// v44: `/v1/download/x-video` dipakai dulu untuk video X; bila gagal
    /// transien (502) jatuh ke `/v1/twitter` lama. `/v1/download/capcut`
    /// dipakai dulu untuk template CapCut; bila gagal transien jatuh ke
    /// `/v1/capcut` lama (bentuk lama: tanpa `preview_only`/`template_id`).
    #[tokio::test]
    async fn v44_x_video_and_capcut_fall_back_to_legacy_api_paths() {
        let key = "tz_test_v44fallback0123456789abcdef";
        let (base_url, srv) = spawn_mock_server(|req, _| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/download/x-video?") {
                (
                    502,
                    vec![],
                    r#"{"error":{"code":"upstream_error","message":"X tidak merespons.","status":502}}"#.into(),
                )
            } else if first.starts_with("GET /v1/twitter?") {
                (
                    200,
                    vec![],
                    r#"{"platform":"twitter","tweet_id":"1845442658397049011","author_username":"SpaceX","author_name":"SpaceX","text":"Starship launch","tweet_url":"https://x.com/SpaceX/status/1845442658397049011","likes":12000,"retweets":3400,"views":500000,"videos":[{"id":"v1","url":"https://video.twimg.com/ext/1080.mp4","thumbnail_url":"https://pbs.twimg.com/thumb.jpg","duration_seconds":42,"width":1920,"height":1080,"variants":[{"url":"https://video.twimg.com/ext/1080.mp4","content_type":"video/mp4","bitrate":2176000}]}],"photos":[],"source":"api.fxtwitter.com"}"#.into(),
                )
            } else if first.starts_with("GET /v1/download/capcut") {
                (
                    502,
                    vec![],
                    r#"{"error":{"code":"upstream_error","message":"CapCut tidak merespons.","status":502}}"#.into(),
                )
            } else if first.starts_with("GET /v1/capcut") {
                (
                    200,
                    vec![],
                    r#"{"platform":"capcut","title":"Template Lama","source_url":"https://www.capcut.com/t/abc","resolved_url":"https://www.capcut.com/t/abc","video_url":"https://cdn.capcut.com/v.mp4","thumbnail_url":null,"duration_seconds":12,"source":"capcut_html"}"#.into(),
                )
            } else {
                (
                    404,
                    vec![],
                    r#"{"error":{"code":"not_found","message":"not found","status":404}}"#.into(),
                )
            }
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        let tw = client
            .resolve_twitter("https://x.com/SpaceX/status/1845442658397049011", &cancel)
            .await
            .unwrap();
        assert_eq!(tw.author_username, "SpaceX");
        assert_eq!(tw.videos.len(), 1);

        let cc = client
            .resolve_capcut("https://93.184.216.34/t/abc", &cancel)
            .await
            .unwrap();
        assert_eq!(cc.title, "Template Lama");
        // Bentuk lama: tanpa penanda preview.
        assert!(!cc.preview_only);
        assert!(cc.template_id.is_empty());

        srv.abort();
    }

    #[test]
    fn is_tiktok_video_url_matches_api_validator() {
        assert!(is_tiktok_video_url(
            "https://www.tiktok.com/@kreator/video/7106594312292453675"
        ));
        // m.tiktok.com/v/... bukan path /video/ → tidak valid (sama
        // seperti validator API).
        assert!(!is_tiktok_video_url(
            "https://m.tiktok.com/v/7106594312292453675.html"
        ));
        assert!(is_tiktok_video_url("https://vt.tiktok.com/ZSYabc123/"));
        assert!(is_tiktok_video_url("https://vm.tiktok.com/ZSYabc123/"));
        assert!(!is_tiktok_video_url("https://www.tiktok.com/@kreator"));
        assert!(!is_tiktok_video_url(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
        assert!(!is_tiktok_video_url(
            "https://www.tiktok.com.evil.example.com/@x/video/1"
        ));
        assert!(!is_tiktok_video_url(
            "ftp://www.tiktok.com/@x/video/7106594312292453675"
        ));
        assert!(!is_tiktok_video_url("bukan url"));
    }

    #[tokio::test]
    async fn client_forwards_deterministic_503_and_falls_back_when_api_down_or_403() {
        let key = "tz_test_v17fallbackkey0123456789ab";
        let (base_url, srv) = spawn_mock_server(|req, _| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/terabox?") {
                (
                    503,
                    vec![],
                    r#"{"error":{"code":"terabox_cookie_required","message":"TERABOX_COOKIE belum diisi operator server.","status":503}}"#.into(),
                )
            } else if first.starts_with("GET /v1/stalk/telegram/phone?phone=") {
                (
                    503,
                    vec![],
                    r#"{"error":{"code":"telegram_mtproto_not_configured","message":"Sesi Telegram MTProto belum dikonfigurasi di server.","status":503}}"#.into(),
                )
            } else if first.starts_with("GET /v1/gdrive?") {
                (
                    403,
                    vec![],
                    r#"{"error":{"code":"insufficient_scope","message":"Scope media diperlukan.","status":403}}"#.into(),
                )
            } else {
                (
                    503,
                    vec![],
                    r#"{"error":{"code":"upstream_error","message":"server down","status":503}}"#.into(),
                )
            }
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        // Terabox 503 terabox_cookie_required MUST NOT retry or fallback silently — forward clear message!
        let tb_err = client
            .fetch_terabox_info("https://1024terabox.com/s/1AbCdEfGhIjK", &cancel)
            .await
            .unwrap_err();
        assert!(
            tb_err.to_string().contains("TERABOX_COOKIE"),
            "Pesan 503 Terabox harus diteruskan dengan jelas: {tb_err}"
        );
        assert!(!can_fallback_after_api_err(&tb_err));

        // Telegram MTProto 503 MUST forward clear message!
        let tg_err = client
            .stalk_social(SocialPlatform::Telegram, "+6281234567890", &cancel)
            .await
            .unwrap_err();
        assert!(
            tg_err.to_string().contains("MTProto"),
            "Pesan 503 MTProto harus diteruskan: {tg_err}"
        );

        // Bulk Telegram targets MUST be rejected before hitting network!
        assert!(parse_telegram_lookup_input("user1, user2").is_err());
        assert!(parse_telegram_lookup_input("+6281234567890 +6281234567891").is_err());
        assert!(parse_telegram_lookup_input("user1\nuser2").is_err());

        // GDrive 403 scope kurang -> falls back cleanly to local direct link builder!
        let gd_fb = client
            .resolve_gdrive(
                "https://drive.google.com/file/d/0B6wwyazyzml-OGQ3VUo0Z2thdmc/view",
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(gd_fb.file_id, "0B6wwyazyzml-OGQ3VUo0Z2thdmc");
        assert!(gd_fb
            .direct_download_url
            .contains("drive.usercontent.google.com"));

        // API completely down (unreachable port) -> QR and GDrive still work via local fallback!
        let dead_client = TiiezhuApiClient::new(
            Some("http://127.0.0.1:9".into()),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let qr = dead_client
            .generate_qr("https://tiiezhu.my.id", &cancel)
            .await
            .unwrap();
        assert_eq!(qr.source, "lokal");
        let gd_dead = dead_client
            .resolve_gdrive(
                "https://docs.google.com/document/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit",
                &cancel,
            )
            .await
            .unwrap();
        assert!(gd_dead.is_google_workspace_doc);
        assert!(gd_dead.direct_download_url.contains("export?format=pdf"));

        // Spotify album URL accepted by detect_playlist_source
        let (_, src) =
            detect_playlist_source("https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy")
                .unwrap();
        assert_eq!(src, PlaylistSource::Spotify);

        srv.abort();
    }

    #[test]
    fn html_unescape_decodes_numeric_decimal_hex_and_nbsp_entities() {
        let raw = "Instagram (&#064;instagram) &#x2022; Bio&#039;s&nbsp;&#x1f50e;&#x2728;";
        let decoded = html_unescape(raw);
        assert_eq!(decoded, "Instagram (@instagram) • Bio's 🔎✨");
    }

    #[tokio::test]
    async fn client_supports_v110_v112_v113_endpoints_and_honest_errors() {
        let key = "tz_test_v18syncmockkey0123456789abcd";
        let (base_url, srv) = spawn_mock_server(move |req, _| {
            let first = req.lines().next().unwrap_or("");
            let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
            if first.starts_with("GET /v1/public-info") {
                return (
                    200,
                    vec![],
                    r#"{"service":"tiiezhu-api","version":"1.14.0","owner_telegram_username":"tiiezhu","bot_username":"freetools_app","public_daily_limit":25,"public_max_keys_per_ip_day":25,"public_max_active_keys_per_ip":25,"public_max_daily_limit":25,"member_daily_limit":50,"member_max_keys_per_day":50,"member_max_active_keys":50,"default_scope":"all","monthly_limit":null,"quota_reset_at_wib":"2026-12-02T00:00:00+07:00"}"#.into(),
                );
            }
            assert!(
                req.contains(&format!("authorization: Bearer {key}"))
                    || req.contains(&format!("Authorization: Bearer {key}")),
                "Missing Bearer auth: {req}"
            );
            if first.starts_with("POST /v1/members/register/confirm") {
                if body.contains("\"GOOD1234\"") {
                    (
                        200,
                        vec![],
                        r#"{"member":{"id":7,"telegram_user_id":12345,"username":"alice","first_name":"Alice","status":"active","created_at_wib":"2026-12-01T10:00:00+07:00","last_seen_wib":"2026-12-01T10:00:00+07:00"},"login_token":"tzml_0123456789abcdef0123456789abcdef0123456789abcdef","login_url":"https://tiiezhu.my.id/member?login=tzml_0123456789abcdef0123456789abcdef0123456789abcdef"}"#.into(),
                    )
                } else if body.contains("\"BLOCKED1\"") {
                    (
                        403,
                        vec![],
                        r#"{"error":{"code":"member_blocked","message":"Akun anggota Anda diblokir oleh owner.","status":403}}"#.into(),
                    )
                } else if body.contains("\"RETRY999\"") {
                    (
                        429,
                        vec![("Retry-After".into(), "120".into())],
                        r#"{"error":{"code":"register_attempts_exceeded","message":"Terlalu banyak percobaan kode pendaftaran salah.","status":429}}"#.into(),
                    )
                } else {
                    (
                        400,
                        vec![],
                        r#"{"error":{"code":"invalid_register_code","message":"Kode pendaftaran BAD00001 tidak valid atau kedaluwarsa.","status":400}}"#.into(),
                    )
                }
            } else if first.starts_with("POST /v1/bypass") {
                if body.contains("93.184.216.34/ok") {
                    (
                        200,
                        vec![],
                        r#"{"destination_url":"https://example.org/final","method":"redirect","warnings":["Tautan tujuan mengarah ke file eksekutabel."]}"#.into(),
                    )
                } else if body.contains("93.184.216.34/123/test") {
                    (
                        422,
                        vec![],
                        r#"{"error":{"code":"captcha_detected","message":"Linkvertise dilindungi Cloudflare Turnstile/CAPTCHA dan tidak dapat dibypass tanpa CAPTCHA.","status":422}}"#.into(),
                    )
                } else if body.contains("93.184.216.34/article") {
                    (
                        422,
                        vec![],
                        r#"{"error":{"code":"login_required","message":"Halaman memerlukan login atau langganan.","status":422}}"#.into(),
                    )
                } else {
                    (
                        422,
                        vec![],
                        r#"{"error":{"code":"unsupported","message":"Pola shortener tidak dikenali.","status":422}}"#.into(),
                    )
                }
            } else if first.starts_with("POST /v1/apple-music") {
                (
                    200,
                    vec![],
                    r#"{"platform":"apple_music","track_id":"1440857786","title":"Better Together","artist":"Jack Johnson","album":"In Between Dreams","genre":"Rock","release_date":"2005-02-01","duration_ms":207679,"cover_url":"https://is1-ssl.mzstatic.com/image/600x600bb.jpg","preview_audio_url":"https://audio-ssl.itunes.apple.com/p.m4a","track_url":"https://music.apple.com/us/album/in-between-dreams/1440857781?i=1440857786","search_query":"Jack Johnson - Better Together official audio","youtube_match_url":null,"source":"itunes.apple.com"}"#.into(),
                )
            } else if first.starts_with("POST /v1/ampreset/search") {
                (
                    200,
                    vec![],
                    r#"{"query":"jedag jedug","total_catalog":120,"matches_count":1,"items":[{"id":"am1","title":"JJ Smooth 5MB","author":"Rafzn","preset_url":"https://alight.link/abc","xml_url":"https://drive.google.com/file/d/xyz/view","video_url":"https://cdn.example/demo.mp4","thumbnail_url":null,"source_url":"https://amfinder.web.id/p/am1","source":"amfinder.web.id"}],"sources_used":["amfinder.web.id","github_sakanaadesuka"],"sources_failed":[]}"#.into(),
                )
            } else {
                (
                    404,
                    vec![],
                    r#"{"error":{"code":"not_found","message":"not found","status":404}}"#.into(),
                )
            }
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        // 1. GET /v1/public-info
        let pub_info = client.public_info(&cancel).await.unwrap();
        assert_eq!(pub_info.version, "1.14.0");
        assert_eq!(pub_info.member_daily_limit, Some(50));
        assert_eq!(pub_info.bot_username.as_deref(), Some("freetools_app"));

        // 2. POST /v1/members/register/confirm
        let reg = client
            .confirm_member_register("GOOD1234", 12345, Some("@alice"), Some("Alice"), &cancel)
            .await
            .unwrap();
        assert_eq!(reg.member.telegram_user_id, 12345);
        assert!(reg
            .login_url
            .contains("https://tiiezhu.my.id/member?login="));
        // Debug impl must NEVER print raw login_token / login_url
        let dbg = format!("{reg:?}");
        assert!(!dbg.contains("tzml_"), "Debug leaked login_token: {dbg}");

        let blk_err = client
            .confirm_member_register("BLOCKED1", 12345, None, None, &cancel)
            .await
            .unwrap_err();
        assert!(blk_err.to_string().contains("diblokir"), "{blk_err}");
        assert!(!can_fallback_after_api_err(&blk_err));

        let bad_err = client
            .confirm_member_register("BAD00001", 12345, None, None, &cancel)
            .await
            .unwrap_err();
        assert!(
            !bad_err.to_string().contains("BAD00001"),
            "Raw code leaked: {bad_err}"
        );

        let retry_err = client
            .confirm_member_register("RETRY999", 12345, None, None, &cancel)
            .await
            .unwrap_err();
        assert!(
            retry_err.to_string().contains("Terlalu banyak percobaan"),
            "{retry_err}"
        );

        // 3. POST /v1/bypass (URL IP literal — lihat catatan di atas).
        let bp = client
            .bypass_link("https://93.184.216.34/ok", &cancel)
            .await
            .unwrap();
        assert_eq!(bp.destination_url, "https://example.org/final");
        assert_eq!(bp.method, "redirect");
        assert_eq!(bp.warnings.len(), 1);

        let cap_err = client
            .bypass_link("https://93.184.216.34/123/test", &cancel)
            .await
            .unwrap_err();
        let cap_msg = cap_err.to_string();
        assert!(
            cap_msg.contains("CAPTCHA"),
            "captcha_detected must be forwarded honestly: {cap_msg}"
        );
        assert!(!can_fallback_after_api_err(&cap_err));

        let login_err = client
            .bypass_link("https://93.184.216.34/article", &cancel)
            .await
            .unwrap_err();
        assert!(
            login_err.to_string().contains("login") || login_err.to_string().contains("Login"),
            "{login_err}"
        );

        // 4. POST /v1/apple-music
        let am = client
            .resolve_apple_music(
                "https://93.184.216.34/us/album/in-between-dreams/1440857781?i=1440857786",
                false,
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(am.title, "Better Together");
        assert_eq!(am.artist, "Jack Johnson");
        assert_eq!(am.track_id, "1440857786");

        // 5. POST /v1/ampreset/search
        let search = client
            .search_ampresets("jedag jedug", Some(25), &cancel)
            .await
            .unwrap();
        assert_eq!(search.total_catalog, 120);
        assert_eq!(search.items.len(), 1);
        assert_eq!(search.items[0].title, "JJ Smooth 5MB");
        assert_eq!(search.items[0].author, "Rafzn");

        srv.abort();
    }

    #[test]
    fn v20_parses_utilityhub_and_tikwm_tiktok_and_fallback_policy() {
        // 1. UtilityHub public TikTok JSON
        let uh_ok = serde_json::json!({
            "success": true,
            "sourceEngine": "Engine 2: TikTok Official Hydration DOM",
            "data": {
                "id": "107955",
                "uniqueId": "tiktok",
                "nickname": "TikTok",
                "rawAvatarUrl": "https://p16-common-sign.tiktokcdn-us.com/avatar.jpeg",
                "signature": "Your next discovery is waiting on TikTok.",
                "verified": true,
                "privateAccount": false,
                "region": "EN",
                "joinedDate": "28 Februari 2015",
                "tiktokUrl": "https://www.tiktok.com/@tiktok",
                "stats": {
                    "followerCount": 97300000,
                    "followingCount": 2,
                    "heartCount": 470800000,
                    "videoCount": 1521
                }
            }
        });
        let prof = parse_utilityhub_tiktok_json(&uh_ok, "tiktok").unwrap();
        assert_eq!(prof.platform_label, "TikTok");
        assert_eq!(prof.display_name, "TikTok");
        assert_eq!(prof.username.as_deref(), Some("tiktok"));
        assert_eq!(prof.id.as_deref(), Some("107955"));
        assert!(!prof.is_private);
        assert!(prof
            .fields
            .iter()
            .any(|(k, v)| k == "Followers" && v == "97.300.000"));
        assert!(prof
            .avatar_hd_url
            .as_deref()
            .is_some_and(|u| u.starts_with("https://p16-common-sign.tiktokcdn-us.com/")));

        // 2. UtilityHub private account
        let uh_priv = serde_json::json!({
            "success": true,
            "data": {
                "uniqueId": "rahasia",
                "nickname": "Akun Privat",
                "privateAccount": true,
                "stats": { "followerCount": 12, "followingCount": 5, "heartCount": 0, "videoCount": 0 }
            }
        });
        let ppriv = parse_utilityhub_tiktok_json(&uh_priv, "rahasia").unwrap();
        assert!(ppriv.is_private);
        assert!(ppriv
            .fields
            .iter()
            .any(|(k, v)| k == "Status Akun" && v.contains("Privat")));

        // 3. UtilityHub not-found
        let uh_miss = serde_json::json!({
            "success": false,
            "message": "Username TikTok @tidakada tidak ditemukan."
        });
        let miss_err = parse_utilityhub_tiktok_json(&uh_miss, "tidakada").unwrap_err();
        assert!(miss_err.to_string().contains("tidak ditemukan"));

        // 4. tikwm valid JSON
        let tw_ok = serde_json::json!({
            "code": 0,
            "msg": "success",
            "data": {
                "user": {
                    "id": "9988",
                    "uniqueId": "creator_id",
                    "nickname": "Creator ID",
                    "signature": "Halo semua",
                    "verified": false,
                    "privateAccount": false,
                    "avatarLarger": "https://cdn.example.com/av.jpg"
                },
                "stats": {
                    "followerCount": 54321,
                    "followingCount": 100,
                    "heartCount": 123456,
                    "videoCount": 42
                }
            }
        });
        let tw_prof = parse_tikwm_user_info_json(&tw_ok, "creator_id").unwrap();
        assert_eq!(tw_prof.display_name, "Creator ID");
        assert!(tw_prof
            .fields
            .iter()
            .any(|(k, v)| k == "Followers" && v == "54.321"));

        // 5. Fallback policy for stalker API errors
        let err_404_res: anyhow::Error = TiiezhuClientError {
            status: 404,
            code: Some("resource_not_found".into()),
            message: "dibatasi anti-bot".into(),
        }
        .into();
        assert!(can_fallback_stalk_api_err(&err_404_res));

        let err_400: anyhow::Error = TiiezhuClientError {
            status: 400,
            code: Some("invalid_input".into()),
            message: "username tidak valid".into(),
        }
        .into();
        assert!(!can_fallback_stalk_api_err(&err_400));

        let err_429: anyhow::Error = TiiezhuClientError {
            status: 429,
            code: Some("rate_limited".into()),
            message: "kuota habis".into(),
        }
        .into();
        assert!(!can_fallback_stalk_api_err(&err_429));
    }

    #[tokio::test]
    async fn v20_instagram_cache_and_429_cooldown_prevent_hammering() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits_c = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let resp = if first.contains("/rate429/") {
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        let html = r#"<html><head><meta property="og:title" content="Test User (&#064;testuser) &#x2022; Instagram"><meta property="og:description" content="10K Followers, 5 Following, 20 Posts - See Instagram photos"><meta name="description" content="10K Followers, 5 Following, 20 Posts - Test User (&#064;testuser) on Instagram: &quot;Bio publik&quot;"></head></html>"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                            html.len()
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client =
            TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into()).unwrap();
        let cancel = CancellationToken::new();

        // First call hits mock IG once and caches result
        let base_ok = format!("http://{addr}/testuser/");
        let p1 = client
            .fetch_instagram_public_profile_from_url("testuser", &base_ok, &cancel)
            .await
            .unwrap();
        assert_eq!(p1.display_name, "Test User");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second call within TTL must hit cache without hitting server
        let p2 = client
            .fetch_instagram_public_profile_from_url("testuser", &base_ok, &cancel)
            .await
            .unwrap();
        assert_eq!(p2.display_name, "Test User");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "Cache IG harus mencegah request berulang"
        );

        // 429 triggers honest message AND sets cooldown so next call does NOT hammer server
        let base_429 = format!("http://{addr}/rate429/");
        let err1 = client
            .fetch_instagram_public_profile_from_url("rate429", &base_429, &cancel)
            .await
            .unwrap_err();
        assert!(
            err1.to_string().contains("429")
                && err1.to_string().to_ascii_lowercase().contains("coba lagi"),
            "Pesan 429 harus jujur: {err1}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        let err2 = client
            .fetch_instagram_public_profile_from_url("rate429", &base_429, &cancel)
            .await
            .unwrap_err();
        assert!(
            err2.to_string().contains("429")
                && err2.to_string().to_ascii_lowercase().contains("coba lagi"),
            "Pesan cooldown 429 harus jujur: {err2}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "Cooldown 429 harus mencegah hammer ke Instagram"
        );

        srv.abort();
    }

    #[test]
    fn parse_scraperapi_user_info_variants_and_errors() {
        // Bentuk datar standar
        let flat = serde_json::json!({
            "id": 25025320u64,
            "username": "instagram",
            "full_name": "Instagram",
            "biography": "Discover what's new on Instagram",
            "profile_pic_url_hd": "https://cdn.example/ig_hd.jpg",
            "follower_count": 684000000u64,
            "following_count": 181u64,
            "media_count": 8663u64,
            "is_private": false,
            "is_verified": true,
            "category_name": "Brand",
            "external_url": "https://about.instagram.com"
        });
        let p = parse_scraperapi_user_info_json(&flat, "instagram").unwrap();
        assert_eq!(p.platform_label, "Instagram");
        assert_eq!(p.display_name, "Instagram");
        assert_eq!(p.username.as_deref(), Some("instagram"));
        assert_eq!(p.id.as_deref(), Some("25025320"));
        assert_eq!(p.bio.as_deref(), Some("Discover what's new on Instagram"));
        assert_eq!(
            p.avatar_hd_url.as_deref(),
            Some("https://cdn.example/ig_hd.jpg")
        );
        assert!(!p.is_private);
        assert!(p
            .fields
            .iter()
            .any(|(k, v)| k == "Terverifikasi" && v.contains("Ya")));
        assert!(p
            .fields
            .iter()
            .any(|(k, v)| k == "Followers" && v == "684.000.000"));
        assert!(p
            .fields
            .iter()
            .any(|(k, v)| k == "Postingan" && v == "8.663"));

        // Bentuk bersarang data.user (GraphQL)
        let gql = serde_json::json!({
            "data": {
                "user": {
                    "id": "999",
                    "username": "natgeo",
                    "full_name": "National Geographic",
                    "edge_followed_by": { "count": 280000000 },
                    "edge_follow": { "count": 150 },
                    "edge_owner_to_timeline_media": { "count": 30000 },
                    "is_private": true
                }
            }
        });
        let p2 = parse_scraperapi_user_info_json(&gql, "natgeo").unwrap();
        assert_eq!(p2.display_name, "National Geographic");
        assert!(p2.is_private);
        assert!(p2
            .fields
            .iter()
            .any(|(k, v)| k == "Followers" && v == "280.000.000"));

        // Bentuk bersarang user.userInfo
        let nested = serde_json::json!({
            "user": {
                "userInfo": {
                    "username": "nasa",
                    "full_name": "NASA",
                    "followers": 97000000
                }
            }
        });
        let p3 = parse_scraperapi_user_info_json(&nested, "nasa").unwrap();
        assert_eq!(p3.display_name, "NASA");
        assert!(p3
            .fields
            .iter()
            .any(|(k, v)| k == "Followers" && v == "97.000.000"));

        // Error kuota & bentuk kosong
        let quota = serde_json::json!({"error": "plan_limit_reached"});
        assert!(parse_scraperapi_user_info_json(&quota, "ig")
            .unwrap_err()
            .to_string()
            .contains("Kuota"));
        for bad in [
            serde_json::json!({}),
            serde_json::json!(null),
            serde_json::json!({"ok": true}),
        ] {
            assert!(parse_scraperapi_user_info_json(&bad, "ig").is_err());
        }
    }

    #[test]
    fn parse_scraperapi_stories_nested_tray_and_versions() {
        let nested = serde_json::json!({
            "user": {
                "stories": {
                    "tray": [{
                        "items": [
                            {
                                "pk": 111222u64,
                                "media_type": 2,
                                "video_versions": [{"url": "https://cdn.example/s1.mp4"}],
                                "taken_at": 1700000100
                            },
                            {
                                "id": "img-2",
                                "media_type": 1,
                                "image_versions2": {"candidates": [{"url": "https://cdn.example/s2.jpg"}]},
                                "taken_at": 1700000200
                            }
                        ]
                    }]
                }
            }
        });
        let stories = parse_scraperapi_stories_json(&nested).unwrap();
        assert_eq!(stories.len(), 2);
        assert_eq!(stories[0].id.as_deref(), Some("111222"));
        assert_eq!(stories[0].media_type, "video");
        assert_eq!(stories[0].media_url, "https://cdn.example/s1.mp4");
        assert_eq!(stories[1].id.as_deref(), Some("img-2"));
        assert_eq!(stories[1].media_type, "photo");
        assert_eq!(stories[1].media_url, "https://cdn.example/s2.jpg");
    }

    #[test]
    fn parse_scraperapi_stories_v24_object_containers() {
        // stories berupa objek berisi items + videoUrl / image / mediaType / product_type
        let stories_obj = serde_json::json!({
            "stories": {
                "items": [
                    {
                        "id": "st-1",
                        "mediaType": "video",
                        "videoUrl": "https://cdn.example/v1.mp4",
                        "product_type": "story",
                        "taken_at_timestamp": 1700000300
                    },
                    {
                        "id": "st-2",
                        "image": "https://cdn.example/i2.jpg",
                        "product_type": "story",
                        "createdUtc": 1700000400
                    }
                ]
            }
        });
        let stories = parse_scraperapi_stories_json(&stories_obj).unwrap();
        assert_eq!(stories.len(), 2);
        assert_eq!(stories[0].media_type, "video");
        assert_eq!(stories[0].media_url, "https://cdn.example/v1.mp4");
        assert_eq!(stories[0].taken_at, Some(1700000300));
        assert_eq!(stories[1].media_type, "photo");
        assert_eq!(stories[1].media_url, "https://cdn.example/i2.jpg");
        assert_eq!(stories[1].taken_at, Some(1700000400));

        // data berupa objek berisi tray berupa objek tunggal dengan items
        let data_tray_obj = serde_json::json!({
            "data": {
                "tray": {
                    "id": "tray-1",
                    "items": [
                        {
                            "pk": "p-1",
                            "thumbnail_src": "https://cdn.example/thumb_src.jpg",
                            "is_video": false
                        }
                    ]
                }
            }
        });
        let stories = parse_scraperapi_stories_json(&data_tray_obj).unwrap();
        assert_eq!(stories.len(), 1);
        assert_eq!(stories[0].id.as_deref(), Some("p-1"));
        assert_eq!(stories[0].media_type, "photo");
        assert_eq!(stories[0].media_url, "https://cdn.example/thumb_src.jpg");

        // tray di tingkat atas sebagai objek tunggal + data.user.stories
        let top_tray = serde_json::json!({
            "tray": {
                "items": [{"url": "https://cdn.example/top_tray.jpg"}]
            }
        });
        let stories = parse_scraperapi_stories_json(&top_tray).unwrap();
        assert_eq!(stories.len(), 1);
        assert_eq!(stories[0].media_url, "https://cdn.example/top_tray.jpg");

        let data_user_stories = serde_json::json!({
            "data": {
                "user": {
                    "stories": [{"display_url": "https://cdn.example/user_story.jpg"}]
                }
            }
        });
        let stories = parse_scraperapi_stories_json(&data_user_stories).unwrap();
        assert_eq!(stories.len(), 1);
        assert_eq!(stories[0].media_url, "https://cdn.example/user_story.jpg");
    }

    #[test]
    fn parse_scraperapi_stories_v24_graphql_edges() {
        // Bentuk GraphQL lengkap: data.user.feed_reels_tray.edge_reels_tray_to_reel.edges[].node.items[]
        let gql = serde_json::json!({
            "data": {
                "user": {
                    "feed_reels_tray": {
                        "edge_reels_tray_to_reel": {
                            "edges": [
                                {
                                    "node": {
                                        "id": "reel-1",
                                        "items": [
                                            {
                                                "id": "gql-1",
                                                "is_video": true,
                                                "video_versions": [{"url": "https://cdn.example/gql1.mp4"}],
                                                "taken_at_timestamp": 1700000500
                                            }
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        let stories = parse_scraperapi_stories_json(&gql).unwrap();
        assert_eq!(stories.len(), 1);
        assert_eq!(stories[0].id.as_deref(), Some("gql-1"));
        assert_eq!(stories[0].media_type, "video");
        assert_eq!(stories[0].media_url, "https://cdn.example/gql1.mp4");
        assert_eq!(stories[0].taken_at, Some(1700000500));

        // Varian edges[].node langsung berisi media (tanpa sub-array items)
        let gql_direct = serde_json::json!({
            "data": {
                "edges": [
                    {
                        "node": {
                            "id": "node-1",
                            "is_video": false,
                            "display_url": "https://cdn.example/node_direct.jpg"
                        }
                    }
                ]
            }
        });
        let stories = parse_scraperapi_stories_json(&gql_direct).unwrap();
        assert_eq!(stories.len(), 1);
        assert_eq!(stories[0].id.as_deref(), Some("node-1"));
        assert_eq!(stories[0].media_type, "photo");
        assert_eq!(stories[0].media_url, "https://cdn.example/node_direct.jpg");
    }

    #[test]
    fn parse_scraperapi_stories_v24_array_of_trays_flattens_items() {
        // Array berisi beberapa tray, masing-masing punya items (+ cover tray yang tidak boleh jadi story)
        let trays = serde_json::json!([
            {
                "id": "tray-a",
                "thumbnail_url": "https://cdn.example/cover_ignored.jpg",
                "items": [
                    {"id": "a1", "image": "https://cdn.example/a1.jpg"},
                    {"id": "a2", "videoUrl": "https://cdn.example/a2.mp4"}
                ]
            },
            {
                "id": "tray-empty",
                "items": []
            },
            {
                "id": "tray-b",
                "items": [
                    {"id": "b1", "display_url": "https://cdn.example/b1.jpg"}
                ]
            }
        ]);
        let stories = parse_scraperapi_stories_json(&trays).unwrap();
        assert_eq!(stories.len(), 3);
        assert_eq!(stories[0].media_url, "https://cdn.example/a1.jpg");
        assert_eq!(stories[1].media_url, "https://cdn.example/a2.mp4");
        assert_eq!(stories[1].media_type, "video");
        assert_eq!(stories[2].media_url, "https://cdn.example/b1.jpg");
    }

    #[test]
    fn parse_scraperapi_stories_v24_display_resources_and_iso_taken_at() {
        let resp = serde_json::json!({
            "feed": [
                {
                    "id": "res-1",
                    "display_resources": [
                        {"src": "https://cdn.example/small.jpg", "config_width": 640},
                        {"src": "https://cdn.example/large.jpg", "config_width": 1080},
                        {"src": "https://cdn.example/medium.jpg", "config_width": 750}
                    ],
                    "created_at": "2023-11-14T22:13:20Z"
                },
                {
                    "id": "res-2",
                    "display_resources": [
                        {"src": "https://cdn.example/first.jpg"},
                        {"src": "https://cdn.example/last.jpg"}
                    ],
                    "createdUtc": "2023-11-15T05:13:20+07:00"
                },
                {
                    "id": "res-3",
                    "image": "https://cdn.example/bad_date.jpg",
                    "created_at": "not-a-valid-date"
                }
            ]
        });
        let stories = parse_scraperapi_stories_json(&resp).unwrap();
        assert_eq!(stories.len(), 3);
        assert_eq!(stories[0].media_url, "https://cdn.example/large.jpg");
        assert_eq!(stories[0].taken_at, Some(1_700_000_000));
        assert_eq!(stories[1].media_url, "https://cdn.example/last.jpg");
        assert_eq!(stories[1].taken_at, Some(1_700_000_000));
        assert_eq!(stories[2].media_url, "https://cdn.example/bad_date.jpg");
        assert_eq!(stories[2].taken_at, None);
    }

    #[test]
    fn parse_scraperapi_stories_v24_empty_and_highlights_only() {
        for empty in [
            serde_json::json!({}),
            serde_json::json!({"data": null}),
            serde_json::json!({"stories": null}),
            serde_json::json!({"stories": []}),
            serde_json::json!({"data": []}),
            serde_json::json!({"success": true, "data": []}),
            serde_json::json!({"stories": {}}),
            serde_json::json!({"status": "ok", "username": "instagram"}),
            serde_json::json!({"data": {"tray": []}}),
            serde_json::json!({"data": {"user": {"username": "ig", "reel": null}}}),
            serde_json::json!([{"id": "tray-1", "items": []}]),
        ] {
            let stories = parse_scraperapi_stories_json(&empty).unwrap_or_else(|e| {
                panic!("Seharusnya Ok(kosong) untuk {empty}, malah error: {e}")
            });
            assert!(stories.is_empty(), "Harus kosong untuk {empty}");
        }

        // Highlights BUKAN story aktif -> kembalikan Ok(vec![])
        let highlights_only = serde_json::json!({
            "highlights": [
                {
                    "id": "hl-1",
                    "items": [{"id": "h1", "image": "https://cdn.example/hl.jpg"}]
                }
            ]
        });
        assert!(parse_scraperapi_stories_json(&highlights_only)
            .unwrap()
            .is_empty());

        let nested_highlights = serde_json::json!({
            "data": {
                "highlights": [{"url": "https://cdn.example/hl2.jpg"}]
            }
        });
        assert!(parse_scraperapi_stories_json(&nested_highlights)
            .unwrap()
            .is_empty());

        // Jika ada highlights DAN story aktif -> hanya story aktif yang dikembalikan
        let mixed = serde_json::json!({
            "highlights": [{"url": "https://cdn.example/hl_ignored.jpg"}],
            "stories": [{"id": "live-1", "image": "https://cdn.example/live.jpg"}]
        });
        let stories = parse_scraperapi_stories_json(&mixed).unwrap();
        assert_eq!(stories.len(), 1);
        assert_eq!(stories[0].id.as_deref(), Some("live-1"));
        assert_eq!(stories[0].media_url, "https://cdn.example/live.jpg");
    }

    #[test]
    fn parse_scraperapi_stories_v24_api_errors_and_sanitization() {
        let err_obj = serde_json::json!({
            "error": {
                "code": "not_found",
                "message": "User tidak ditemukan https://cdn.example/leak.jpg Bearer secretToken99999"
            }
        });
        let err = parse_scraperapi_stories_json(&err_obj).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("User tidak ditemukan"), "{msg}");
        assert!(!msg.contains("https://cdn.example/leak.jpg"), "{msg}");
        assert!(!msg.contains("secretToken99999"), "{msg}");

        let err_obj_quota = serde_json::json!({
            "error": {"code": "plan_limit_reached", "message": "Monthly limit reached"}
        });
        let err = parse_scraperapi_stories_json(&err_obj_quota).unwrap_err();
        assert!(err.to_string().contains("Kuota"), "{err}");

        let err_success_false = serde_json::json!({
            "success": false,
            "message": "Akun bersifat privat"
        });
        let err = parse_scraperapi_stories_json(&err_success_false).unwrap_err();
        assert!(err.to_string().contains("Akun bersifat privat"), "{err}");

        let err_msg_only = serde_json::json!({
            "message": "Layanan sementara sibuk"
        });
        let err = parse_scraperapi_stories_json(&err_msg_only).unwrap_err();
        assert!(err.to_string().contains("Layanan sementara sibuk"), "{err}");

        let err_str = serde_json::json!({"error": "user_is_private"});
        let err = parse_scraperapi_stories_json(&err_str).unwrap_err();
        assert!(err.to_string().contains("user_is_private"), "{err}");

        // error: null tidak boleh menggagalkan stories yang valid
        let null_err = serde_json::json!({
            "error": null,
            "stories": [{"id": "ok-1", "image": "https://cdn.example/ok.jpg"}]
        });
        let stories = parse_scraperapi_stories_json(&null_err).unwrap();
        assert_eq!(stories.len(), 1);
    }

    #[test]
    fn parse_scraperapi_stories_v24_unknown_shape_reports_keys_only() {
        let weird = serde_json::json!({
            "data": {
                "tray": [{"mystery_link": "https://secret.cdn.example/private.mp4"}],
                "items": []
            },
            "user": {
                "token": "Bearer superSecretKey123456"
            }
        });
        let err = parse_scraperapi_stories_json(&weird).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("tidak dikenali"), "{msg}");
        assert!(msg.contains("data"), "{msg}");
        assert!(msg.contains("user"), "{msg}");
        assert!(msg.contains("tray"), "{msg}");
        assert!(msg.contains("items"), "{msg}");
        assert!(!msg.contains("secret.cdn.example"), "{msg}");
        assert!(!msg.contains("private.mp4"), "{msg}");
        assert!(!msg.contains("superSecretKey123456"), "{msg}");
        assert!(msg.chars().count() <= 210, "Terlalu panjang: {msg}");

        // Kedalaman melampaui batas tidak boleh panic & tetap melaporkan kunci tingkat atas
        let mut deep = serde_json::json!([{"url": "https://cdn.example/too_deep.jpg"}]);
        for _ in 0..15 {
            deep = serde_json::json!({"nest": deep});
        }
        let deep_err = parse_scraperapi_stories_json(&deep).unwrap_err();
        assert!(deep_err.to_string().contains("nest"), "{deep_err}");
    }

    #[tokio::test]
    async fn fetch_instagram_profile_scraperapi_http_cache_and_errors() {
        let _guard = SCRAPERAPI_TEST_LOCK.lock().await;
        let today = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() / 86_400)
            .unwrap_or(0);
        *IG_STORIES_DAILY_CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (today, 0);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let (base, srv) = spawn_mock_server(move |req, _idx| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            if req.contains("/401") {
                return (
                    401,
                    vec![("Content-Type".into(), "application/json".into())],
                    r#"{"error":"Unauthorized"}"#.into(),
                );
            }
            if req.contains("/429") {
                return (
                    429,
                    vec![("Content-Type".into(), "application/json".into())],
                    r#"{"error":"plan_limit_reached"}"#.into(),
                );
            }
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                r#"{"data":{"user":{"id":"42","username":"demo_ig","full_name":"Demo IG","follower_count":1234,"following_count":56,"media_count":78,"is_verified":true}}}"#.into(),
            )
        })
        .await;

        let cancel = CancellationToken::new();

        // Tanpa key -> error jelas tanpa request
        let client_no_key =
            TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into()).unwrap();
        let err_nokey = client_no_key
            .fetch_instagram_profile_scraperapi_from_url("demo_ig", &format!("{base}/ok"), &cancel)
            .await
            .unwrap_err();
        assert!(err_nokey.to_string().contains("belum dikonfigurasi"));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Dengan key -> 200 di-parse & di-cache (panggilan ke-2 tidak hit server)
        let secret = "sa_test_secret_token_987654321";
        let client = TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into())
            .unwrap()
            .with_scraperapi_to_key(Some(secret.into()));
        let p1 = client
            .fetch_instagram_profile_scraperapi_from_url("demo_ig", &format!("{base}/ok"), &cancel)
            .await
            .unwrap();
        assert_eq!(p1.display_name, "Demo IG");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let p2 = client
            .fetch_instagram_profile_scraperapi_from_url("demo_ig", &format!("{base}/ok"), &cancel)
            .await
            .unwrap();
        assert_eq!(p2.display_name, "Demo IG");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "Cache 6 jam harus mencegah call ulang"
        );

        // 401 -> pesan key tidak valid & secret tidak bocor
        let err_401 = client
            .fetch_instagram_profile_scraperapi_from_url(
                "badkey_u",
                &format!("{base}/401"),
                &cancel,
            )
            .await
            .unwrap_err();
        let m401 = err_401.to_string();
        assert!(m401.contains("401/403"), "{m401}");
        assert!(!m401.contains(secret), "{m401}");
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // 429 -> pesan kuota jujur & tanpa retry otomatis
        let err_429 = client
            .fetch_instagram_profile_scraperapi_from_url("quota_u", &format!("{base}/429"), &cancel)
            .await
            .unwrap_err();
        assert!(err_429.to_string().contains("402/429"));
        assert_eq!(hits.load(Ordering::SeqCst), 3, "429 tidak boleh di-retry");

        srv.abort();
    }

    #[test]
    fn scrub_redacts_scraperapi_to_key() {
        let secret = "scr_live_supersecret_9988776655";
        let client = TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into())
            .unwrap()
            .with_scraperapi_to_key(Some(secret.into()));
        let cleaned = client.scrub(&format!("upstream gagal dengan token {secret}"));
        assert!(
            !cleaned.contains(secret),
            "SCRAPERAPI_TO_KEY tidak boleh bocor lewat scrub(): {cleaned}"
        );
        assert!(cleaned.contains("[REDACTED]"), "{cleaned}");
    }

    #[tokio::test]
    async fn telegram_phone_lookup_enforces_3s_bot_side_rate_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits_c = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"platform":"telegram","lookup_mode":"phone","entity_type":"user","user_id":777000,"chat_id":null,"username":"telegram","display_name":"Telegram","first_name":"Telegram","last_name":null,"phone":"+6281234567890","bio":null,"verified":true,"premium":false,"bot":false,"scam":false,"fake":false,"deleted":false,"status":"recently","common_chats_count":0,"access_hash_cached":true,"profile_url":"https://t.me/telegram","note":"MTProto","source":"telegram_mtproto"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = TiiezhuApiClient::new(
            Some(format!("http://{addr}")),
            Some("tz_test_ratelimit0123456789abcdef".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        // Panggilan pertama boleh lewat ke API
        let first = client
            .stalk_social(SocialPlatform::Telegram, "+6281234567890", &cancel)
            .await;
        assert!(first.is_ok(), "panggilan pertama harus berhasil: {first:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Panggilan kedua <3 detik dengan nomor berbeda HARUS ditolak di sisi bot tanpa hit server
        let second = client
            .stalk_social(SocialPlatform::Telegram, "+6281234567891", &cancel)
            .await;
        assert!(
            second.is_err(),
            "panggilan phone lookup kedua <3 dtk harus diblokir rate limit bot"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "panggilan kedua tidak boleh menyentuh server upstream"
        );
        let msg = second.unwrap_err().to_string().to_ascii_lowercase();
        assert!(
            msg.contains("3 detik") || msg.contains("batas") || msg.contains("tunggu"),
            "pesan rate limit harus jelas: {msg}"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn v60_client_timeout_returns_typed_504() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let client = TiiezhuApiClient::new(
            Some(format!("http://{addr}")),
            Some("test-key".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let err = client
            .api_get_json_opts("/v1/slow", &[], true, Duration::from_millis(80), 1, &cancel)
            .await
            .unwrap_err();
        let ce = err
            .downcast_ref::<TiiezhuClientError>()
            .expect("client timeout harus berupa TiiezhuClientError");
        assert_eq!(ce.status, 504);
        assert_eq!(ce.code.as_deref(), Some("client_timeout"));
        assert!(ce.should_fallback());
        srv.abort();
    }

    #[tokio::test]
    async fn v65_owner_bot_only_403_errors_follow_api_v13313_contract() {
        let (base_url, srv) = spawn_mock_server(|req, _n| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("POST /v1/bypass") {
                (
                    403,
                    vec![],
                    r#"{"error":{"code":"bypass_key_forbidden","message":"Endpoint bypass hanya untuk API key Owner atau bot; key member, demo, dan publik/anonim tidak diizinkan.","status":403}}"#.into(),
                )
            } else {
                (
                    403,
                    vec![],
                    r#"{"error":{"code":"member_deactivated","message":"API key ini dinonaktifkan sementara karena akun anggota berstatus nonaktif.","status":403}}"#.into(),
                )
            }
        })
        .await;

        let client = TiiezhuApiClient::new(
            Some(base_url),
            Some("tz_test_member_key_dummy".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        // 1. POST /v1/bypass -> 403 bypass_key_forbidden: non-fallback, pesan jujur Owner/bot (bukan salah scope).
        let bp_err = client
            .bypass_link("https://93.184.216.34/short", &cancel)
            .await
            .unwrap_err();
        let bp_ce = bp_err
            .downcast_ref::<TiiezhuClientError>()
            .expect("bypass 403 harus TiiezhuClientError");
        assert_eq!(bp_ce.status, 403);
        assert_eq!(bp_ce.code.as_deref(), Some("bypass_key_forbidden"));
        assert!(!bp_ce.should_fallback());
        assert!(
            bp_ce.message.contains("Owner") && !bp_ce.message.contains("scope"),
            "pesan bypass 403 tidak boleh menyalahkan scope: {}",
            bp_ce.message
        );
        assert!(
            bp_ce.message.starts_with("🔒"),
            "pesan bypass 403 harus diawali ikon kunci agar start_bypass menampilkannya rapi: {}",
            bp_ce.message
        );

        // 2. 403 member_deactivated / member_blacklisted -> non-fallback, pesan anggota terjaga.
        let deact_err = client
            .api_get_json_opts("/v1/usage/me", &[], true, API_REQUEST_TIMEOUT, 1, &cancel)
            .await
            .unwrap_err();
        let deact_ce = deact_err
            .downcast_ref::<TiiezhuClientError>()
            .expect("member_deactivated 403 harus TiiezhuClientError");
        assert_eq!(deact_ce.status, 403);
        assert_eq!(deact_ce.code.as_deref(), Some("member_deactivated"));
        assert!(!deact_ce.should_fallback());
        assert!(
            deact_ce.message.contains("nonaktif"),
            "pesan member_deactivated harus terjaga: {}",
            deact_ce.message
        );
        srv.abort();
    }

    #[test]
    fn v65_fallback_tiktok_errors_omit_provider_name() {
        let err_missing_code = parse_tikwm_user_info_json(&serde_json::json!({"code": -1}), "user")
            .unwrap_err()
            .to_string();
        assert!(
            !err_missing_code.to_ascii_lowercase().contains("tikwm"),
            "error fallback tidak boleh menyebut penyedia pihak ketiga: {err_missing_code}"
        );
        let err_no_data = parse_tikwm_user_info_json(&serde_json::json!({"code": 0}), "user")
            .unwrap_err()
            .to_string();
        assert!(
            !err_no_data.to_ascii_lowercase().contains("tikwm"),
            "error fallback tidak boleh menyebut penyedia pihak ketiga: {err_no_data}"
        );
        let err_no_user =
            parse_tikwm_user_info_json(&serde_json::json!({"code": 0, "data": {}}), "user")
                .unwrap_err()
                .to_string();
        assert!(
            !err_no_user.to_ascii_lowercase().contains("tikwm"),
            "error fallback tidak boleh menyebut penyedia pihak ketiga: {err_no_user}"
        );
    }
}
