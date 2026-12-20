//! Klien endpoint Tiiezhu API v1.4 + fallback lokal keyless (SSRF-guarded)
//! agar seluruh fitur tetap bekerja meskipun server Tiiezhu API belum di-upgrade
//! ke v1.4, tidak dikonfigurasi, atau sedang gangguan (5xx / 404 not_found).

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use reqwest::header::{CONTENT_TYPE, USER_AGENT};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

use crate::canvas;
use crate::omniget::{self, CancellationToken, OmnigetError};
use crate::tiiezhu::{
    self, can_fallback_after_api_err, format_id_number, html_unescape, read_bytes_limited,
    GamePlatform, PlaylistInfo, PlaylistSource, PlaylistTrack, PublicProfile, SsDevice,
    TiiezhuApiClient, BROWSER_USER_AGENT, MAX_JSON_BODY_BYTES,
};

const STICKERLY_UA: &str = "androidapp.stickerly/3.17.0 (G011A; U; Android 28; en-US; us;)";
pub const POOF_REMOVE_URL: &str = "https://api.poof.bg/v1/remove";
pub const BGNINJA_REMOVE_URL: &str = "https://bgninja.com/api/remove";
pub const UTILITYHUB_EXTRACT_URL: &str = "https://utility-seven-chi.vercel.app/api/extract";
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AmPresetUrlKind {
    DirectShare,
    UtilityHubAlight,
}

pub(crate) fn classify_ampreset_url(parsed: &Url) -> Option<AmPresetUrlKind> {
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "alight.link"
        || host.ends_with(".alight.link")
        || host == "alightcreative.com"
        || host.ends_with(".alightcreative.com")
        || host == "alightmotion.com"
        || host.ends_with(".alightmotion.com")
    {
        return Some(AmPresetUrlKind::DirectShare);
    }
    if host == "tiktok.com" || host.ends_with(".tiktok.com") {
        return Some(AmPresetUrlKind::UtilityHubAlight);
    }
    if (host == "whatsapp.com" || host == "www.whatsapp.com")
        && parsed.path().starts_with("/channel/")
    {
        return Some(AmPresetUrlKind::UtilityHubAlight);
    }
    None
}

pub(crate) fn is_http_url(raw: &str) -> bool {
    let t = raw.trim();
    t.len() <= 2048
        && !t.chars().any(|c| c.is_whitespace() || c.is_control())
        && (t.starts_with("https://") || t.starts_with("http://"))
}

pub(crate) fn parse_utilityhub_ampreset_json(
    v: &Value,
    original_url: &str,
) -> Result<AmPresetResult> {
    if v.get("success").and_then(Value::as_bool) == Some(false) || v.get("error").is_some() {
        let msg = v
            .get("error")
            .or_else(|| v.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("UtilityHub gagal memindai tautan preset Alight Motion.");
        bail!("{}", msg.chars().take(240).collect::<String>());
    }
    let Some(data) = v.get("data").and_then(Value::as_object) else {
        bail!("Respons UtilityHub tidak memuat data preset Alight Motion.");
    };

    let title = data
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Preset Alight Motion")
        .chars()
        .take(180)
        .collect::<String>();

    let author = data
        .get("author")
        .or_else(|| data.get("authorName"))
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty());

    let caption = data
        .get("scrapedCaption")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let thumbnail_url = data
        .get("thumbnail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| is_http_url(u))
        .map(str::to_string);

    let mut seen = std::collections::HashSet::new();
    let mut first_preset_url: Option<String> = None;
    let mut projects = Vec::new();

    if let Some(arr) = data.get("presets").and_then(Value::as_array) {
        for item in arr {
            if projects.len() >= 10 {
                break;
            }
            let raw_url = item
                .get("resolvedUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| is_http_url(u))
                .or_else(|| {
                    item.get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|u| is_http_url(u))
                });
            let Some(preset_url) = raw_url else {
                continue;
            };
            if !seen.insert(preset_url.to_string()) {
                continue;
            }
            if first_preset_url.is_none() {
                first_preset_url = Some(preset_url.to_string());
            }
            let service = item
                .get("service")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let src = item
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let entry = match (service, src) {
                (Some(sv), Some(sr)) => format!("[{sv} • {sr}] {preset_url}"),
                (Some(sv), None) => format!("[{sv}] {preset_url}"),
                (None, Some(sr)) => format!("[{sr}] {preset_url}"),
                (None, None) => preset_url.to_string(),
            };
            projects.push(entry);
        }
    }

    let mut desc_parts = Vec::new();
    if let Some(a) = author {
        desc_parts.push(format!("Kreator: @{a}"));
    }
    if let Some(cap) = caption {
        let short_cap: String = cap.chars().take(280).collect();
        desc_parts.push(format!("Caption: {short_cap}"));
    }
    if projects.is_empty() {
        desc_parts.push(
            "Belum ditemukan tautan preset AM (alight.link / XML) di caption/komentar/bio tautan ini."
                .to_string(),
        );
    }

    Ok(AmPresetResult {
        title,
        description: (!desc_parts.is_empty()).then(|| desc_parts.join("\n")),
        canonical_url: first_preset_url.unwrap_or_else(|| original_url.to_string()),
        thumbnail_url,
        am_version: None,
        projects,
        source: "utilityhub-alight".to_string(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveBgSource {
    Poof,
    BgNinja,
}

#[derive(Debug, Clone)]
pub struct RemoveBgOutcome {
    pub png: Vec<u8>,
    pub source: RemoveBgSource,
    /// Alasan kegagalan Poof ketika dialihkan ke cadangan BGNinja (`None` jika langsung Poof
    /// atau langsung BGNinja karena `POOF_API_KEY` kosong).
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoofFailureKind {
    HttpStatus(u16),
    Network,
    InvalidResponse,
}

/// Matriks fallback `/removebg`: fallback ke BGNinja HANYA untuk 402, 429, 5xx, atau
/// gangguan jaringan/timeout. TIDAK untuk 400 (gambar rusak) atau 401/403 (key salah).
pub fn should_fallback_after_poof(kind: PoofFailureKind) -> bool {
    match kind {
        PoofFailureKind::HttpStatus(402 | 429) => true,
        PoofFailureKind::HttpStatus(s) if (500..=599).contains(&s) => true,
        PoofFailureKind::Network => true,
        PoofFailureKind::HttpStatus(_) | PoofFailureKind::InvalidResponse => false,
    }
}

fn sanitize_image_ext(ext: &str) -> (&'static str, &'static str) {
    match ext.trim().to_ascii_lowercase().as_str() {
        "png" => ("png", "image/png"),
        "webp" => ("webp", "image/webp"),
        "gif" => ("gif", "image/gif"),
        "heic" => ("heic", "image/heic"),
        "jpeg" => ("jpeg", "image/jpeg"),
        _ => ("jpg", "image/jpeg"),
    }
}

/// Bangun body multipart untuk `POST https://api.poof.bg/v1/remove` (`file` + `format=png`).
pub fn build_poof_multipart_body(image_bytes: &[u8], ext: &str, boundary: &str) -> Vec<u8> {
    let (safe_ext, mime) = sanitize_image_ext(ext);
    let mut body = Vec::with_capacity(image_bytes.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"format\"\r\n\r\npng\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"photo.{safe_ext}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(image_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Bangun body multipart untuk `POST https://bgninja.com/api/remove` (`file` + `src=freetools`).
pub fn build_bgninja_multipart_body(image_bytes: &[u8], ext: &str, boundary: &str) -> Vec<u8> {
    let (safe_ext, mime) = sanitize_image_ext(ext);
    let mut body = Vec::with_capacity(image_bytes.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"src\"\r\n\r\nfreetools\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"photo.{safe_ext}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(image_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn compact_provider_reason(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let safe = crate::errsafe::sanitize(&trimmed);
    if safe.chars().count() > 90 {
        format!("{}…", safe.chars().take(90).collect::<String>())
    } else {
        safe
    }
}

fn parse_poof_error_reason(status: u16, body: &[u8]) -> String {
    if matches!(status, 401 | 403) {
        return "POOF_API_KEY tidak valid".into();
    }
    let detail = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            let msg = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| v.get("message").and_then(Value::as_str))
                .or_else(|| v.get("error").and_then(Value::as_str))
                .or_else(|| v.get("detail").and_then(Value::as_str));
            let code = v
                .pointer("/error/code")
                .and_then(Value::as_str)
                .or_else(|| v.get("code").and_then(Value::as_str));
            match (code, msg) {
                (Some(c), Some(m)) if !m.contains(c) => Some(format!("{c}: {m}")),
                (_, Some(m)) => Some(m.to_string()),
                (Some(c), None) => Some(c.to_string()),
                (None, None) => None,
            }
        })
        .map(|s| compact_provider_reason(&s))
        .filter(|s| !s.is_empty());

    match (status, detail) {
        (402, Some(d)) => format!("kuota/kredit Poof habis (HTTP 402: {d})"),
        (402, None) => "kuota/kredit Poof habis (HTTP 402)".into(),
        (429, Some(d)) => format!("batas kecepatan Poof tercapai (HTTP 429: {d})"),
        (429, None) => "batas kecepatan Poof tercapai (HTTP 429)".into(),
        (400, Some(d)) => format!("gambar tidak valid (HTTP 400: {d})"),
        (400, None) => "gambar tidak valid (HTTP 400)".into(),
        (s, Some(d)) => format!("HTTP {s}: {d}"),
        (s, None) => format!("HTTP {s}"),
    }
}

fn parse_bgninja_error_reason(status: u16, body: &[u8]) -> String {
    let detail = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            if let Some(s) = v.get("error").and_then(Value::as_str) {
                return Some(s.to_string());
            }
            if let Some(d) = v.get("detail") {
                return match d.as_str() {
                    Some(s) => Some(s.to_string()),
                    None => Some(d.to_string()),
                };
            }
            None
        })
        .map(|s| compact_provider_reason(&s))
        .filter(|s| !s.is_empty());

    match (status, detail) {
        (402, _) => "jatah gratis 10/hari per IP habis (reset tengah malam)".into(),
        (413, _) => "file terlalu besar (HTTP 413)".into(),
        (429, _) => "batas 2 permintaan bersamaan per IP tercapai (HTTP 429)".into(),
        (400, Some(d)) => format!("file tidak bisa dibaca ({d})"),
        (400, None) => "file tidak bisa dibaca (HTTP 400)".into(),
        (422, Some(d)) => format!("HTTP 422: {d}"),
        (422, None) => "HTTP 422".into(),
        (s, Some(d)) => format!("HTTP {s}: {d}"),
        (s, None) => format!("HTTP {s}"),
    }
}

// ============================================================================
// Domain & API v1.4 DTOs
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub struct LyricsItem {
    pub track_name: String,
    pub artist_name: String,
    pub album_name: Option<String>,
    pub duration_seconds: Option<u64>,
    #[serde(default)]
    pub instrumental: bool,
    #[serde(default)]
    pub plain_lyrics: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LyricsResult {
    pub items: Vec<LyricsItem>,
    pub source: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SfxItem {
    pub title: String,
    pub audio_url: String,
    #[allow(dead_code)]
    pub page_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SfxResult {
    pub items: Vec<SfxItem>,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct QrResult {
    pub png_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub source: String,
}

#[derive(Debug, Clone, Deserialize)]
struct QrApiResponse {
    width: u32,
    height: u32,
    image_base64: String,
    #[serde(default)]
    source: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScreenshotResult {
    pub url: String,
    pub device: String,
    pub width: u32,
    pub height: u32,
    pub image_url: String,
    pub source: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StickerPackResult {
    pub pack_id: String,
    pub name: String,
    pub author: String,
    pub is_animated: bool,
    pub share_url: String,
    #[allow(dead_code)]
    pub tray_url: Option<String>,
    pub stickers: Vec<String>,
    pub source: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PinterestSearchItem {
    pub image_url: String,
    #[allow(dead_code)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PinterestSearchApiResponse {
    items: Vec<PinterestSearchItem>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AmPresetResult {
    pub title: String,
    pub description: Option<String>,
    pub canonical_url: String,
    pub thumbnail_url: Option<String>,
    pub am_version: Option<String>,
    #[serde(default)]
    pub projects: Vec<String>,
    pub source: String,
}

#[derive(Debug, Clone, Deserialize)]
struct SpotifyPlaylistTrackApi {
    title: String,
    #[serde(default)]
    artist: String,
    duration_seconds: Option<u64>,
    track_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct SpotifyPlaylistApiResponse {
    title: String,
    author: Option<String>,
    #[serde(default)]
    tracks: Vec<SpotifyPlaylistTrackApi>,
}

#[derive(Debug, Clone, Deserialize)]
struct TwitterProfileApiResponse {
    username: String,
    display_name: String,
    bio: Option<String>,
    location: Option<String>,
    created_at: Option<String>,
    #[serde(default)]
    verified: bool,
    followers: Option<u64>,
    following: Option<u64>,
    tweets_count: Option<u64>,
    avatar_url: Option<String>,
    avatar_hd_url: Option<String>,
    banner_url: Option<String>,
    profile_url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct GameProfileApiResponse {
    game_label: String,
    player_id: String,
    zone_id: Option<String>,
    nickname: String,
    display_name: Option<String>,
    verified: Option<bool>,
    created_at: Option<String>,
    followers: Option<u64>,
    bio: Option<String>,
    avatar_url: Option<String>,
    profile_url: Option<String>,
}

// ===========================================================================
// v37: DTO endpoint khusus MLBB & Roblox (kontrak API)
// ===========================================================================
// Skema mengikuti `MlbbProfileResponse` (`src/tools/mlbb.rs:193-245`) dan
// `RobloxProfileResponse` (`src/tools/roblox.rs:230-268`) API apa adanya.
// Semua field opsional memakai `#[serde(default)]` agar parse tidak gagal
// bila provider tidak mengisinya; field yang tidak dipakai bot tetap ada
// (kontrak) dan ditandai `#[allow(dead_code)]` di struct-nya.

/// Satu skin (hanya provider Stalker; `skins: null` = tidak diketahui,
/// bukan "tidak punya skin" — bedakan lewat `source`).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MlbbSkin {
    pub name: String,
    #[serde(default)]
    pub rarity: Option<String>,
    #[serde(default)]
    pub series: Option<String>,
}

/// Estimasi nilai koleksi skin (hanya Stalker).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MlbbSkinsValuation {
    #[serde(default)]
    pub estimated_diamonds: Option<u64>,
    #[serde(default)]
    pub topup_value_idr_min: Option<u64>,
    #[serde(default)]
    pub topup_value_idr_max: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MlbbCollectionQualities {
    #[serde(default)]
    pub common: Option<u64>,
    #[serde(default)]
    pub exceptional: Option<u64>,
    #[serde(default)]
    pub deluxe: Option<u64>,
    #[serde(default)]
    pub exquisite: Option<u64>,
    #[serde(default)]
    pub grand: Option<u64>,
}

/// Level/poin koleksi (hanya Jere) — bukan daftar skin.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MlbbCollection {
    #[serde(default)]
    pub level: Option<u64>,
    #[serde(default)]
    pub points: Option<u64>,
    #[serde(default)]
    pub next_level_points: Option<u64>,
    #[serde(default)]
    pub qualities: Option<MlbbCollectionQualities>,
    #[serde(default)]
    pub maxed_qualities: Option<u64>,
    #[serde(default)]
    pub season: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MlbbKillsBreakdown {
    #[serde(default)]
    pub double: Option<u64>,
    #[serde(default)]
    pub triple: Option<u64>,
    #[serde(default)]
    pub quadra: Option<u64>,
    #[serde(default)]
    pub penta: Option<u64>,
    #[serde(default)]
    pub over_five: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MlbbAvgStats {
    #[serde(default)]
    pub kda: Option<f64>,
    #[serde(default)]
    pub join: Option<f64>,
    #[serde(default)]
    pub money: Option<f64>,
    #[serde(default)]
    pub damage: Option<f64>,
    #[serde(default)]
    pub taken: Option<f64>,
    #[serde(default)]
    pub tower: Option<f64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MlbbHeroStat {
    pub hero: String,
    #[serde(default)]
    pub matches: Option<u64>,
    #[serde(default)]
    pub winrate: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

// ============ v41: temp mail DTOs (kontrak API no. 132-134) ============

/// Respons `POST /v1/tempmail/create` (no. 132).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TempMailCreateResponse {
    pub address: String,
    pub provider: String,
    pub expires_at_wib: String,
    pub mailbox_token: String,
}

/// Respons `POST /v1/tempmail/restore` (v61, API v1.33.10).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TempMailRestoreResponse {
    #[serde(default)]
    pub restored: bool,
    pub address: String,
    pub provider: String,
    pub expires_at_wib: String,
    pub mailbox_token: String,
    #[serde(default)]
    pub previous_messages_restored: bool,
    #[serde(default)]
    pub note: String,
}

/// Satu pesan di `GET /v1/tempmail/inbox` (no. 133). `otp` +
/// `verification_links` sudah diekstrak server-side.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TempMailMessage {
    pub id: String,
    pub from: String,
    pub subject: String,
    pub date: String,
    #[serde(default)]
    pub seen: bool,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub otp: Option<String>,
    #[serde(default)]
    pub verification_links: Vec<String>,
}

/// Respons `GET /v1/tempmail/inbox` (no. 133).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TempMailInboxResponse {
    pub address: String,
    pub provider: String,
    pub expires_at_wib: String,
    #[serde(default)]
    pub messages: Vec<TempMailMessage>,
    #[serde(default)]
    pub cached: bool,
}

/// Respons `DELETE /v1/tempmail/mailbox` (no. 134).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TempMailDeleteResponse {
    pub deleted: bool,
    pub address: String,
    pub provider: String,
}

/// Validasi bentuk alamat mailbox sebelum dipakai sebagai parameter query.
/// Hanya bentuk yang dicek (satu `@`, tanpa spasi, panjang wajar) — bukan
/// verifikasi keberadaan mailbox (itu urusan API).
pub(crate) fn validate_tempmail_address(raw: &str) -> Result<String> {
    let a = raw.trim();
    if a.is_empty()
        || a.len() > 254
        || a.chars().any(char::is_whitespace)
        || a.matches('@').count() != 1
        || a.starts_with('@')
        || a.ends_with('@')
    {
        bail!("Alamat temp mail tidak valid.");
    }
    Ok(a.to_string())
}

/// Validasi bentuk token mailbox sebelum dipakai sebagai parameter query.
/// Token API berbentuk `tm_<uuid>.<hex>`; yang dicek hanya bentuk umum
/// (tidak kosong, tanpa spasi, panjang wajar) supaya token tidak pernah
/// dipakai membangun query tanpa validasi.
pub(crate) fn validate_tempmail_token(raw: &str) -> Result<String> {
    let t = raw.trim();
    if t.is_empty() || t.len() > 512 || t.chars().any(char::is_whitespace) {
        bail!("Token temp mail tidak valid.");
    }
    Ok(t.to_string())
}

/// Respons `GET /v1/stalk/mlbb` (no. 153). `match_history` dan
/// `first_recharge` tidak dipakai bot untuk kartu skin — diparse sebagai
/// `Value` agar kontrak tetap utuh tanpa DTO besar.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct MlbbProfileResponse {
    #[serde(default)]
    pub platform: String,
    pub game_id: String,
    pub server_id: String,
    pub nickname: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub country_code: Option<String>,
    #[serde(default)]
    pub location: Option<Vec<String>>,
    #[serde(default)]
    pub rank_current: Option<String>,
    #[serde(default)]
    pub rank_highest: Option<String>,
    #[serde(default)]
    pub rank_points: Option<u64>,
    #[serde(default)]
    pub highest_rank_points: Option<u64>,
    #[serde(default)]
    pub level: Option<u32>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub credit_score: Option<u64>,
    #[serde(default)]
    pub winrate: Option<String>,
    #[serde(default)]
    pub verified: Option<bool>,
    #[serde(default)]
    pub last_login_at: Option<String>,
    #[serde(default)]
    pub likes: Option<u64>,
    #[serde(default)]
    pub battle_likes: Option<u64>,
    #[serde(default)]
    pub followers: Option<u64>,
    #[serde(default)]
    pub following: Option<u64>,
    #[serde(default)]
    pub total_matches: Option<u64>,
    #[serde(default)]
    pub total_wins: Option<u64>,
    #[serde(default)]
    pub mvp: Option<u64>,
    #[serde(default)]
    pub lose_mvp: Option<u64>,
    #[serde(default)]
    pub kills_breakdown: Option<MlbbKillsBreakdown>,
    #[serde(default)]
    pub avg_stats: Option<MlbbAvgStats>,
    #[serde(default)]
    pub skins_total: Option<u64>,
    #[serde(default)]
    pub skins: Option<Vec<MlbbSkin>>,
    #[serde(default)]
    pub skins_valuation: Option<MlbbSkinsValuation>,
    #[serde(default)]
    pub heroes_owned: Option<u64>,
    #[serde(default)]
    pub collection: Option<MlbbCollection>,
    #[serde(default)]
    pub hero_stats: Vec<MlbbHeroStat>,
    #[serde(default)]
    pub match_history: Vec<serde_json::Value>,
    #[serde(default)]
    pub first_recharge: Vec<serde_json::Value>,
    #[serde(default)]
    pub checked_at: String,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub source: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxPresence {
    #[serde(default)]
    pub presence_type: Option<u8>,
    #[serde(default)]
    pub presence_label: Option<String>,
    #[serde(default)]
    pub last_location: Option<String>,
    #[serde(default)]
    pub place_id: Option<u64>,
    #[serde(default)]
    pub root_place_id: Option<u64>,
    #[serde(default)]
    pub game_id: Option<String>,
    #[serde(default)]
    pub universe_id: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxGroup {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub member_count: Option<u64>,
    #[serde(default)]
    pub has_verified_badge: Option<bool>,
    #[serde(default)]
    pub role_name: Option<String>,
    #[serde(default)]
    pub role_rank: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxAvatarAsset {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub asset_type: Option<String>,
    #[serde(default)]
    pub current_version_id: Option<u64>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxAvatar {
    #[serde(default)]
    pub player_avatar_type: Option<String>,
    #[serde(default)]
    pub assets: Vec<RobloxAvatarAsset>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxOutfit {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RobloxThumbnails {
    #[serde(default)]
    pub headshot: Option<String>,
    #[serde(default)]
    pub bust: Option<String>,
    #[serde(default)]
    pub full_body: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxGame {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub creator_id: Option<u64>,
    #[serde(default)]
    pub creator_name: Option<String>,
    #[serde(default)]
    pub creator_type: Option<String>,
    #[serde(default)]
    pub playing: Option<u64>,
    #[serde(default)]
    pub visits: Option<u64>,
    #[serde(default)]
    pub max_players: Option<u64>,
    #[serde(default)]
    pub created: Option<String>,
    #[serde(default)]
    pub updated: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxInventoryItem {
    #[serde(default)]
    pub asset_id: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub asset_type: Option<String>,
    #[serde(default)]
    pub creator_id: Option<u64>,
    #[serde(default)]
    pub creator_name: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxCollectible {
    #[serde(default)]
    pub user_asset_id: Option<u64>,
    #[serde(default)]
    pub asset_id: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub recent_average_price: Option<u64>,
    #[serde(default)]
    pub original_price: Option<u64>,
    #[serde(default)]
    pub asset_stock: Option<u64>,
    #[serde(default)]
    pub is_on_hold: Option<bool>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxGamePass {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub price: Option<u64>,
    #[serde(default)]
    pub is_for_sale: Option<bool>,
}

/// Respons `GET /v1/stalk/roblox` (no. 154). `inventory_private`
/// true = inventory privat (upstream 403): `inventory` kosong tapi lookup
/// sukses — tampilkan penandanya, jangan klaim kosong. Daftar teman,
/// badges, dan saldo Robux sengaja TIDAK ada di kontrak.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct RobloxProfileResponse {
    #[serde(default)]
    pub platform: String,
    pub user_id: u64,
    pub username: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub is_banned: bool,
    #[serde(default)]
    pub has_verified_badge: Option<bool>,
    #[serde(default)]
    pub external_app_display_name: Option<String>,
    #[serde(default)]
    pub previous_usernames: Vec<String>,
    #[serde(default)]
    pub presence: Option<RobloxPresence>,
    #[serde(default)]
    pub friends_count: Option<u64>,
    #[serde(default)]
    pub followers_count: Option<u64>,
    #[serde(default)]
    pub followings_count: Option<u64>,
    #[serde(default)]
    pub groups: Vec<RobloxGroup>,
    #[serde(default)]
    pub primary_group: Option<RobloxGroup>,
    #[serde(default)]
    pub avatar: Option<RobloxAvatar>,
    #[serde(default)]
    pub currently_wearing: Vec<u64>,
    #[serde(default)]
    pub outfits: Vec<RobloxOutfit>,
    #[serde(default)]
    pub thumbnails: RobloxThumbnails,
    #[serde(default)]
    pub games_created: Vec<RobloxGame>,
    #[serde(default)]
    pub favorite_games: Vec<RobloxGame>,
    #[serde(default)]
    pub inventory: Vec<RobloxInventoryItem>,
    #[serde(default)]
    pub inventory_private: bool,
    #[serde(default)]
    pub collectibles: Vec<RobloxCollectible>,
    #[serde(default)]
    pub game_passes: Vec<RobloxGamePass>,
    #[serde(default)]
    pub checked_at: String,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub source: String,
}

// ---------------------------------------------------------------------------
// v44: DTO stalker Genshin Impact & Honkai: Star Rail (kontrak API v1.30
// no. 184/185). `avatar_id` apa adanya tanpa pemetaan nama (sama seperti
// API); `source` tidak ditampilkan ke user.
// ---------------------------------------------------------------------------

/// Satu karakter Genshin yang dipajang.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GenshinCharacter {
    pub avatar_id: u64,
    #[serde(default)]
    pub level: Option<u32>,
    #[serde(default)]
    pub energy_type: Option<u32>,
}

/// Respons `GET /v1/game/genshin` (no. 184).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GenshinProfileResponse {
    #[serde(default)]
    pub platform: String,
    pub uid: String,
    pub nickname: String,
    #[serde(default)]
    pub level: Option<u32>,
    #[serde(default)]
    pub world_level: Option<u32>,
    #[serde(default)]
    pub achievements: Option<u32>,
    #[serde(default)]
    pub abyss_floor: Option<u32>,
    #[serde(default)]
    pub abyss_level: Option<u32>,
    #[serde(default)]
    pub abyss_stars: Option<u32>,
    #[serde(default)]
    pub characters: Vec<GenshinCharacter>,
    #[serde(default)]
    pub checked_at: String,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub source: String,
}

/// Satu relic HSR (ringkas: id, jenis slot, level).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct HsrRelic {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub kind: Option<u32>,
    #[serde(default)]
    pub level: Option<u32>,
}

/// Light cone HSR (ringkas: id, level, rank/superimposition).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct HsrLightCone {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub level: Option<u32>,
    #[serde(default)]
    pub rank: Option<u32>,
}

/// Satu karakter HSR yang dipajang.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct HsrCharacter {
    pub avatar_id: u64,
    #[serde(default)]
    pub level: Option<u32>,
    #[serde(default)]
    pub eidolon: Option<u32>,
    #[serde(default)]
    pub light_cone: Option<HsrLightCone>,
    #[serde(default)]
    pub relics: Vec<HsrRelic>,
}

/// Respons `GET /v1/game/hsr` (no. 185).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct HsrProfileResponse {
    #[serde(default)]
    pub platform: String,
    pub uid: String,
    pub nickname: String,
    #[serde(default)]
    pub level: Option<u32>,
    #[serde(default)]
    pub world_level: Option<u32>,
    #[serde(default)]
    pub achievements: Option<u32>,
    #[serde(default)]
    pub characters: Vec<HsrCharacter>,
    #[serde(default)]
    pub checked_at: String,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub source: String,
}

// ---------------------------------------------------------------------------
// v45: DTO hasil 10 endpoint API v1.31
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstagramMediaItem {
    pub url: String,
    pub is_video: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstagramV131Result {
    pub title: Option<String>,
    pub medias: Vec<InstagramMediaItem>,
}

/// Output gambar dari endpoint API v1.31 (`hd-photo`, `removebg`, `welcome`,
/// `timpateks`): data URI base64 mentah (v1.31) ATAU URL gambar publik.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V131ImageOutput {
    DataUri {
        bytes: Vec<u8>,
        ext: String,
    },
    Url {
        url: String,
        width: Option<u64>,
        height: Option<u64>,
        scale: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CekAiSlopResult {
    pub url: String,
    pub title: Option<String>,
    pub score_text: Option<String>,
    pub verdict: Option<String>,
    pub details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleSearchItem {
    pub title: String,
    pub url: String,
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleSearchResult {
    pub summary: Option<String>,
    pub items: Vec<GoogleSearchItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObfuscateLuaOutput {
    Code(String),
    Url(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStickerOutput {
    pub sticker_bytes: Option<Vec<u8>>,
    pub sticker_url: Option<String>,
    pub audio_bytes: Option<Vec<u8>>,
    pub audio_url: Option<String>,
    pub is_animated: bool,
    pub seconds: Option<u64>,
    pub pack: Option<String>,
    pub author: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UtilUuidResponse {
    pub version: u8,
    pub count: usize,
    pub uuids: Vec<String>,
}

#[derive(Clone, Deserialize, PartialEq)]
pub struct UtilPasswordResponse {
    pub password: String,
    pub length: usize,
    pub symbols: bool,
    pub charset_size: usize,
    pub entropy_bits: f64,
    pub strength: String,
}

// Redact generated password so debug formatting never leaks it into logs.
impl std::fmt::Debug for UtilPasswordResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UtilPasswordResponse")
            .field("password", &"[REDACTED]")
            .field("length", &self.length)
            .field("symbols", &self.symbols)
            .field("charset_size", &self.charset_size)
            .field("entropy_bits", &self.entropy_bits)
            .field("strength", &self.strength)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UtilHashResponse {
    pub input_bytes: usize,
    pub sha256: String,
    pub sha512: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UtilCodecResponse {
    pub mode: String,
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub result: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UtilTimestampResponse {
    pub unix: i64,
    pub unix_ms: i64,
    pub iso_utc: String,
    pub iso_wib: String,
    pub wib_human: String,
    pub source: String,
    #[serde(default)]
    pub unit_detected: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UtilTextResponse {
    pub mode: String,
    pub input_chars: usize,
    pub output_chars: usize,
    pub result: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UtilJsonResponse {
    pub valid: bool,
    pub root_type: String,
    pub pretty: String,
    pub minified: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UtilColorRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub css: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UtilColorHsl {
    pub h: u16,
    pub s: u8,
    pub l: u8,
    pub css: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct UtilColorContrast {
    pub on_white: f64,
    pub on_black: f64,
    pub recommended_text: String,
    pub recommended_label: String,
    pub wcag_aa_normal: bool,
    pub wcag_aaa_normal: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct UtilColorResponse {
    pub hex: String,
    pub rgb: UtilColorRgb,
    pub hsl: UtilColorHsl,
    pub luminance: f64,
    pub contrast: UtilColorContrast,
}

// ============================================================================
// TiiezhuApiClient v1.4 Methods (API primary -> Local SSRF-guarded fallback)
// ============================================================================

impl TiiezhuApiClient {
    /// `/lirik <judul>` — Tiiezhu API `/v1/lyrics` -> fallback `lrclib.net`.
    pub async fn search_lyrics(
        &self,
        raw_query: &str,
        cancel: &CancellationToken,
    ) -> Result<LyricsResult> {
        let query = tiiezhu::validate_query(raw_query)?;
        if self.is_configured() {
            match self
                .api_get_json("/v1/lyrics", &[("q", &query)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(res) = serde_json::from_value::<LyricsResult>(v) {
                        if !res.items.is_empty() {
                            return Ok(res);
                        }
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/lyrics gagal, memakai fallback lrclib.net");
                }
            }
        }

        let url = Url::parse_with_params("https://lrclib.net/api/search", &[("q", query.as_str())])
            .context("URL LRCLIB tidak valid")?;
        let clean = crate::ssrf::validate_public_url(url.as_str()).await?;
        let resp = self
            .send_public_get(
                Url::parse(&clean).context("URL LRCLIB tidak valid")?,
                Some("FreeToolsBot/17.0 (https://lrclib.net)"),
                None,
                cancel,
            )
            .await?;
        if !resp.status().is_success() {
            bail!("LRCLIB mengembalikan HTTP {}.", resp.status().as_u16());
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let items = parse_lrclib_search(&bytes)?;
        if items.is_empty() {
            bail!("Lirik lagu tidak ditemukan untuk \"{query}\".");
        }
        Ok(LyricsResult {
            items,
            source: "lrclib.net".into(),
        })
    }

    /// `/sfx <kata>` — Tiiezhu API `/v1/sfx` -> fallback `myinstants.com`.
    pub async fn search_sfx(
        &self,
        raw_query: &str,
        cancel: &CancellationToken,
    ) -> Result<SfxResult> {
        let query = tiiezhu::validate_query(raw_query)?;
        if self.is_configured() {
            match self
                .api_get_json("/v1/sfx", &[("q", &query)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(res) = serde_json::from_value::<SfxResult>(v) {
                        if !res.items.is_empty() {
                            return Ok(res);
                        }
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/sfx gagal, memakai fallback myinstants.com");
                }
            }
        }

        let url = Url::parse_with_params(
            "https://www.myinstants.com/en/search/",
            &[("name", query.as_str())],
        )
        .context("URL MyInstants tidak valid")?;
        let clean = crate::ssrf::validate_public_url(url.as_str()).await?;
        let resp = self
            .send_public_get(
                Url::parse(&clean).context("URL MyInstants tidak valid")?,
                Some(BROWSER_USER_AGENT),
                None,
                cancel,
            )
            .await?;
        if !resp.status().is_success() {
            bail!("MyInstants mengembalikan HTTP {}.", resp.status().as_u16());
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let html = String::from_utf8_lossy(&bytes);
        let items = parse_myinstants_html(&html, 10);
        if items.is_empty() {
            bail!("Sound effect tidak ditemukan untuk \"{query}\".");
        }
        Ok(SfxResult {
            items,
            source: "myinstants.com".into(),
        })
    }

    /// `/qr <teks>` — Tiiezhu API `/v1/qr` -> fallback lokal pure-Rust `qrcode`.
    pub async fn generate_qr(
        &self,
        raw_text: &str,
        cancel: &CancellationToken,
    ) -> Result<QrResult> {
        let text = raw_text.trim();
        if text.is_empty() {
            bail!("Masukkan teks atau tautan untuk dibuatkan QR Code.");
        }
        if text.len() > 1000 {
            bail!("Teks QR terlalu panjang (maksimal 1000 karakter).");
        }
        if self.is_configured() {
            match self
                .api_get_json("/v1/qr", &[("text", text)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(parsed) = serde_json::from_value::<QrApiResponse>(v) {
                        if let Ok(png) = base64::engine::general_purpose::STANDARD
                            .decode(parsed.image_base64.trim())
                        {
                            if png.starts_with(&[0x89, b'P', b'N', b'G']) {
                                return Ok(QrResult {
                                    png_bytes: png,
                                    width: parsed.width,
                                    height: parsed.height,
                                    source: if parsed.source.is_empty() {
                                        "tiiezhu_api".into()
                                    } else {
                                        parsed.source
                                    },
                                });
                            }
                        }
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/qr gagal, membuat QR lokal");
                }
            }
        }

        let (png_bytes, width, height) = canvas::generate_qr_png(text)?;
        Ok(QrResult {
            png_bytes,
            width,
            height,
            source: "lokal".into(),
        })
    }

    /// `/ss <url> [desktop|phone|tablet]` — Tiiezhu API `/v1/screenshot` -> fallback Microlink / Thum.io.
    pub async fn resolve_screenshot(
        &self,
        raw_url: &str,
        device: SsDevice,
        cancel: &CancellationToken,
    ) -> Result<ScreenshotResult> {
        let clean_url = crate::ssrf::validate_public_url(raw_url).await?;
        if self.is_configured() {
            match self
                .api_get_json(
                    "/v1/screenshot",
                    &[("url", &clean_url), ("device", device.code())],
                    true,
                    cancel,
                )
                .await
            {
                Ok(v) => {
                    if let Ok(res) = serde_json::from_value::<ScreenshotResult>(v) {
                        return Ok(res);
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/screenshot gagal, memakai fallback Microlink");
                }
            }
        }

        let (w, h, is_mobile) = match device {
            SsDevice::Desktop => (1280u32, 800u32, false),
            SsDevice::Phone => (390u32, 844u32, true),
            SsDevice::Tablet => (768u32, 1024u32, true),
        };
        let w_s = w.to_string();
        let h_s = h.to_string();
        let mob = if is_mobile { "true" } else { "false" };
        if let Ok(ml_url) = Url::parse_with_params(
            "https://api.microlink.io/",
            &[
                ("url", clean_url.as_str()),
                ("screenshot", "true"),
                ("meta", "false"),
                ("viewport.width", w_s.as_str()),
                ("viewport.height", h_s.as_str()),
                ("viewport.isMobile", mob),
            ],
        ) {
            if let Ok(clean_ml) = crate::ssrf::validate_public_url(ml_url.as_str()).await {
                if let Ok(parsed_ml) = Url::parse(&clean_ml) {
                    if let Ok(resp) = self
                        .send_public_get(parsed_ml, Some(BROWSER_USER_AGENT), None, cancel)
                        .await
                    {
                        if resp.status().is_success() {
                            if let Ok(bytes) =
                                read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await
                            {
                                if let Some(img_url) = parse_microlink_screenshot(&bytes) {
                                    return Ok(ScreenshotResult {
                                        url: clean_url,
                                        device: device.code().into(),
                                        width: w,
                                        height: h,
                                        image_url: img_url,
                                        source: "microlink.io".into(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(ScreenshotResult {
            url: clean_url.clone(),
            device: device.code().into(),
            width: w,
            height: h,
            image_url: format!(
                "https://image.thum.io/get/width/{w}/crop/{h}/noanimate/{clean_url}"
            ),
            source: "image.thum.io".into(),
        })
    }

    /// `/sticker <url|kode>` — Stiker Telegram (`t.me/addstickers/...` / `tg:<pack>`)
    /// lewat `GET /v1/download/sticker-telegram?pack=`, atau Sticker.ly lewat
    /// Tiiezhu API `/v1/sticker` -> fallback Sticker.ly public v4 API.
    pub async fn resolve_sticker_pack(
        &self,
        raw_input: &str,
        cancel: &CancellationToken,
    ) -> Result<StickerPackResult> {
        if let Some(tg_pack) = extract_telegram_sticker_pack(raw_input) {
            return self.download_sticker_telegram_v131(&tg_pack, cancel).await;
        }
        let code = extract_stickerly_pack_code(raw_input)?;
        if self.is_configured() {
            let api_arg = format!("https://sticker.ly/s/{code}");
            match self
                .api_get_json("/v1/sticker", &[("url", &api_arg)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(res) = serde_json::from_value::<StickerPackResult>(v) {
                        if !res.stickers.is_empty() {
                            return Ok(res);
                        }
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/sticker gagal, memakai fallback api.sticker.ly");
                }
            }
        }

        let api_url = format!("https://api.sticker.ly/v4/stickerPack/{code}?needRelation=true");
        let clean = crate::ssrf::validate_public_url(&api_url).await?;
        let resp = self
            .send_public_get(
                Url::parse(&clean).context("URL Sticker.ly tidak valid")?,
                Some(STICKERLY_UA),
                None,
                cancel,
            )
            .await?;
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        parse_stickerly_pack_json(&code, &bytes)
    }

    /// `/pin <kata kunci>` — Tiiezhu API `/v1/pinterest/search` -> fallback Bing Images (`i.pinimg.com`).
    pub async fn search_pinterest(
        &self,
        raw_query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<PinterestSearchItem>> {
        let query = tiiezhu::validate_query(raw_query)?;
        if self.is_configured() {
            match self
                .api_get_json("/v1/pinterest/search", &[("q", &query)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(res) = serde_json::from_value::<PinterestSearchApiResponse>(v) {
                        if !res.items.is_empty() {
                            return Ok(res.items);
                        }
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/pinterest/search gagal, memakai fallback Bing");
                }
            }
        }

        let bing_q = format!("pinterest {query}");
        let url = Url::parse_with_params(
            "https://www.bing.com/images/async",
            &[("q", bing_q.as_str()), ("first", "0"), ("count", "24")],
        )
        .context("URL pencarian Pinterest tidak valid")?;
        let clean = crate::ssrf::validate_public_url(url.as_str()).await?;
        let resp = self
            .send_public_get(
                Url::parse(&clean).context("URL pencarian Pinterest tidak valid")?,
                Some(BROWSER_USER_AGENT),
                None,
                cancel,
            )
            .await?;
        if !resp.status().is_success() {
            bail!(
                "Pencarian gambar Pinterest mengembalikan HTTP {}.",
                resp.status().as_u16()
            );
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let html = String::from_utf8_lossy(&bytes);
        let items = parse_bing_pinterest_images(&html, 8);
        if items.is_empty() {
            bail!("Tidak ditemukan gambar Pinterest untuk \"{query}\".");
        }
        Ok(items)
    }

    /// `/ampreset <url>` — untuk `alight.link`/`alightcreative.com` pakai Tiiezhu API `/v1/ampreset`
    /// -> fallback HTML lokal; untuk tautan TikTok / Saluran WhatsApp pakai UtilityHub `/api/extract` (`type=alight`).
    pub async fn resolve_ampreset(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<AmPresetResult> {
        let clean_url = crate::ssrf::validate_public_url(raw_url).await?;
        let parsed = Url::parse(&clean_url).context("URL preset tidak valid")?;
        let Some(kind) = classify_ampreset_url(&parsed) else {
            bail!(
                "URL harus berasal dari alight.link, alightcreative.com, TikTok, atau Saluran WhatsApp."
            );
        };
        if kind == AmPresetUrlKind::UtilityHubAlight {
            return self
                .resolve_ampreset_utilityhub_impl(UTILITYHUB_EXTRACT_URL, true, &clean_url, cancel)
                .await;
        }

        if self.is_configured() {
            match self
                .api_get_json("/v1/ampreset", &[("url", &clean_url)], true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(res) = serde_json::from_value::<AmPresetResult>(v) {
                        return Ok(res);
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/ampreset gagal, memakai fallback lokal");
                }
            }
        }

        let resp = self
            .send_public_get(parsed, Some(BROWSER_USER_AGENT), None, cancel)
            .await?;
        let status = resp.status().as_u16();
        let final_url = resp.url().to_string();
        if status == 404 {
            bail!("Preset Alight Motion tidak ditemukan atau sudah dihapus.");
        }
        if !(200..300).contains(&status) {
            bail!("Halaman preset Alight Motion mengembalikan HTTP {status}.");
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let html = String::from_utf8_lossy(&bytes);
        parse_ampreset_html(&final_url, &html)
    }

    pub(crate) async fn resolve_ampreset_utilityhub_impl(
        &self,
        endpoint: &str,
        validate_ssrf: bool,
        target_url: &str,
        cancel: &CancellationToken,
    ) -> Result<AmPresetResult> {
        let ep = if validate_ssrf {
            crate::ssrf::validate_public_url(endpoint).await?
        } else {
            endpoint.to_string()
        };
        let parsed_ep = Url::parse(&ep).context("Endpoint UtilityHub tidak valid")?;
        let body = serde_json::json!({ "url": target_url, "type": "alight" });
        let req = self
            .public_http
            .post(parsed_ep)
            .header(USER_AGENT, BROWSER_USER_AGENT)
            .header("Accept", "application/json")
            .header(CONTENT_TYPE, "application/json")
            .timeout(std::time::Duration::from_secs(20))
            .json(&body);
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = req.send() => r.context("Gagal menghubungi layanan UtilityHub AM Preset Finder")?,
        };
        let status = resp.status().as_u16();
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            if !(200..300).contains(&status) {
                if let Some(msg) = v
                    .get("error")
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    bail!("{}", msg.chars().take(240).collect::<String>());
                }
                bail!("UtilityHub AM Preset Finder mengembalikan HTTP {status}.");
            }
            return parse_utilityhub_ampreset_json(&v, target_url);
        }
        bail!("UtilityHub AM Preset Finder mengembalikan HTTP {status} (respons bukan JSON).");
    }

    /// `GET /v1/spotify/playlist?url=`
    pub(crate) async fn spotify_playlist_api(
        &self,
        clean_url: &str,
        cancel: &CancellationToken,
    ) -> Result<PlaylistInfo> {
        let v = self
            .api_get_json("/v1/spotify/playlist", &[("url", clean_url)], true, cancel)
            .await?;
        let resp: SpotifyPlaylistApiResponse = serde_json::from_value(v)
            .context("Respons /v1/spotify/playlist Tiiezhu API tidak valid")?;
        if resp.tracks.is_empty() {
            bail!("Playlist Spotify kosong.");
        }
        let tracks = resp
            .tracks
            .into_iter()
            .map(|t| PlaylistTrack {
                title: t.title,
                artist: t.artist,
                duration: t
                    .duration_seconds
                    .map(|s| format!("{}:{:02}", s / 60, s % 60)),
                url: t.track_url,
            })
            .collect();
        Ok(PlaylistInfo {
            source: PlaylistSource::Spotify,
            title: resp.title,
            author: resp.author,
            tracks,
        })
    }

    /// `/stalk x <username>` — Tiiezhu API `/v1/stalk/twitter` -> fallback `api.fxtwitter.com`.
    pub(crate) async fn stalk_twitter(
        &self,
        raw_input: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let username = validate_twitter_username(raw_input)?;
        if self.is_configured() {
            match self
                .api_get_json(
                    "/v1/stalk/twitter",
                    &[("username", &username)],
                    true,
                    cancel,
                )
                .await
            {
                Ok(v) => {
                    if let Ok(resp) = serde_json::from_value::<TwitterProfileApiResponse>(v) {
                        return Ok(twitter_api_to_profile(resp));
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/stalk/twitter gagal, memakai fallback api.fxtwitter.com");
                }
            }
        }

        let fx_url = format!("https://api.fxtwitter.com/{username}");
        let clean = crate::ssrf::validate_public_url(&fx_url).await?;
        let resp = self
            .send_public_get(
                Url::parse(&clean).context("URL FxTwitter tidak valid")?,
                Some("FreeToolsBot/17.0"),
                None,
                cancel,
            )
            .await?;
        let status = resp.status().as_u16();
        if status == 404 {
            bail!("Akun Twitter/X @{username} tidak ditemukan.");
        }
        if !(200..300).contains(&status) {
            bail!("Layanan lookup profil Twitter/X mengembalikan HTTP {status}.");
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        parse_fxtwitter_profile(&username, &bytes)
    }

    /// `/stalkgame`, `/ff`, `/ml`, `/roblox` — Tiiezhu API `/v1/stalk/game` -> fallback publik.
    pub async fn stalk_game(
        &self,
        platform: GamePlatform,
        raw_input: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let trimmed = raw_input.trim();
        if trimmed.is_empty() {
            bail!("Masukkan ID / username pemain terlebih dahulu.");
        }

        let (id, zone) = match platform {
            GamePlatform::MobileLegends => {
                let mut parts = trimmed
                    .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == '/')
                    .filter(|s| !s.is_empty());
                let uid = parts.next().unwrap_or("");
                let zid = parts.next().ok_or_else(|| {
                    anyhow!("Format Mobile Legends: `/ml <UserID> <ZoneID>` (contoh: `/ml 12345678 2001`).")
                })?;
                // v38: validasi sama dengan API (`validate_ids`): 7–11 / 3–5 digit.
                if !uid.bytes().all(|b| b.is_ascii_digit()) || !(7..=11).contains(&uid.len()) {
                    bail!("User ID Mobile Legends harus berupa angka (7–11 digit).");
                }
                if !zid.bytes().all(|b| b.is_ascii_digit()) || !(3..=5).contains(&zid.len()) {
                    bail!("Zone ID Mobile Legends harus berupa angka (3–5 digit).");
                }
                (uid.to_string(), Some(zid.to_string()))
            }
            GamePlatform::FreeFire => {
                let uid = trimmed.split_whitespace().next().unwrap_or("");
                if !uid.bytes().all(|b| b.is_ascii_digit()) || uid.len() < 5 || uid.len() > 20 {
                    bail!("UID Free Fire harus berupa angka (5–20 digit).");
                }
                (uid.to_string(), None)
            }
            GamePlatform::Roblox => {
                let uname = trimmed
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_start_matches('@');
                if uname.len() < 3
                    || uname.len() > 20
                    || !uname
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    bail!("Username Roblox harus 3–20 karakter (huruf, angka, underscore).");
                }
                (uname.to_string(), None)
            }
            GamePlatform::Genshin => {
                let uid = trimmed.split_whitespace().next().unwrap_or("");
                (validate_genshin_uid(uid)?, None)
            }
            GamePlatform::Hsr => {
                let uid = trimmed.split_whitespace().next().unwrap_or("");
                (validate_hsr_uid(uid)?, None)
            }
        };

        // v38: ML memakai `GET /v1/stalk/mlbb` (rantai provider API), bukan
        // lagi `/v1/stalk/game` yang di API memakai Codashop (mati:
        // mengembalikan `{"RESULT_CODE":239}` untuk semua akun). Tanpa
        // fallback Codashop — error API diteruskan apa adanya agar handler
        // bisa membedakan "akun tidak ditemukan" vs "server tidak merespons".
        if platform == GamePlatform::MobileLegends {
            let zid = zone.as_deref().unwrap_or("");
            return self.stalk_mlbb_profile(&id, zid, cancel).await;
        }

        // v44: Genshin/HSR memakai endpoint khusus (bukan `/v1/stalk/game`).
        if platform == GamePlatform::Genshin {
            let p = self.lookup_genshin(&id, cancel).await?;
            return Ok(genshin_to_profile(p));
        }
        if platform == GamePlatform::Hsr {
            let p = self.lookup_hsr(&id, cancel).await?;
            return Ok(hsr_to_profile(p));
        }

        if self.is_configured() {
            let mut params: Vec<(&str, &str)> = vec![("game", platform.code()), ("id", &id)];
            if let Some(ref z) = zone {
                params.push(("zone", z));
            }
            match self
                .api_get_json("/v1/stalk/game", &params, true, cancel)
                .await
            {
                Ok(v) => {
                    if let Ok(resp) = serde_json::from_value::<GameProfileApiResponse>(v) {
                        return Ok(game_api_to_profile(resp));
                    }
                }
                Err(e) if !can_fallback_after_api_err(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %self.scrub(&e.to_string()), "Tiiezhu API /v1/stalk/game gagal, memakai fallback publik lokal");
                }
            }
        }

        match platform {
            GamePlatform::Roblox => self.stalk_roblox_local(&id, cancel).await,
            GamePlatform::MobileLegends => {
                // v38: sudah ditangani di atas lewat /v1/stalk/mlbb; tanpa
                // API tidak ada sumber lokal lagi (Codashop mati).
                bail!("Stalk Mobile Legends memerlukan koneksi ke Tiiezhu API.");
            }
            GamePlatform::Genshin | GamePlatform::Hsr => {
                // v44: sudah ditangani di atas lewat /v1/game/genshin|hsr;
                // tanpa API tidak ada sumber lokal.
                bail!("Stalk game ini memerlukan koneksi ke Tiiezhu API.");
            }
            GamePlatform::FreeFire => self.stalk_freefire_local(&id, cancel).await,
        }
    }

    /// Stalk ML sebagai `PublicProfile` lewat `GET /v1/stalk/mlbb` (v38).
    async fn stalk_mlbb_profile(
        &self,
        game_id: &str,
        server_id: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let p = self.stalk_mlbb(game_id, server_id, false, cancel).await?;
        Ok(mlbb_to_profile(p))
    }

    /// `/ml` mendalam (v37 no. 153) — Tiiezhu API `GET /v1/stalk/mlbb`
    /// (scope stalk, key normal). Validasi sama dengan API
    /// (`validate_ids`): game_id 7–11 digit, server_id 3–5 digit.
    /// `skins=true` meminta daftar skin + valuasi (hanya provider Stalker
    /// yang mengisinya; provider lain → `skins: null` = tidak diketahui).
    ///
    /// v38: memakai timeout panjang sekali jalan (bukan 3x retry 50 detik) —
    /// lookup dingin (akun belum pernah dicek) memakan ~52 detik karena
    /// rantai provider jatuh satu per satu ke Zapi.
    pub async fn stalk_mlbb(
        &self,
        game_id: &str,
        server_id: &str,
        skins: bool,
        cancel: &CancellationToken,
    ) -> Result<MlbbProfileResponse> {
        let gid = game_id.trim();
        let sid = server_id.trim();
        if gid.is_empty()
            || !gid.bytes().all(|b| b.is_ascii_digit())
            || !(7..=11).contains(&gid.len())
        {
            bail!("Game ID Mobile Legends harus berupa angka (7–11 digit).");
        }
        if sid.is_empty()
            || !sid.bytes().all(|b| b.is_ascii_digit())
            || !(3..=5).contains(&sid.len())
        {
            bail!("Server ID Mobile Legends harus berupa angka (3–5 digit).");
        }
        let skins_flag = if skins { "1" } else { "0" };
        let v = self
            .api_get_json_opts(
                "/v1/stalk/mlbb",
                &[("game_id", gid), ("server_id", sid), ("skins", skins_flag)],
                true,
                MLBB_LOOKUP_TIMEOUT,
                MLBB_LOOKUP_MAX_ATTEMPTS,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/stalk/mlbb tidak sesuai kontrak API.")
    }

    /// `/roblox` mendalam (v37 no. 154) — Tiiezhu API `GET /v1/stalk/roblox`
    /// (scope stalk, key normal). Validasi sama dengan API
    /// (`validate_username`): 3–20 karakter, huruf/angka/underscore, tidak
    /// diawali/diakhiri underscore.
    pub async fn stalk_roblox(
        &self,
        raw_username: &str,
        cancel: &CancellationToken,
    ) -> Result<RobloxProfileResponse> {
        let uname = raw_username.trim().trim_start_matches('@');
        if uname.len() < 3
            || uname.len() > 20
            || !uname
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || uname.starts_with('_')
            || uname.ends_with('_')
        {
            bail!("Username Roblox harus 3–20 karakter (huruf, angka, underscore; tanpa underscore di ujung).");
        }
        let v = self
            .api_get_json("/v1/stalk/roblox", &[("username", uname)], true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/stalk/roblox tidak sesuai kontrak API.")
    }

    /// `/genshin` (v44) — Tiiezhu API `GET /v1/game/genshin` (scope stalk,
    /// key normal). Validasi sama dengan API (`validate_enka_uid`): tepat
    /// 9 digit angka. Timeout 60 dtk sekali jalan (API membatasi 25 dtk di
    /// server, jadi 60 dtk cukup untuk antrean + jaringan).
    pub async fn lookup_genshin(
        &self,
        raw_uid: &str,
        cancel: &CancellationToken,
    ) -> Result<GenshinProfileResponse> {
        let uid = validate_genshin_uid(raw_uid)?;
        let v = self
            .api_get_json_opts(
                "/v1/game/genshin",
                &[("uid", uid.as_str())],
                true,
                ENKA_LOOKUP_TIMEOUT,
                ENKA_LOOKUP_MAX_ATTEMPTS,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/game/genshin tidak sesuai kontrak API.")
    }

    /// `/hsr` (v44) — Tiiezhu API `GET /v1/game/hsr` (scope stalk, key
    /// normal). Validasi sama dengan API (`validate_hsr_uid`): 9 digit
    /// angka diawali 8 (Asia), 6 (Amerika), atau 7 (Eropa).
    pub async fn lookup_hsr(
        &self,
        raw_uid: &str,
        cancel: &CancellationToken,
    ) -> Result<HsrProfileResponse> {
        let uid = validate_hsr_uid(raw_uid)?;
        let v = self
            .api_get_json_opts(
                "/v1/game/hsr",
                &[("uid", uid.as_str())],
                true,
                ENKA_LOOKUP_TIMEOUT,
                ENKA_LOOKUP_MAX_ATTEMPTS,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/game/hsr tidak sesuai kontrak API.")
    }

    // ============ v41: temp mail (kontrak API no. 132-134) ============
    // `mailbox_token` TIDAK PERNAH dicetak ke log — hanya diteruskan sebagai
    // parameter query ke API. Alamat + token divalidasi bentuknya di sini
    // sebelum dikirim (bukan dibangun dari input mentah tanpa cek).

    /// Buat mailbox temp mail sekali pakai (API v1.33.14).
    /// `None` memakai domain default; tanpa retry agar gagal transien tidak membuat 2 mailbox.
    pub async fn create_tempmail(
        &self,
        domain: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<TempMailCreateResponse> {
        let body = match domain.map(str::trim).filter(|d| !d.is_empty()) {
            Some(d) => serde_json::json!({ "domain": d }),
            None => serde_json::json!({}),
        };
        let v = self
            .api_post_json("/v1/tempmail/create", &body, true, false, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tempmail/create tidak sesuai kontrak API.")
    }

    /// Pulihkan alamat mailbox temp mail lama yang sudah terhapus atau
    /// kedaluwarsa (v61, API v1.33.10). Satu percobaan (tanpa retry).
    pub async fn restore_tempmail(
        &self,
        address: &str,
        cancel: &CancellationToken,
    ) -> Result<TempMailRestoreResponse> {
        let v = self
            .api_post_json(
                "/v1/tempmail/restore",
                &serde_json::json!({ "address": address.trim() }),
                true,
                false,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/tempmail/restore tidak sesuai kontrak API.")
    }

    /// Daftar pesan mailbox (v41, API no. 133). OTP + tautan
    /// verifikasi sudah diekstrak server-side; bot hanya menampilkan.
    pub async fn get_tempmail_inbox(
        &self,
        address: &str,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<TempMailInboxResponse> {
        let address = validate_tempmail_address(address)?;
        let token = validate_tempmail_token(token)?;
        let v = self
            .api_get_json(
                "/v1/tempmail/inbox",
                &[
                    ("address", address.as_str()),
                    ("mailbox_token", token.as_str()),
                ],
                true,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/tempmail/inbox tidak sesuai kontrak API.")
    }

    /// Hapus mailbox (v41, API no. 134). Idempotent di API
    /// (token yang sudah tidak ada → 404 generik).
    pub async fn delete_tempmail(
        &self,
        address: &str,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<TempMailDeleteResponse> {
        let address = validate_tempmail_address(address)?;
        let token = validate_tempmail_token(token)?;
        let v = self
            .api_delete_json(
                "/v1/tempmail/mailbox",
                &[
                    ("address", address.as_str()),
                    ("mailbox_token", token.as_str()),
                ],
                None,
                true,
                cancel,
            )
            .await?;
        serde_json::from_value(v).context("Respons /v1/tempmail/mailbox tidak sesuai kontrak API.")
    }

    // ============ v45: 10 endpoint API v1.31 ============

    /// `GET /v1/download/instagram?url=` — unduh media postingan/reel Instagram publik.
    pub async fn download_instagram_v131(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<InstagramV131Result> {
        let clean = validate_instagram_post_url(raw_url)?;
        let v = self
            .api_get_json_v131("/v1/download/instagram", &[("url", clean.as_str())], cancel)
            .await?;
        parse_instagram_v131_result(&v)
    }

    /// `GET /v1/download/sticker-telegram?pack=` — ambil paket stiker Telegram.
    /// Catatan kontrak API v1.31: param query ke Tiiezhu API adalah `pack`
    /// (API sendiri meneruskannya sebagai `url` ke provider hulu).
    pub async fn download_sticker_telegram_v131(
        &self,
        raw_pack: &str,
        cancel: &CancellationToken,
    ) -> Result<StickerPackResult> {
        let pack = validate_v131_text(raw_pack, "pack", 200)?;
        let v = self
            .api_get_json_v131(
                "/v1/download/sticker-telegram",
                &[("pack", pack.as_str())],
                cancel,
            )
            .await?;
        parse_telegram_sticker_v131_result(&pack, &v)
    }

    /// `GET /v1/tools/hd-photo?url=` — upscale foto 2x dari URL gambar publik.
    pub async fn upscale_photo_v131(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<V131ImageOutput> {
        let clean = validate_v131_image_url(raw_url)?;
        let v = self
            .api_get_json_v131("/v1/tools/hd-photo", &[("url", clean.as_str())], cancel)
            .await?;
        parse_v131_image_result(&v)
    }

    /// `GET /v1/tools/removebg?url=` — hapus latar belakang dari URL gambar publik.
    pub async fn remove_bg_url_v131(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<V131ImageOutput> {
        let clean = validate_v131_image_url(raw_url)?;
        let v = self
            .api_get_json_v131("/v1/tools/removebg", &[("url", clean.as_str())], cancel)
            .await?;
        parse_v131_image_result(&v)
    }

    /// `GET /v1/tools/cek-aislop?url=` — cek skor indikasi konten AI sebuah halaman web.
    pub async fn check_aislop_v131(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<CekAiSlopResult> {
        let clean = validate_v131_http_url(raw_url, "url")?;
        let v = self
            .api_get_json_v131("/v1/tools/cek-aislop", &[("url", clean.as_str())], cancel)
            .await?;
        parse_cek_aislop_result(&clean, &v)
    }

    /// `GET /v1/tools/google-search?q=` — pencarian web + ringkasan.
    pub async fn google_search_v131(
        &self,
        raw_q: &str,
        cancel: &CancellationToken,
    ) -> Result<GoogleSearchResult> {
        let q = validate_v131_text(raw_q, "q", 200)?;
        let v = self
            .api_get_json_v131("/v1/tools/google-search", &[("q", q.as_str())], cancel)
            .await?;
        parse_google_search_result(&v)
    }

    /// `GET /v1/tools/obfuscate-lua?url=` — obfuscate file `.lua` dari URL publik.
    pub async fn obfuscate_lua_v131(
        &self,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<ObfuscateLuaOutput> {
        let clean = validate_lua_file_url(raw_url)?;
        let v = self
            .api_get_json_v131(
                "/v1/tools/obfuscate-lua",
                &[("url", clean.as_str())],
                cancel,
            )
            .await?;
        parse_obfuscate_lua_result(&v)
    }

    /// `GET /v1/maker/welcome?username=&groupname=&avatar=` — buat banner sambutan.
    pub async fn make_welcome_v131(
        &self,
        raw_username: &str,
        raw_groupname: &str,
        raw_avatar: &str,
        cancel: &CancellationToken,
    ) -> Result<V131ImageOutput> {
        let username = validate_v131_text(raw_username, "username", 100)?;
        let groupname = validate_v131_text(raw_groupname, "groupname", 100)?;
        let avatar = validate_v131_http_url(raw_avatar, "avatar")?;
        let v = self
            .api_get_json_v131(
                "/v1/maker/welcome",
                &[
                    ("username", username.as_str()),
                    ("groupname", groupname.as_str()),
                    ("avatar", avatar.as_str()),
                ],
                cancel,
            )
            .await?;
        parse_v131_image_result(&v)
    }

    /// `GET /v1/maker/audiosticker?media=&audio=&pack=&author=` — buat audio sticker.
    pub async fn make_audiosticker_v131(
        &self,
        raw_media: &str,
        raw_audio: &str,
        raw_pack: &str,
        raw_author: &str,
        cancel: &CancellationToken,
    ) -> Result<AudioStickerOutput> {
        let media = validate_v131_http_url(raw_media, "media")?;
        let audio = validate_v131_http_url(raw_audio, "audio")?;
        let pack = validate_v131_text(raw_pack, "pack", 100)?;
        let author = validate_v131_text(raw_author, "author", 100)?;
        let v = self
            .api_get_json_v131(
                "/v1/maker/audiosticker",
                &[
                    ("media", media.as_str()),
                    ("audio", audio.as_str()),
                    ("pack", pack.as_str()),
                    ("author", author.as_str()),
                ],
                cancel,
            )
            .await?;
        parse_audiosticker_result(&v)
    }

    /// `GET /v1/maker/timpateks?bg=&text=` — timpa teks `teksAtas|teksBawah` di atas gambar.
    pub async fn make_timpateks_v131(
        &self,
        raw_bg: &str,
        raw_text: &str,
        cancel: &CancellationToken,
    ) -> Result<V131ImageOutput> {
        let bg = validate_v131_http_url(raw_bg, "bg")?;
        let text = validate_timpateks_text(raw_text)?;
        let v = self
            .api_get_json_v131(
                "/v1/maker/timpateks",
                &[("bg", bg.as_str()), ("text", text.as_str())],
                cancel,
            )
            .await?;
        parse_v131_image_result(&v)
    }

    pub async fn tools_uuid(
        &self,
        count: Option<usize>,
        cancel: &CancellationToken,
    ) -> Result<UtilUuidResponse> {
        let count_s = count.map(|n| n.to_string());
        let mut params = Vec::new();
        if let Some(ref c) = count_s {
            params.push(("count", c.as_str()));
        }
        let v = self
            .api_get_json("/v1/tools/uuid", &params, true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/uuid tidak valid")
    }

    pub async fn tools_password(
        &self,
        length: Option<usize>,
        symbols: Option<bool>,
        cancel: &CancellationToken,
    ) -> Result<UtilPasswordResponse> {
        let len_s = length.map(|n| n.to_string());
        let mut params = Vec::new();
        if let Some(ref l) = len_s {
            params.push(("length", l.as_str()));
        }
        if let Some(sym) = symbols {
            params.push(("symbols", if sym { "true" } else { "false" }));
        }
        let v = self
            .api_get_json("/v1/tools/password", &params, true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/password tidak valid")
    }

    pub async fn tools_hash(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<UtilHashResponse> {
        let body = serde_json::json!({ "text": text });
        let v = self
            .api_post_json("/v1/tools/hash", &body, true, false, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/hash tidak valid")
    }

    pub async fn tools_encode(
        &self,
        text: &str,
        mode: &str,
        cancel: &CancellationToken,
    ) -> Result<UtilCodecResponse> {
        let body = serde_json::json!({ "text": text, "mode": mode });
        let v = self
            .api_post_json("/v1/tools/encode", &body, true, false, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/encode tidak valid")
    }

    pub async fn tools_decode(
        &self,
        text: &str,
        mode: &str,
        cancel: &CancellationToken,
    ) -> Result<UtilCodecResponse> {
        let body = serde_json::json!({ "text": text, "mode": mode });
        let v = self
            .api_post_json("/v1/tools/decode", &body, true, false, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/decode tidak valid")
    }

    pub async fn tools_timestamp(
        &self,
        unix: Option<&str>,
        iso: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<UtilTimestampResponse> {
        let mut params = Vec::new();
        if let Some(u) = unix {
            params.push(("unix", u));
        } else if let Some(i) = iso {
            params.push(("iso", i));
        }
        let v = self
            .api_get_json("/v1/tools/timestamp", &params, true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/timestamp tidak valid")
    }

    pub async fn tools_text(
        &self,
        text: &str,
        mode: &str,
        cancel: &CancellationToken,
    ) -> Result<UtilTextResponse> {
        let body = serde_json::json!({ "text": text, "mode": mode });
        let v = self
            .api_post_json("/v1/tools/text", &body, true, false, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/text tidak valid")
    }

    pub async fn tools_json(
        &self,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<UtilJsonResponse> {
        let body = serde_json::json!({ "text": text });
        let v = self
            .api_post_json("/v1/tools/json", &body, true, false, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/json tidak valid")
    }

    pub async fn tools_color(
        &self,
        hex: &str,
        cancel: &CancellationToken,
    ) -> Result<UtilColorResponse> {
        let v = self
            .api_get_json("/v1/tools/color", &[("hex", hex)], true, cancel)
            .await?;
        serde_json::from_value(v).context("Respons /v1/tools/color tidak valid")
    }

    async fn stalk_roblox_local(
        &self,
        username: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let lookup_url =
            crate::ssrf::validate_public_url("https://users.roblox.com/v1/usernames/users").await?;
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = self.public_http
                .post(&lookup_url)
                .header(USER_AGENT, BROWSER_USER_AGENT)
                .json(&serde_json::json!({ "usernames": [username], "excludeBannedUsers": false }))
                .send() => r.map_err(|e| anyhow!("Gagal menghubungi Roblox API: {}", e.without_url()))?,
        };
        if !resp.status().is_success() {
            bail!("Roblox API mengembalikan HTTP {}.", resp.status().as_u16());
        }
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let v: Value = serde_json::from_slice(&bytes).context("Respons Roblox tidak valid")?;
        let first = v
            .pointer("/data/0")
            .ok_or_else(|| anyhow!("Pengguna Roblox '{username}' tidak ditemukan."))?;
        let uid = first
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("ID pengguna Roblox tidak ditemukan."))?;
        let exact_name = first
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(username)
            .to_string();
        let display_name = first
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or(&exact_name)
            .to_string();
        let verified = first.get("hasVerifiedBadge").and_then(Value::as_bool);

        let (mut bio, mut created_at, mut followers, mut avatar_url) = (None, None, None, None);
        if let Ok(u_url) = Url::parse(&format!("https://users.roblox.com/v1/users/{uid}")) {
            if let Ok(r) = self
                .send_public_get(u_url, Some(BROWSER_USER_AGENT), None, cancel)
                .await
            {
                if r.status().is_success() {
                    if let Ok(b) = read_bytes_limited(r, MAX_JSON_BODY_BYTES as u64, cancel).await {
                        if let Ok(jv) = serde_json::from_slice::<Value>(&b) {
                            bio = jv
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            created_at = jv
                                .get("created")
                                .and_then(Value::as_str)
                                .map(|s| s.split('T').next().unwrap_or(s).to_string());
                        }
                    }
                }
            }
        }
        if let Ok(f_url) = Url::parse(&format!(
            "https://friends.roblox.com/v1/users/{uid}/followers/count"
        )) {
            if let Ok(r) = self
                .send_public_get(f_url, Some(BROWSER_USER_AGENT), None, cancel)
                .await
            {
                if r.status().is_success() {
                    if let Ok(b) = read_bytes_limited(r, MAX_JSON_BODY_BYTES as u64, cancel).await {
                        if let Ok(jv) = serde_json::from_slice::<Value>(&b) {
                            followers = jv.get("count").and_then(Value::as_u64);
                        }
                    }
                }
            }
        }
        if let Ok(t_url) = Url::parse(&format!("https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={uid}&size=420x420&format=Png&isCircular=false")) {
            if let Ok(r) = self.send_public_get(t_url, Some(BROWSER_USER_AGENT), None, cancel).await {
                if r.status().is_success() {
                    if let Ok(b) = read_bytes_limited(r, MAX_JSON_BODY_BYTES as u64, cancel).await {
                        if let Ok(jv) = serde_json::from_slice::<Value>(&b) {
                            avatar_url = jv.pointer("/data/0/imageUrl").and_then(Value::as_str).and_then(|u| omniget::validate_url(u).ok());
                        }
                    }
                }
            }
        }

        Ok(game_api_to_profile(GameProfileApiResponse {
            game_label: "Roblox".into(),
            player_id: uid.to_string(),
            zone_id: None,
            nickname: exact_name,
            display_name: Some(display_name),
            verified,
            created_at,
            followers,
            bio,
            avatar_url,
            profile_url: Some(format!("https://www.roblox.com/users/{uid}/profile")),
        }))
    }

    async fn stalk_freefire_local(
        &self,
        user_id: &str,
        cancel: &CancellationToken,
    ) -> Result<PublicProfile> {
        let url =
            crate::ssrf::validate_public_url("https://order-sg.codashop.com/initPayment.action")
                .await?;
        let body = format!(
            "voucherPricePoint.id=8050&voucherPricePoint.price=1000&voucherPricePoint.variablePrice=0&user.userId={user_id}&voucherTypeName=FREEFIRE&shopLang=id_ID"
        );
        let coda_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = self.public_http
                .post(&url)
                .header(USER_AGENT, BROWSER_USER_AGENT)
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("Origin", "https://www.codashop.com")
                .header("Referer", "https://www.codashop.com/")
                .body(body)
                .send() => r,
        };
        if let Ok(resp) = coda_res {
            if let Ok(bytes) = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await {
                if let Ok(nickname) = parse_codashop_nickname(&bytes) {
                    return Ok(game_api_to_profile(GameProfileApiResponse {
                        game_label: "Free Fire".into(),
                        player_id: user_id.to_string(),
                        zone_id: None,
                        nickname,
                        display_name: None,
                        verified: None,
                        created_at: None,
                        followers: None,
                        bio: None,
                        avatar_url: None,
                        profile_url: None,
                    }));
                }
            }
        }

        let isan_url = crate::ssrf::validate_public_url(&format!(
            "https://api.isan.eu.org/nickname/ff?id={user_id}"
        ))
        .await?;
        let resp = self
            .send_public_get(
                Url::parse(&isan_url).context("URL lookup Free Fire tidak valid")?,
                Some(BROWSER_USER_AGENT),
                None,
                cancel,
            )
            .await?;
        let bytes = read_bytes_limited(resp, MAX_JSON_BODY_BYTES as u64, cancel).await?;
        let v: Value =
            serde_json::from_slice(&bytes).context("Respons lookup Free Fire tidak valid")?;
        if v.get("success").and_then(Value::as_bool) != Some(true) {
            bail!("UID Free Fire `{user_id}` tidak ditemukan.");
        }
        let nickname = v
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!("UID Free Fire `{user_id}` tidak ditemukan atau region dibatasi.")
            })?
            .to_string();
        Ok(game_api_to_profile(GameProfileApiResponse {
            game_label: "Free Fire".into(),
            player_id: user_id.to_string(),
            zone_id: None,
            nickname,
            display_name: None,
            verified: None,
            created_at: None,
            followers: None,
            bio: None,
            avatar_url: None,
            profile_url: None,
        }))
    }

    /// `/removebg` via Poof.bg (utama bila `POOF_API_KEY` terisi) + BGNinja (cadangan/keyless).
    /// Kedua endpoint divalidasi lewat `crate::ssrf::validate_public_url`.
    pub async fn remove_bg(
        &self,
        image_bytes: &[u8],
        ext: &str,
        poof_api_key: Option<&str>,
        max_bytes: u64,
        cancel: &CancellationToken,
    ) -> Result<RemoveBgOutcome> {
        self.remove_bg_impl(
            POOF_REMOVE_URL,
            BGNINJA_REMOVE_URL,
            true,
            image_bytes,
            ext,
            poof_api_key,
            max_bytes,
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn remove_bg_impl(
        &self,
        poof_url: &str,
        bgninja_url: &str,
        validate_ssrf: bool,
        image_bytes: &[u8],
        ext: &str,
        poof_api_key: Option<&str>,
        max_bytes: u64,
        cancel: &CancellationToken,
    ) -> Result<RemoveBgOutcome> {
        let trimmed_key = poof_api_key.map(str::trim).filter(|k| !k.is_empty());

        if let Some(api_key) = trimmed_key {
            let poof_res = match if validate_ssrf {
                crate::ssrf::validate_public_url(poof_url).await
            } else {
                Ok(poof_url.to_string())
            } {
                Ok(validated_poof) => {
                    self.call_poof(
                        &validated_poof,
                        image_bytes,
                        ext,
                        api_key,
                        max_bytes,
                        cancel,
                    )
                    .await?
                }
                Err(e) => Err((
                    PoofFailureKind::Network,
                    compact_provider_reason(&crate::errsafe::safe_err(&e)),
                )),
            };

            match poof_res {
                Ok(png) => {
                    return Ok(RemoveBgOutcome {
                        png,
                        source: RemoveBgSource::Poof,
                        fallback_reason: None,
                    });
                }
                Err((kind, poof_reason)) => {
                    if !should_fallback_after_poof(kind) {
                        if matches!(kind, PoofFailureKind::HttpStatus(401 | 403)) {
                            bail!(
                                "POOF_API_KEY tidak valid — periksa kembali nilai POOF_API_KEY di .env panel."
                            );
                        }
                        bail!("Poof gagal: {poof_reason}");
                    }
                    tracing::warn!(
                        failure_kind = ?kind,
                        reason = %poof_reason,
                        "Poof tidak tersedia untuk /removebg; mengalihkan ke BGNinja (cadangan)"
                    );
                    let validated_bgninja = if validate_ssrf {
                        match crate::ssrf::validate_public_url(bgninja_url).await {
                            Ok(u) => u,
                            Err(e) => bail!(
                                "Poof gagal ({poof_reason}), BGNinja juga gagal ({})",
                                compact_provider_reason(&crate::errsafe::safe_err(&e))
                            ),
                        }
                    } else {
                        bgninja_url.to_string()
                    };
                    match self
                        .call_bgninja(&validated_bgninja, image_bytes, ext, max_bytes, cancel)
                        .await
                    {
                        Ok(png) => {
                            return Ok(RemoveBgOutcome {
                                png,
                                source: RemoveBgSource::BgNinja,
                                fallback_reason: Some(poof_reason),
                            });
                        }
                        Err(e) => {
                            if e.downcast_ref::<OmnigetError>()
                                .is_some_and(|oe| matches!(oe, OmnigetError::Cancelled))
                            {
                                return Err(e);
                            }
                            bail!(
                                "Poof gagal ({poof_reason}), BGNinja juga gagal ({})",
                                compact_provider_reason(&crate::errsafe::safe_err(&e))
                            );
                        }
                    }
                }
            }
        }

        let validated_bgninja = if validate_ssrf {
            crate::ssrf::validate_public_url(bgninja_url).await?
        } else {
            bgninja_url.to_string()
        };
        match self
            .call_bgninja(&validated_bgninja, image_bytes, ext, max_bytes, cancel)
            .await
        {
            Ok(png) => Ok(RemoveBgOutcome {
                png,
                source: RemoveBgSource::BgNinja,
                fallback_reason: None,
            }),
            Err(e) => {
                if e.downcast_ref::<OmnigetError>()
                    .is_some_and(|oe| matches!(oe, OmnigetError::Cancelled))
                {
                    return Err(e);
                }
                bail!(
                    "BGNinja gagal ({})",
                    compact_provider_reason(&crate::errsafe::safe_err(&e))
                );
            }
        }
    }

    async fn call_poof(
        &self,
        url: &str,
        image_bytes: &[u8],
        ext: &str,
        api_key: &str,
        max_bytes: u64,
        cancel: &CancellationToken,
    ) -> Result<std::result::Result<Vec<u8>, (PoofFailureKind, String)>> {
        let boundary = "----FreeToolsPoofBoundary7e2c9a";
        let body = build_poof_multipart_body(image_bytes, ext, boundary);

        // Gunakan api_http (Policy::none()) agar header x-api-key tidak pernah terbawa redirect.
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = self.api_http
                .post(url)
                .header("x-api-key", api_key)
                .header(CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
                .body(body)
                .send() => match r {
                    Ok(resp) => resp,
                    Err(e) => {
                        let msg = compact_provider_reason(&format!("gagal terhubung: {}", e.without_url()));
                        return Ok(Err((PoofFailureKind::Network, msg)));
                    }
                },
        };
        let status = resp.status().as_u16();
        let out = match read_bytes_limited(resp, max_bytes, cancel).await {
            Ok(bytes) => bytes,
            Err(e) => {
                if e.downcast_ref::<OmnigetError>()
                    .is_some_and(|oe| matches!(oe, OmnigetError::Cancelled))
                {
                    return Err(e);
                }
                let msg = compact_provider_reason(&crate::errsafe::safe_err(&e));
                let kind = if msg.contains("melebihi batas") {
                    PoofFailureKind::InvalidResponse
                } else {
                    PoofFailureKind::Network
                };
                return Ok(Err((kind, msg)));
            }
        };
        if status != 200 {
            return Ok(Err((
                PoofFailureKind::HttpStatus(status),
                parse_poof_error_reason(status, &out),
            )));
        }
        if !out.starts_with(&PNG_MAGIC) {
            return Ok(Err((
                PoofFailureKind::InvalidResponse,
                "respons Poof bukan gambar PNG yang valid".into(),
            )));
        }
        Ok(Ok(out))
    }

    async fn call_bgninja(
        &self,
        url: &str,
        image_bytes: &[u8],
        ext: &str,
        max_bytes: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        let boundary = "----FreeToolsBgNinjaBoundary9d4a1b";
        let body = build_bgninja_multipart_body(image_bytes, ext, boundary);

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            r = self.public_http
                .post(url)
                .header(CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
                .body(body)
                .send() => r.map_err(|e| anyhow!("gagal menghubungi BGNinja: {}", e.without_url()))?,
        };
        let status = resp.status().as_u16();
        let out = read_bytes_limited(resp, max_bytes, cancel).await?;
        if status != 200 {
            bail!("{}", parse_bgninja_error_reason(status, &out));
        }
        if !out.starts_with(&PNG_MAGIC) {
            bail!("respons BGNinja bukan gambar PNG yang valid");
        }
        Ok(out)
    }
}

// ============================================================================
// Pure Parsers (shared by local fallbacks & unit tests)
// ============================================================================

fn strip_lrc_timestamps(synced: &str) -> String {
    synced
        .lines()
        .filter_map(|line| {
            let mut s = line.trim();
            while s.starts_with('[') {
                if let Some(close) = s.find(']') {
                    s = s[close + 1..].trim_start();
                } else {
                    break;
                }
            }
            (!s.is_empty()).then_some(s)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_lrclib_search(body: &[u8]) -> Result<Vec<LyricsItem>> {
    let arr: Vec<Value> =
        serde_json::from_slice(body).context("Respons LRCLIB bukan JSON valid")?;
    let mut out = Vec::new();
    for item in arr {
        let track_name = item
            .get("trackName")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        if track_name.is_empty() {
            continue;
        }
        let artist_name = item
            .get("artistName")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let plain_lyrics = item
            .get("plainLyrics")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                item.get("syncedLyrics")
                    .and_then(Value::as_str)
                    .map(strip_lrc_timestamps)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        let instrumental = item
            .get("instrumental")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if plain_lyrics.is_empty() && !instrumental {
            continue;
        }
        let album_name = item
            .get("albumName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let duration_seconds = item.get("duration").and_then(|d| {
            d.as_u64().or_else(|| {
                d.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f.round() as u64)
            })
        });
        out.push(LyricsItem {
            track_name,
            artist_name,
            album_name,
            duration_seconds,
            instrumental,
            plain_lyrics,
        });
        if out.len() >= 5 {
            break;
        }
    }
    Ok(out)
}

pub fn parse_myinstants_html(html: &str, limit: usize) -> Vec<SfxItem> {
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rest = html;

    while let Some(pos) = rest.find("play('") {
        let after = &rest[pos + 6..];
        let Some(end) = after.find('\'') else {
            break;
        };
        let rel = after[..end].trim();
        let next_rest = &after[end + 1..];

        if rel.starts_with("/media/sounds/") && rel.to_ascii_lowercase().ends_with(".mp3") {
            let audio_url = format!("https://www.myinstants.com{rel}");
            if seen.insert(audio_url.clone()) {
                let mut win_start = pos.saturating_sub(400);
                while win_start > 0 && !rest.is_char_boundary(win_start) {
                    win_start -= 1;
                }
                let mut win_end = (pos + 6 + end + 400).min(rest.len());
                while win_end < rest.len() && !rest.is_char_boundary(win_end) {
                    win_end += 1;
                }
                let snippet = &rest[win_start..win_end];
                let title = extract_myinstants_title(snippet).unwrap_or_else(|| {
                    rel.rsplit('/')
                        .next()
                        .unwrap_or("Sound Effect")
                        .trim_end_matches(".mp3")
                        .replace(['_', '-'], " ")
                });
                items.push(SfxItem {
                    title,
                    audio_url,
                    page_url: None,
                });
                if items.len() >= limit {
                    break;
                }
            }
        }
        rest = next_rest;
    }
    items
}

fn extract_myinstants_title(snippet: &str) -> Option<String> {
    for needle in ["class=\"instant-link link-secondary\">", "title=\"Play "] {
        if let Some(p) = snippet.find(needle) {
            let after = &snippet[p + needle.len()..];
            let end_char = if needle.starts_with("class=") {
                '<'
            } else {
                '"'
            };
            if let Some(e) = after.find(end_char) {
                let raw = html_unescape(after[..e].trim());
                let cleaned = raw
                    .strip_suffix(" sound")
                    .unwrap_or(&raw)
                    .trim()
                    .to_string();
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
        }
    }
    None
}

pub fn parse_microlink_screenshot(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let url = v.pointer("/data/screenshot/url")?.as_str()?.trim();
    omniget::validate_url(url).ok()
}

pub fn extract_stickerly_pack_code(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(
            "Masukkan link pack Sticker.ly (contoh: https://sticker.ly/s/UGB2EM) atau kode pack."
        );
    }
    let code = if trimmed.contains("://") {
        let parsed = Url::parse(trimmed).context("URL Sticker.ly tidak valid")?;
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        if !(host == "sticker.ly" || host.ends_with(".sticker.ly")) {
            bail!("URL harus berasal dari sticker.ly (contoh: https://sticker.ly/s/UGB2EM).");
        }
        parsed
            .path_segments()
            .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
            .unwrap_or("")
            .to_string()
    } else {
        trimmed.to_string()
    };
    let clean: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if clean.len() < 4 || clean.len() > 24 || clean != code {
        bail!("Kode pack Sticker.ly tidak valid. Contoh: https://sticker.ly/s/UGB2EM");
    }
    Ok(clean)
}

pub fn parse_stickerly_pack_json(code: &str, body: &[u8]) -> Result<StickerPackResult> {
    let v: Value = serde_json::from_slice(body).context("Respons Sticker.ly bukan JSON valid")?;
    if let Some(err) = v.get("error") {
        let ecode = err.get("errorCode").and_then(Value::as_str).unwrap_or("");
        if ecode == "20001" {
            bail!("Pack Sticker.ly `{code}` tidak ditemukan atau bersifat privat.");
        }
        bail!("Sticker.ly menolak permintaan (kode: {ecode}).");
    }
    let result = v
        .get("result")
        .ok_or_else(|| anyhow!("Data pack Sticker.ly tidak ditemukan."))?;
    let pack_obj = result
        .get("stickers")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|s| s.get("stickerPack"))
        .unwrap_or(result);

    let name = pack_obj
        .get("name")
        .or_else(|| result.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Sticker.ly Pack")
        .to_string();
    let author = result
        .pointer("/author/name")
        .or_else(|| result.pointer("/user/userName"))
        .or_else(|| pack_obj.pointer("/user/userName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown")
        .to_string();
    let is_animated = pack_obj
        .get("isAnimated")
        .or_else(|| result.get("isAnimated"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prefix = result
        .get("resourceUrlPrefix")
        .or_else(|| pack_obj.get("resourceUrlPrefix"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            pack_obj
                .get("trayResourceUrl")
                .and_then(Value::as_str)
                .and_then(|t| t.rsplit_once('/').map(|(p, _)| format!("{p}/")))
        })
        .ok_or_else(|| anyhow!("Prefix CDN stiker tidak ditemukan pada respons Sticker.ly."))?;

    let mut stickers = Vec::new();
    if let Some(files) = pack_obj
        .get("resourceFileNames")
        .or_else(|| result.get("resourceFileNames"))
        .and_then(Value::as_array)
    {
        for f in files {
            if let Some(fname) = f.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let full = format!("{prefix}{fname}");
                if let Ok(valid) = omniget::validate_url(&full) {
                    stickers.push(valid);
                }
            }
        }
    }
    if stickers.is_empty() {
        if let Some(arr) = result.get("stickers").and_then(Value::as_array) {
            for s in arr {
                if let Some(fname) = s.get("fileName").and_then(Value::as_str) {
                    let full = format!("{prefix}{fname}");
                    if let Ok(valid) = omniget::validate_url(&full) {
                        stickers.push(valid);
                    }
                }
            }
        }
    }
    if stickers.is_empty() {
        bail!("Pack Sticker.ly `{code}` tidak memiliki file stiker yang dapat diunduh.");
    }
    Ok(StickerPackResult {
        pack_id: code.to_string(),
        name,
        author,
        is_animated,
        share_url: format!("https://sticker.ly/s/{code}"),
        tray_url: None,
        stickers,
        source: "api.sticker.ly".into(),
    })
}

pub fn parse_bing_pinterest_images(html: &str, limit: usize) -> Vec<PinterestSearchItem> {
    let decoded = html_unescape(html);
    let mut pin_items = Vec::new();
    let mut other_items = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let mut rest = decoded.as_str();
    let needle = "\"murl\":\"";
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        let Some(end) = after.find('"') else {
            break;
        };
        let candidate = after[..end].trim();
        let next_rest = &after[end + 1..];
        if let Ok(valid) = omniget::validate_url(candidate) {
            if seen.insert(valid.clone()) {
                let item = PinterestSearchItem {
                    image_url: valid.clone(),
                    title: None,
                };
                if valid.contains("pinimg.com") {
                    pin_items.push(item);
                } else {
                    other_items.push(item);
                }
            }
        }
        rest = next_rest;
    }

    if !pin_items.is_empty() {
        pin_items.truncate(limit);
        pin_items
    } else {
        other_items.truncate(limit);
        other_items
    }
}

fn extract_meta_tag(html: &str, prop: &str) -> Option<String> {
    let prop_lower = prop.to_ascii_lowercase();
    let mut rest = html;
    while let Some(idx) = rest.to_ascii_lowercase().find("<meta") {
        let after = &rest[idx..];
        let Some(end) = after.find('>') else {
            break;
        };
        let tag = &after[..=end];
        let tl = tag.to_ascii_lowercase();
        if tl.contains(&format!("property=\"{prop_lower}\""))
            || tl.contains(&format!("property='{prop_lower}'"))
            || tl.contains(&format!("name=\"{prop_lower}\""))
            || tl.contains(&format!("name='{prop_lower}'"))
        {
            for q in ['"', '\''] {
                let needle = format!("content={q}");
                if let Some(p) = tl.find(&needle) {
                    let s = p + needle.len();
                    if let Some(e) = tag[s..].find(q) {
                        let val = html_unescape(tag[s..s + e].trim());
                        if !val.is_empty() {
                            return Some(val);
                        }
                    }
                }
            }
        }
        rest = &after[end + 1..];
    }
    None
}

pub fn parse_ampreset_html(canonical_url: &str, html: &str) -> Result<AmPresetResult> {
    let title = extract_meta_tag(html, "og:title")
        .map(|t| {
            t.trim_end_matches(" - Alight Motion Project")
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Metadata preset Alight Motion tidak ditemukan pada tautan ini."))?;
    let description = extract_meta_tag(html, "og:description");
    let og_url = extract_meta_tag(html, "og:url")
        .and_then(|u| omniget::validate_url(&u).ok())
        .unwrap_or_else(|| canonical_url.to_string());
    let thumbnail_url =
        extract_meta_tag(html, "og:image").and_then(|u| omniget::validate_url(&u).ok());
    let am_version = html
        .find("amVersionString=")
        .map(|pos| {
            html[pos + "amVersionString=".len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string()
        })
        .filter(|s| !s.is_empty());
    let mut projects = Vec::new();
    if let Some(ul_pos) = html.find("id=\"project-list\"") {
        if let Some(ul_end) = html[ul_pos..].find("</ul>") {
            let mut rest = &html[ul_pos..ul_pos + ul_end];
            while let Some(li_s) = rest.find("<li") {
                let after = &rest[li_s..];
                let Some(gt) = after.find('>') else { break };
                let inner = &after[gt + 1..];
                let Some(li_e) = inner.find("</li>") else {
                    break;
                };
                let cleaned = strip_tags(&inner[..li_e]);
                if !cleaned.is_empty() {
                    projects.push(cleaned);
                }
                rest = &inner[li_e + 5..];
            }
        }
    }
    Ok(AmPresetResult {
        title,
        description,
        canonical_url: og_url,
        thumbnail_url,
        am_version,
        projects,
        source: "alightcreative.com".into(),
    })
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    html_unescape(out.trim())
}

pub fn validate_twitter_username(raw: &str) -> Result<String> {
    let cleaned = raw.trim().trim_start_matches('@').trim_end_matches('/');
    let uname = if let Some((_, tail)) = cleaned.rsplit_once('/') {
        tail.split(['?', '#']).next().unwrap_or(tail)
    } else {
        cleaned
    };
    if uname.is_empty() || uname.len() > 15 {
        bail!("Username Twitter/X harus 1–15 karakter.");
    }
    if !uname
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!("Username Twitter/X hanya boleh huruf, angka, dan underscore (_).");
    }
    Ok(uname.to_string())
}

fn twitter_api_to_profile(t: TwitterProfileApiResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if t.verified {
        fields.push(("Terverifikasi".into(), "Ya ✅".into()));
    }
    if let Some(f) = t.followers {
        fields.push(("Followers".into(), format_id_number(f)));
    }
    if let Some(f) = t.following {
        fields.push(("Following".into(), format_id_number(f)));
    }
    if let Some(tw) = t.tweets_count {
        fields.push(("Postingan".into(), format_id_number(tw)));
    }
    if let Some(loc) = t.location {
        fields.push(("Lokasi".into(), loc));
    }
    if let Some(cr) = t.created_at {
        fields.push(("Bergabung".into(), cr));
    }
    PublicProfile {
        platform_label: "Twitter / X".into(),
        display_name: t.display_name,
        username: Some(t.username),
        id: None,
        bio: t.bio,
        avatar_url: t.avatar_url,
        avatar_hd_url: t.avatar_hd_url,
        banner_url: t.banner_url,
        profile_url: Some(t.profile_url),
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: None,
    }
}

pub fn parse_fxtwitter_profile(requested_username: &str, body: &[u8]) -> Result<PublicProfile> {
    let v: Value = serde_json::from_slice(body).context("Respons FxTwitter bukan JSON valid")?;
    if v.get("code").and_then(Value::as_u64) == Some(404) {
        bail!("Akun Twitter/X @{requested_username} tidak ditemukan.");
    }
    let user = v
        .get("user")
        .ok_or_else(|| anyhow!("Profil Twitter/X @{requested_username} tidak ditemukan."))?;
    let username = user
        .get("screen_name")
        .and_then(Value::as_str)
        .unwrap_or(requested_username)
        .to_string();
    let display_name = user
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&username)
        .to_string();
    let avatar_url = user
        .get("avatar_url")
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok());
    let avatar_hd_url = avatar_url
        .as_ref()
        .map(|u| u.replace("_normal.", "_400x400."));
    let banner_url = user
        .get("banner_url")
        .and_then(Value::as_str)
        .and_then(|u| omniget::validate_url(u).ok());
    Ok(twitter_api_to_profile(TwitterProfileApiResponse {
        username: username.clone(),
        display_name,
        bio: user
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        location: user
            .get("location")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        created_at: user
            .get("joined")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        verified: user
            .pointer("/verification/verified")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        followers: user.get("followers").and_then(Value::as_u64),
        following: user.get("following").and_then(Value::as_u64),
        tweets_count: user.get("tweets").and_then(Value::as_u64),
        avatar_url,
        avatar_hd_url,
        banner_url,
        profile_url: format!("https://x.com/{username}"),
    }))
}

/// Timeout + percobaan lookup MLBB (v38): lookup dingin ~52 detik, jadi
/// satu percobaan panjang 120 detik — bukan 3x retry 50 detik yang totalnya
/// 150 detik tanpa hasil.
pub(crate) const MLBB_LOOKUP_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const MLBB_LOOKUP_MAX_ATTEMPTS: usize = 1;

/// v44: lookup Genshin/HSR sekali jalan 60 dtk (API membatasi 25 dtk di
/// server — 60 dtk cukup untuk antrean + jaringan), tanpa retry.
pub(crate) const ENKA_LOOKUP_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const ENKA_LOOKUP_MAX_ATTEMPTS: usize = 1;

fn game_api_to_profile(g: GameProfileApiResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if let Some(z) = g.zone_id {
        fields.push(("Zone ID".into(), z));
    }
    if let Some(true) = g.verified {
        fields.push(("Verified Badge".into(), "Ya ✅".into()));
    }
    if let Some(f) = g.followers {
        fields.push(("Followers".into(), format_id_number(f)));
    }
    if let Some(cr) = g.created_at {
        fields.push(("Dibuat".into(), cr));
    }
    PublicProfile {
        platform_label: g.game_label,
        display_name: g.display_name.unwrap_or_else(|| g.nickname.clone()),
        username: Some(g.nickname),
        id: Some(g.player_id),
        bio: g.bio,
        avatar_url: g.avatar_url.clone(),
        avatar_hd_url: g.avatar_url,
        banner_url: None,
        profile_url: g.profile_url,
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: None,
    }
}

/// Konversi respons `GET /v1/stalk/mlbb` ke kartu profil (v38): nickname,
/// Zone ID, Verified badge, plus rank/level bila ada isinya. Field yang
/// `None` tidak pernah ditampilkan sebagai 0/kosong.
fn mlbb_to_profile(m: MlbbProfileResponse) -> PublicProfile {
    let mut fields = Vec::new();
    fields.push(("Zone ID".into(), m.server_id.clone()));
    if let Some(true) = m.verified {
        fields.push(("Verified Badge".into(), "Ya ✅".into()));
    }
    if let Some(ref r) = m.rank_current {
        fields.push(("Rank".into(), r.clone()));
    }
    if let Some(l) = m.level {
        fields.push(("Level".into(), l.to_string()));
    }
    PublicProfile {
        platform_label: "Mobile Legends".into(),
        display_name: m.nickname.clone(),
        username: Some(m.nickname),
        id: Some(m.game_id),
        bio: None,
        avatar_url: m.avatar_url.clone(),
        avatar_hd_url: m.avatar_url,
        banner_url: None,
        profile_url: None,
        is_private: false,
        fields,
        media_items: Vec::new(),
        // v39: sumber lookup dasar dibawa ke tombol "🎒 Lihat skin".
        ml_source: Some(m.source.to_string()),
        media_note: None,
    }
}

/// UID Genshin (v44): tepat 9 digit angka — sama dengan aturan API
/// (`validate_enka_uid`).
pub fn validate_genshin_uid(raw: &str) -> Result<String> {
    let uid = raw.trim();
    if uid.len() != 9 || !uid.bytes().all(|b| b.is_ascii_digit()) {
        bail!("UID Genshin harus berupa 9 digit angka.");
    }
    Ok(uid.to_string())
}

/// UID HSR (v44): 9 digit angka diawali 8 (Asia), 6 (Amerika), atau
/// 7 (Eropa) — sama dengan aturan API (`validate_hsr_uid`).
pub fn validate_hsr_uid(raw: &str) -> Result<String> {
    let uid = validate_genshin_uid(raw)?;
    if !matches!(uid.as_bytes()[0], b'6' | b'7' | b'8') {
        bail!("UID HSR harus diawali 8 (Asia), 6 (Amerika), atau 7 (Eropa).");
    }
    Ok(uid)
}

/// Konversi respons `GET /v1/game/genshin` ke kartu profil (v44): nickname,
/// level, world level, achievements, Spiral Abyss, dan maks 8 karakter
/// yang dipajang (ID karakter apa adanya — API tidak memetakan nama).
/// Field yang `None` tidak pernah ditampilkan sebagai 0/kosong.
fn genshin_to_profile(p: GenshinProfileResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if let Some(l) = p.level {
        fields.push(("Level".into(), l.to_string()));
    }
    if let Some(w) = p.world_level {
        fields.push(("World Level".into(), w.to_string()));
    }
    if let Some(a) = p.achievements {
        fields.push(("Achievements".into(), a.to_string()));
    }
    if let (Some(f), Some(l), Some(s)) = (p.abyss_floor, p.abyss_level, p.abyss_stars) {
        fields.push(("Spiral Abyss".into(), format!("Lantai {f}-{l} ({s}★)")));
    }
    if !p.characters.is_empty() {
        let list: Vec<String> = p
            .characters
            .iter()
            .take(8)
            .map(|c| match c.level {
                Some(l) => format!("#{} Lv {l}", c.avatar_id),
                None => format!("#{}", c.avatar_id),
            })
            .collect();
        fields.push((
            format!("Karakter dipajang ({})", p.characters.len()),
            list.join(", "),
        ));
    }
    PublicProfile {
        platform_label: "Genshin Impact".into(),
        display_name: p.nickname.clone(),
        username: Some(p.nickname),
        id: Some(p.uid),
        bio: None,
        avatar_url: None,
        avatar_hd_url: None,
        banner_url: None,
        profile_url: None,
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: None,
    }
}

/// Konversi respons `GET /v1/game/hsr` ke kartu profil (v44): nickname,
/// level, world level, achievements, dan maks 8 karakter yang dipajang
/// (ID karakter apa adanya + Eidolon + level Light Cone bila ada).
/// Field yang `None` tidak pernah ditampilkan sebagai 0/kosong.
fn hsr_to_profile(p: HsrProfileResponse) -> PublicProfile {
    let mut fields = Vec::new();
    if let Some(l) = p.level {
        fields.push(("Level".into(), l.to_string()));
    }
    if let Some(w) = p.world_level {
        fields.push(("World Level".into(), w.to_string()));
    }
    if let Some(a) = p.achievements {
        fields.push(("Achievements".into(), a.to_string()));
    }
    if !p.characters.is_empty() {
        let list: Vec<String> = p
            .characters
            .iter()
            .take(8)
            .map(|c| {
                let mut s = match c.level {
                    Some(l) => format!("#{} Lv {l}", c.avatar_id),
                    None => format!("#{}", c.avatar_id),
                };
                if let Some(e) = c.eidolon {
                    s.push_str(&format!(" E{e}"));
                }
                if let Some(lc) = &c.light_cone {
                    if let Some(l) = lc.level {
                        s.push_str(&format!(" LC Lv {l}"));
                    }
                }
                s
            })
            .collect();
        fields.push((
            format!("Karakter dipajang ({})", p.characters.len()),
            list.join(", "),
        ));
    }
    PublicProfile {
        platform_label: "Honkai: Star Rail".into(),
        display_name: p.nickname.clone(),
        username: Some(p.nickname),
        id: Some(p.uid),
        bio: None,
        avatar_url: None,
        avatar_hd_url: None,
        banner_url: None,
        profile_url: None,
        is_private: false,
        fields,
        media_items: Vec::new(),
        ml_source: None,
        media_note: None,
    }
}

pub fn parse_codashop_nickname(body: &[u8]) -> Result<String> {
    let v: Value = serde_json::from_slice(body).context("Respons Codashop bukan JSON valid")?;
    if !v.get("success").and_then(Value::as_bool).unwrap_or(false) {
        let err_msg = v
            .get("errorMsg")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let lower = err_msg.to_ascii_lowercase();
        if lower.contains("wrong player")
            || lower.contains("role_null")
            || lower.contains("not found")
            || lower.contains("invalid")
        {
            bail!("ID pemain tidak ditemukan di server game.");
        }
        if !err_msg.is_empty() {
            bail!("Server lookup game menolak permintaan: {err_msg}");
        }
        bail!("ID pemain tidak ditemukan atau tidak valid.");
    }
    let raw = v
        .pointer("/confirmationFields/username")
        .or_else(|| v.pointer("/confirmationFields/roles/0/role"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Nickname pemain tidak ditemukan."))?;
    Ok(percent_decode_plus(raw))
}

fn percent_decode_plus(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ============================================================================
// v45: Validator & parser murni untuk 10 endpoint API v1.31
// ============================================================================

const MAX_V131_DECODED_BYTES: usize = 10 * 1024 * 1024;

pub fn validate_v131_text(raw: &str, name: &str, max: usize) -> Result<String> {
    let v = raw.trim();
    if v.is_empty() {
        bail!("Parameter '{name}' wajib diisi.");
    }
    if v.chars().count() > max {
        bail!("Parameter '{name}' maksimal {max} karakter.");
    }
    Ok(v.to_string())
}

pub fn validate_v131_http_url(raw: &str, name: &str) -> Result<String> {
    let clean = omniget::validate_url(raw)
        .map_err(|_| anyhow!("Parameter '{name}' harus berupa tautan http/https yang valid."))?;
    let parsed = Url::parse(&clean)
        .map_err(|_| anyhow!("Parameter '{name}' harus berupa tautan http/https yang valid."))?;
    let host = parsed.host_str().unwrap_or("");
    if host.is_empty() {
        bail!("Parameter '{name}' harus berupa tautan dengan domain yang valid.");
    }
    if crate::ssrf::is_forbidden_literal_host(host) {
        bail!("Tautan ke alamat lokal atau jaringan privat ditolak.");
    }
    Ok(clean)
}

pub fn is_instagram_post_url(raw: &str) -> bool {
    validate_instagram_post_url(raw).is_ok()
}

/// Cerminan aturan API `v131.rs::validate_instagram_url`: http/https + host
/// `instagram.com` + path non-kosong (`/p/...`, `/reel/...`, `/tv/...`, `/stories/...`).
pub fn validate_instagram_post_url(raw: &str) -> Result<String> {
    let clean = validate_v131_http_url(raw, "url")?;
    let parsed = Url::parse(&clean)?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "instagram.com" || host.ends_with(".instagram.com")) {
        bail!("Tautan harus berasal dari instagram.com.");
    }
    let path = parsed.path().trim_matches('/');
    if path.is_empty() {
        bail!("Tautan harus mengarah ke postingan atau reel Instagram (…/p/…, /reel/…).");
    }
    Ok(clean)
}

/// Deteksi apakah masukan `/sticker` adalah paket stiker Telegram:
/// `t.me/addstickers/<nama>`, `telegram.me/addstickers/<nama>`,
/// `telegram.dog/addstickers/<nama>`, atau awalan `tg:<nama>` / `telegram:<nama>`.
pub fn extract_telegram_sticker_pack(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["tg:", "telegram:"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let name = trimmed[prefix.len()..].trim();
            if !rest.trim().is_empty() && name.chars().count() <= 200 {
                return Some(name.to_string());
            }
            return None;
        }
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else if lower.starts_with("t.me/")
        || lower.starts_with("telegram.me/")
        || lower.starts_with("telegram.dog/")
    {
        format!("https://{trimmed}")
    } else {
        return None;
    };
    let parsed = Url::parse(&candidate).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !matches!(host.as_str(), "t.me" | "telegram.me" | "telegram.dog") {
        return None;
    }
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2 && segs[0].eq_ignore_ascii_case("addstickers") {
        let pack = segs[1].trim();
        if !pack.is_empty()
            && pack.len() <= 128
            && pack.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Some(format!("https://t.me/addstickers/{pack}"));
        }
    }
    None
}

/// Cerminan aturan API `v131.rs::validate_image_url`: http/https; menolak
/// ekstensi segmen akhir yang jelas bukan gambar (mis. `.pdf`, `.txt`).
pub fn validate_v131_image_url(raw: &str) -> Result<String> {
    let clean = validate_v131_http_url(raw, "url")?;
    let path = Url::parse(&clean)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    let last = path.rsplit('/').next().unwrap_or("");
    if let Some((_, ext)) = last.rsplit_once('.') {
        if !matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "gif") {
            bail!(
                "URL harus mengarah ke gambar publik (format png/jpg/jpeg/webp/gif; ekstensi '.{ext}' tidak didukung)."
            );
        }
    }
    Ok(clean)
}

/// Cerminan aturan API `v131.rs::validate_lua_file_url`: http/https + path
/// berakhiran `.lua`.
pub fn validate_lua_file_url(raw: &str) -> Result<String> {
    let clean = validate_v131_http_url(raw, "url")?;
    let path = Url::parse(&clean)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    if !path.ends_with(".lua") {
        bail!("URL harus mengarah langsung ke berkas .lua publik (berakhiran .lua).");
    }
    Ok(clean)
}

/// Cerminan aturan API `v131.rs::validate_timpateks_text`: wajib mengandung
/// pemisah `|` dengan teks atas dan bawah terisi (maks 200 karakter).
pub fn validate_timpateks_text(raw: &str) -> Result<String> {
    let text = validate_v131_text(raw, "text", 200)?;
    let mut parts = text.split('|');
    let top = parts.next().unwrap_or("").trim();
    let bottom = parts.next().unwrap_or("").trim();
    if top.is_empty() || bottom.is_empty() {
        bail!("Teks wajib memakai format teksAtas|teksBawah (contoh: HALO|DUNIA).");
    }
    Ok(text)
}

fn v131_inner(v: &Value) -> &Value {
    v.get("result")
        .or_else(|| v.get("data"))
        .filter(|r| !r.is_null())
        .unwrap_or(v)
}

fn non_empty_val_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn looks_like_http_url(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

fn decode_data_uri(raw: &str) -> Option<(Vec<u8>, String)> {
    let rest = raw.trim().strip_prefix("data:")?;
    let (meta, b64) = rest.split_once(";base64,")?;
    if b64.len() > (MAX_V131_DECODED_BYTES / 3 + 1) * 4 + 64 {
        return None;
    }
    let clean_b64: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(clean_b64.as_bytes())
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_V131_DECODED_BYTES {
        return None;
    }
    let mime = meta
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ext = match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "audio/ogg" | "application/ogg" => "ogg",
        "audio/mpeg" | "audio/mp3" => "mp3",
        _ => sniff_media_ext(&bytes).unwrap_or("bin"),
    };
    Some((bytes, ext.to_string()))
}

fn sniff_media_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == PNG_MAGIC {
        Some("png")
    } else if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        Some("jpg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        Some("ogg")
    } else {
        None
    }
}

fn decode_raw_or_data_uri(raw: &str, expected_ext: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || looks_like_http_url(trimmed) {
        return None;
    }
    if let Some((bytes, _)) = decode_data_uri(trimmed) {
        return Some(bytes);
    }
    if trimmed.len() < 16 || trimmed.len() > (MAX_V131_DECODED_BYTES / 3 + 1) * 4 + 64 {
        return None;
    }
    let clean: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(clean.as_bytes())
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_V131_DECODED_BYTES {
        return None;
    }
    // Terima bila magic bytes cocok atau untuk audio ogg/opus umum.
    match expected_ext {
        "webp" if sniff_media_ext(&bytes) == Some("webp") => Some(bytes),
        "ogg" if sniff_media_ext(&bytes) == Some("ogg") => Some(bytes),
        _ => None,
    }
}

pub fn parse_instagram_v131_result(v: &Value) -> Result<InstagramV131Result> {
    let r = v131_inner(v);
    let title = non_empty_val_str(r.get("title")).or_else(|| non_empty_val_str(r.get("caption")));
    let mut medias: Vec<InstagramMediaItem> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let push_item = |medias: &mut Vec<InstagramMediaItem>,
                     seen: &mut std::collections::HashSet<String>,
                     url: &str,
                     kind_hint: Option<&str>| {
        let u = url.trim();
        if !looks_like_http_url(u) || medias.len() >= 10 || !seen.insert(u.to_string()) {
            return;
        }
        let kind_lower = kind_hint.unwrap_or("").to_ascii_lowercase();
        let url_lower = u.to_ascii_lowercase();
        let is_video = kind_lower.contains("video")
            || kind_lower.contains("mp4")
            || url_lower.contains(".mp4");
        medias.push(InstagramMediaItem {
            url: u.to_string(),
            is_video,
        });
    };

    let arrays = [
        r.get("medias").and_then(Value::as_array),
        r.get("media").and_then(Value::as_array),
        r.get("items").and_then(Value::as_array),
        r.as_array(),
    ];
    for arr in arrays.into_iter().flatten() {
        for item in arr {
            if let Some(u) = item.as_str() {
                push_item(&mut medias, &mut seen, u, None);
            } else if let Some(u) = non_empty_val_str(item.get("url"))
                .or_else(|| non_empty_val_str(item.get("download_url")))
                .or_else(|| non_empty_val_str(item.get("video_url")))
                .or_else(|| non_empty_val_str(item.get("image_url")))
            {
                let kind = item
                    .get("type")
                    .or_else(|| item.get("media_type"))
                    .and_then(Value::as_str);
                push_item(&mut medias, &mut seen, &u, kind);
            }
        }
    }
    if medias.is_empty() {
        for (key, kind) in [
            ("video_url", Some("video")),
            ("url", None),
            ("download_url", None),
            ("image_url", Some("image")),
        ] {
            if let Some(u) = non_empty_val_str(r.get(key)) {
                push_item(&mut medias, &mut seen, &u, kind);
            }
        }
    }
    if medias.is_empty() {
        bail!("Media postingan Instagram tidak ditemukan.");
    }
    Ok(InstagramV131Result { title, medias })
}

pub fn parse_telegram_sticker_v131_result(pack: &str, v: &Value) -> Result<StickerPackResult> {
    let r = v131_inner(v);
    let title = non_empty_val_str(r.get("title"))
        .or_else(|| non_empty_val_str(r.get("name")))
        .unwrap_or_else(|| pack.to_string());
    let pack_type = non_empty_val_str(r.get("type")).unwrap_or_default();
    let is_animated = r
        .get("is_animated")
        .or_else(|| r.get("isAnimated"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            let tl = pack_type.to_ascii_lowercase();
            tl.contains("anim") || tl.contains("video")
        });

    let mut stickers = Vec::new();
    let arr = r
        .get("stickers")
        .or_else(|| r.get("items"))
        .and_then(Value::as_array)
        .or_else(|| r.as_array());
    if let Some(items) = arr {
        for item in items {
            if stickers.len() >= 50 {
                break;
            }
            let url = if let Some(s) = item.as_str() {
                Some(s.trim().to_string())
            } else {
                non_empty_val_str(item.get("url"))
                    .or_else(|| non_empty_val_str(item.get("sticker_url")))
                    .or_else(|| non_empty_val_str(item.get("image")))
            };
            if let Some(u) = url.filter(|u| looks_like_http_url(u)) {
                stickers.push(u);
            }
        }
    }
    if stickers.is_empty() {
        bail!("Paket stiker Telegram tidak ditemukan atau kosong.");
    }
    let clean_id: String = pack
        .rsplit('/')
        .next()
        .unwrap_or(pack)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(32)
        .collect();
    let pack_id = if clean_id.is_empty() {
        "tgpack".to_string()
    } else {
        clean_id
    };
    let share_url = if looks_like_http_url(pack) {
        pack.to_string()
    } else {
        format!("https://t.me/addstickers/{pack_id}")
    };
    Ok(StickerPackResult {
        pack_id,
        name: title,
        author: "Telegram".to_string(),
        is_animated,
        share_url,
        tray_url: None,
        stickers,
        source: "api".to_string(),
    })
}

pub fn parse_v131_image_result(v: &Value) -> Result<V131ImageOutput> {
    let r = v131_inner(v);
    let width = r.get("width").and_then(Value::as_u64);
    let height = r.get("height").and_then(Value::as_u64);
    let scale = r.get("scale").and_then(Value::as_u64);

    if let Some(s) = r.as_str() {
        if let Some((bytes, ext)) = decode_data_uri(s) {
            return Ok(V131ImageOutput::DataUri { bytes, ext });
        }
        if looks_like_http_url(s) {
            return Ok(V131ImageOutput::Url {
                url: s.trim().to_string(),
                width,
                height,
                scale,
            });
        }
    }
    for key in ["image", "url", "download_url", "output", "result"] {
        if let Some(s) = non_empty_val_str(r.get(key)) {
            if let Some((bytes, ext)) = decode_data_uri(&s) {
                return Ok(V131ImageOutput::DataUri { bytes, ext });
            }
            if looks_like_http_url(&s) {
                return Ok(V131ImageOutput::Url {
                    url: s,
                    width,
                    height,
                    scale,
                });
            }
        }
    }
    bail!("Server tidak mengembalikan gambar hasil yang valid.");
}

pub fn parse_cek_aislop_result(requested_url: &str, v: &Value) -> Result<CekAiSlopResult> {
    let r = v131_inner(v);
    let url = non_empty_val_str(r.get("url")).unwrap_or_else(|| requested_url.to_string());
    let title = non_empty_val_str(r.get("title"));
    let score_text = ["ai_score", "score", "aiScore", "slop_score", "slopScore"]
        .iter()
        .find_map(|k| {
            r.get(*k).and_then(|val| match val {
                Value::Number(n) => Some(n.to_string()),
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                _ => None,
            })
        });
    let verdict = [
        "verdict",
        "label",
        "classification",
        "summary",
        "status_text",
    ]
    .iter()
    .find_map(|k| non_empty_val_str(r.get(*k)));
    let mut details = Vec::new();
    if let Some(map) = r.as_object() {
        for (k, val) in map {
            if matches!(
                k.as_str(),
                "url"
                    | "title"
                    | "ai_score"
                    | "score"
                    | "aiScore"
                    | "slop_score"
                    | "slopScore"
                    | "verdict"
                    | "label"
                    | "classification"
                    | "summary"
                    | "status_text"
                    | "status"
            ) {
                continue;
            }
            if details.len() >= 6 {
                break;
            }
            match val {
                Value::String(s) if !s.trim().is_empty() => {
                    let clip: String = s.trim().chars().take(180).collect();
                    details.push(format!("{k}: {clip}"));
                }
                Value::Number(n) => details.push(format!("{k}: {n}")),
                Value::Bool(b) => details.push(format!("{k}: {b}")),
                _ => {}
            }
        }
    }
    if score_text.is_none() && verdict.is_none() && title.is_none() && details.is_empty() {
        bail!("Hasil analisis halaman tidak tersedia.");
    }
    Ok(CekAiSlopResult {
        url,
        title,
        score_text,
        verdict,
        details,
    })
}

pub fn parse_google_search_result(v: &Value) -> Result<GoogleSearchResult> {
    let r = v131_inner(v);
    let summary = ["summary", "ai_overview", "aiOverview", "answer"]
        .iter()
        .find_map(|k| non_empty_val_str(r.get(*k)));
    let mut items = Vec::new();
    let arr = r
        .get("results")
        .or_else(|| r.get("organic"))
        .or_else(|| r.get("items"))
        .or_else(|| r.get("links"))
        .and_then(Value::as_array)
        .or_else(|| r.as_array());
    if let Some(list) = arr {
        for it in list {
            if items.len() >= 8 {
                break;
            }
            let url = non_empty_val_str(it.get("url"))
                .or_else(|| non_empty_val_str(it.get("link")))
                .filter(|u| looks_like_http_url(u));
            let title =
                non_empty_val_str(it.get("title")).or_else(|| non_empty_val_str(it.get("name")));
            if let (Some(title), Some(url)) = (title, url) {
                let snippet = non_empty_val_str(it.get("snippet"))
                    .or_else(|| non_empty_val_str(it.get("description")));
                items.push(GoogleSearchItem {
                    title,
                    url,
                    snippet,
                });
            }
        }
    }
    if summary.is_none() && items.is_empty() {
        bail!("Tidak ada hasil pencarian untuk kata kunci tersebut.");
    }
    Ok(GoogleSearchResult { summary, items })
}

pub fn parse_obfuscate_lua_result(v: &Value) -> Result<ObfuscateLuaOutput> {
    let r = v131_inner(v);
    if let Some(s) = r.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if looks_like_http_url(s) {
            return Ok(ObfuscateLuaOutput::Url(s.to_string()));
        }
        return Ok(ObfuscateLuaOutput::Code(s.to_string()));
    }
    for key in ["code", "output", "obfuscated", "script", "result"] {
        if let Some(s) = non_empty_val_str(r.get(key)) {
            if looks_like_http_url(&s) {
                return Ok(ObfuscateLuaOutput::Url(s));
            }
            return Ok(ObfuscateLuaOutput::Code(s));
        }
    }
    for key in ["url", "download_url", "file_url"] {
        if let Some(u) = non_empty_val_str(r.get(key)).filter(|u| looks_like_http_url(u)) {
            return Ok(ObfuscateLuaOutput::Url(u));
        }
    }
    bail!("Server tidak mengembalikan hasil obfuscate Lua yang valid.");
}

pub fn parse_audiosticker_result(v: &Value) -> Result<AudioStickerOutput> {
    let r = v131_inner(v);
    let mut sticker_bytes = None;
    let mut sticker_url = None;
    for key in [
        "webp",
        "sticker",
        "sticker_base64",
        "stickerBase64",
        "image",
        "url",
        "sticker_url",
        "webp_url",
        "stickerUrl",
    ] {
        if let Some(s) = non_empty_val_str(r.get(key)) {
            if sticker_bytes.is_none() {
                if let Some(b) = decode_raw_or_data_uri(&s, "webp") {
                    sticker_bytes = Some(b);
                    continue;
                }
            }
            if sticker_url.is_none() && looks_like_http_url(&s) {
                sticker_url = Some(s);
            }
        }
    }
    let mut audio_bytes = None;
    let mut audio_url = None;
    for key in [
        "ogg",
        "audio",
        "audio_base64",
        "audioBase64",
        "voice",
        "audio_url",
        "ogg_url",
        "audioUrl",
    ] {
        if let Some(s) = non_empty_val_str(r.get(key)) {
            if audio_bytes.is_none() {
                if let Some(b) = decode_raw_or_data_uri(&s, "ogg") {
                    audio_bytes = Some(b);
                    continue;
                }
            }
            if audio_url.is_none() && looks_like_http_url(&s) {
                audio_url = Some(s);
            }
        }
    }
    if sticker_bytes.is_none()
        && sticker_url.is_none()
        && audio_bytes.is_none()
        && audio_url.is_none()
    {
        bail!("Server tidak mengembalikan berkas stiker atau audio yang valid.");
    }
    let is_animated = r
        .get("isAnimated")
        .or_else(|| r.get("is_animated"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let seconds = r.get("seconds").and_then(Value::as_u64);
    let pack = non_empty_val_str(r.get("pack"));
    let author = non_empty_val_str(r.get("author"));
    Ok(AudioStickerOutput {
        sticker_bytes,
        sticker_url,
        audio_bytes,
        audio_url,
        is_animated,
        seconds,
        pack,
        author,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_v14_server(key: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let key = key.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let expected_auth =
                        format!("authorization: bearer {}", key.to_ascii_lowercase());
                    let authed = req
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with(&expected_auth));
                    let (status, body) = if !authed {
                        (
                            401,
                            r#"{"error":{"code":"unauthorized","message":"bad key"}}"#.to_string(),
                        )
                    } else if first.starts_with("GET /v1/lyrics?") {
                        (200, r#"{"items":[{"track_name":"Faded","artist_name":"Alan Walker","album_name":"Faded","duration_seconds":213,"instrumental":false,"plain_lyrics":"You were the shadow"}],"source":"lrclib.net"}"#.to_string())
                    } else if first.starts_with("GET /v1/sfx?") {
                        (200, r#"{"items":[{"title":"Bruh","audio_url":"https://www.myinstants.com/media/sounds/bruh.mp3","page_url":null}],"source":"myinstants.com"}"#.to_string())
                    } else if first.starts_with("GET /v1/qr?") {
                        (404, r#"{"error":{"code":"not_found","message":"Endpoint tidak ditemukan."}}"#.to_string())
                    } else if first.starts_with("GET /v1/stalk/twitter?") {
                        (200, r#"{"username":"github","display_name":"GitHub","bio":"Dev","location":"SF","created_at":"2008","verified":true,"followers":2700000,"following":335,"tweets_count":11120,"avatar_url":"https://pbs.twimg.com/a.jpg","avatar_hd_url":"https://pbs.twimg.com/a_400x400.jpg","banner_url":null,"profile_url":"https://x.com/github"}"#.to_string())
                    } else if first.starts_with("GET /v1/stalk/game?") {
                        (200, r#"{"game_label":"Roblox","player_id":"1","zone_id":null,"nickname":"Roblox","display_name":"Roblox","verified":true,"created_at":"2006-02-27","followers":100,"bio":"Official","avatar_url":null,"profile_url":"https://www.roblox.com/users/1/profile"}"#.to_string())
                    } else if first.starts_with("GET /v1/stalk/mlbb?") {
                        // v38: game_id khusus untuk skenario error — 00000000
                        // tidak ditemukan (404 player_not_found), 99999999
                        // server game tidak merespons (502 upstream_error).
                        if first.contains("game_id=00000000") {
                            (
                                404,
                                r#"{"error":{"code":"player_not_found","message":"Akun MLBB tidak ditemukan. Periksa game_id dan server_id."}}"#.to_string(),
                            )
                        } else if first.contains("game_id=99999999") {
                            (
                                502,
                                r#"{"error":{"code":"upstream_error","message":"Moonton servers are not responding to guest login. Try again in a few seconds."}}"#.to_string(),
                            )
                        } else {
                            // v37 no. 153: Stalker menjawab, daftar skin + valuasi terisi.
                            (200, r#"{"platform":"mlbb","game_id":"12345678","server_id":"2001","nickname":"Pro Gamer","rank_current":"Mythical Glory","level":30,"winrate":"56.32%","skins_total":3,"skins":[{"name":"Collector Skin","rarity":"Collector","series":"Collector"},{"name":"Epic Skin","rarity":"Epic","series":null},{"name":"Elite Skin","rarity":"Elite","series":"S.A.B.E.R."}],"skins_valuation":{"estimated_diamonds":12999,"topup_value_idr_min":1500000,"topup_value_idr_max":2100000},"hero_stats":[],"match_history":[],"first_recharge":[],"checked_at":"2026-12-05T02:00:00+07:00","cached":false,"source":"mlbb-stalker"}"#.to_string())
                        }
                    } else if first.starts_with("GET /v1/stalk/roblox?") {
                        // v37 no. 154: inventory privat (403 upstream) — penanda terisi.
                        (200, r#"{"platform":"roblox","user_id":1,"username":"builderman","display_name":"builderman","description":"Official account","created_at":"2006-02-27T00:00:00Z","is_banned":false,"has_verified_badge":true,"previous_usernames":["Builder","builderman2"],"presence":{"presence_type":2,"presence_label":"in_game","last_location":"Baseplate"},"friends_count":200,"followers_count":1000000,"followings_count":5,"groups":[{"id":7,"name":"Roblox","member_count":5000000,"role_name":"Owner","role_rank":255}],"primary_group":null,"avatar":null,"currently_wearing":[],"outfits":[],"thumbnails":{"headshot":"https://tr.rbxcdn.com/headshot.png","bust":null,"full_body":"https://tr.rbxcdn.com/fullbody.png"},"games_created":[{"id":123,"name":"Baseplate","visits":100000,"playing":50}],"favorite_games":[],"inventory":[],"inventory_private":true,"collectibles":[{"name":"Dominus","recent_average_price":500000}],"game_passes":[{"id":9,"name":"VIP","price":100,"is_for_sale":true}],"checked_at":"2026-12-05T02:00:00+07:00","cached":false,"source":"roblox"}"#.to_string())
                    } else if first.starts_with("POST /v1/tempmail/create") {
                        let req_body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                        if req_body.contains(r#""domain":"tiiezhu.web.id""#) {
                            (200, r#"{"address":"b1c2d3e4f5a60718@tiiezhu.web.id","provider":"cloudflare","expires_at_wib":"2026-12-10T19:00:00+07:00","mailbox_token":"tm_22222222-3333-4444-5555-666666666666.abcdef0123456789"}"#.to_string())
                        } else {
                            (200, r#"{"address":"a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id","provider":"cloudflare","expires_at_wib":"2026-12-10T19:00:00+07:00","mailbox_token":"tm_11111111-2222-3333-4444-555555555555.abcdef0123456789"}"#.to_string())
                        }
                    } else if first.starts_with("GET /v1/tempmail/inbox?") {
                        // v46 / API v1.32.0: token salah → 404 mailbox_not_found, rate limit → 429.
                        if first.contains("mailbox_token=tm_salah") {
                            (404, r#"{"error":{"code":"mailbox_not_found","message":"Mailbox tidak ditemukan."}}"#.to_string())
                        } else if first.contains("mailbox_token=tm_limit") {
                            (429, r#"{"error":{"code":"tempmail_rate_limit_exceeded","message":"Batas tercapai."}}"#.to_string())
                        } else {
                            (200, r#"{"address":"a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id","provider":"cloudflare","expires_at_wib":"2026-12-10T19:00:00+07:00","messages":[{"id":"msg-1","from":"noreply@example.com","subject":"Kode verifikasi","date":"2026-12-07T12:00:00+00:00","seen":false,"snippet":"Kode verifikasi Anda adalah 482913.","otp":"482913","verification_links":["https://example.com/verify?token=abc"]},{"id":"msg-2","from":"promo@example.com","subject":"Promo akhir tahun","date":"2026-12-07T11:00:00+00:00","seen":true,"snippet":"Diskon besar-besaran!","otp":null,"verification_links":[]}],"cached":false}"#.to_string())
                        }
                    } else if first.starts_with("DELETE /v1/tempmail/mailbox?") {
                        // v46 / API v1.32.0: hapus mailbox; token tidak ada → 404 mailbox_not_found.
                        if first.contains("mailbox_token=tm_salah") {
                            (404, r#"{"error":{"code":"mailbox_not_found","message":"Mailbox tidak ditemukan."}}"#.to_string())
                        } else {
                            (200, r#"{"deleted":true,"address":"a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id","provider":"cloudflare"}"#.to_string())
                        }
                    } else {
                        (404, r#"{"error":{"code":"not_found","message":"Endpoint tidak ditemukan."}}"#.to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn client_calls_v14_endpoints_and_falls_back_on_404_not_found() {
        let key = "tz_test_v14clientkey0123456789abcd";
        let (base, srv) = spawn_mock_v14_server(key.into()).await;
        let client = TiiezhuApiClient::new(
            Some(base),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        let lrc = client.search_lyrics("faded", &cancel).await.unwrap();
        assert_eq!(lrc.items[0].track_name, "Faded");

        let sfx = client.search_sfx("bruh", &cancel).await.unwrap();
        assert_eq!(sfx.items[0].title, "Bruh");

        // Server returns 404 not_found for /v1/qr (simulating v1.3 server) -> falls back to local QR!
        let qr = client
            .generate_qr("https://example.com", &cancel)
            .await
            .unwrap();
        assert_eq!(qr.source, "lokal");
        assert!(qr.png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));

        let tw = client.stalk_twitter("github", &cancel).await.unwrap();
        assert_eq!(tw.display_name, "GitHub");

        let gm = client
            .stalk_game(GamePlatform::Roblox, "Roblox", &cancel)
            .await
            .unwrap();
        assert_eq!(gm.display_name, "Roblox");

        // v37 no. 153: /v1/stalk/mlbb — Stalker, daftar skin + valuasi terisi.
        let ml = client
            .stalk_mlbb("12345678", "2001", true, &cancel)
            .await
            .unwrap();
        assert_eq!(ml.nickname, "Pro Gamer");
        assert_eq!(ml.source, "mlbb-stalker");
        let skins = ml.skins.expect("skins Stalker harus terisi");
        assert_eq!(skins.len(), 3);
        assert_eq!(skins[0].rarity.as_deref(), Some("Collector"));
        assert_eq!(skins[1].series, None);
        let val = ml.skins_valuation.expect("valuasi Stalker harus terisi");
        assert_eq!(val.estimated_diamonds, Some(12999));
        assert_eq!(val.topup_value_idr_min, Some(1_500_000));

        // v37 no. 154: /v1/stalk/roblox — inventory privat ditandai, bukan kosong.
        let rb = client.stalk_roblox("builderman", &cancel).await.unwrap();
        assert_eq!(rb.username, "builderman");
        assert!(rb.inventory_private);
        assert!(rb.inventory.is_empty());
        assert_eq!(rb.previous_usernames.len(), 2);
        assert_eq!(rb.groups[0].role_name.as_deref(), Some("Owner"));
        assert_eq!(rb.games_created[0].name.as_deref(), Some("Baseplate"));
        assert_eq!(
            rb.thumbnails.full_body.as_deref(),
            Some("https://tr.rbxcdn.com/fullbody.png")
        );

        srv.abort();
    }

    #[tokio::test]
    async fn stalk_mlbb_and_roblox_reject_invalid_input_before_network() {
        let client = TiiezhuApiClient::new(
            Some("http://127.0.0.1:1".into()),
            Some("tz_test_invalid".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        // MLBB: game_id 6 digit & server_id 6 digit ditolak sebelum request.
        assert!(client
            .stalk_mlbb("123456", "2001", true, &cancel)
            .await
            .is_err());
        assert!(client
            .stalk_mlbb("12345678", "200100", true, &cancel)
            .await
            .is_err());
        assert!(client
            .stalk_mlbb("12ab5678", "2001", true, &cancel)
            .await
            .is_err());
        // Roblox: underscore di ujung & terlalu pendek ditolak sebelum request.
        assert!(client.stalk_roblox("_builderman", &cancel).await.is_err());
        assert!(client.stalk_roblox("builderman_", &cancel).await.is_err());
        assert!(client.stalk_roblox("ab", &cancel).await.is_err());
        assert!(client.stalk_roblox("bad name", &cancel).await.is_err());
    }

    // --- v41: temp mail (API no. 132-134) ---------------------------

    #[tokio::test]
    async fn client_tempmail_create_inbox_delete_v41() {
        let key = "tz_test_v14clientkey0123456789abcd";
        let (base, srv) = spawn_mock_v14_server(key.into()).await;
        let client = TiiezhuApiClient::new(
            Some(base),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        // 132 / v1.32.0 + v1.33.14: default domain (tanpa domain) dan domain kedua (@tiiezhu.web.id).
        let created = client.create_tempmail(None, &cancel).await.unwrap();
        assert_eq!(created.address, "a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id");
        assert_eq!(created.provider, "cloudflare");
        assert_eq!(created.expires_at_wib, "2026-12-10T19:00:00+07:00");
        assert!(created.mailbox_token.starts_with("tm_"));

        let created_alt = client
            .create_tempmail(Some("tiiezhu.web.id"), &cancel)
            .await
            .unwrap();
        assert_eq!(created_alt.address, "b1c2d3e4f5a60718@tiiezhu.web.id");
        assert!(created_alt.mailbox_token.starts_with("tm_"));

        // 133: inbox — OTP + tautan verifikasi diekstrak server-side.
        let inbox = client
            .get_tempmail_inbox(&created.address, &created.mailbox_token, &cancel)
            .await
            .unwrap();
        assert_eq!(inbox.provider, "cloudflare");
        assert_eq!(inbox.expires_at_wib, "2026-12-10T19:00:00+07:00");
        assert!(!inbox.cached);
        assert_eq!(inbox.messages.len(), 2);
        assert_eq!(inbox.messages[0].otp.as_deref(), Some("482913"));
        assert_eq!(
            inbox.messages[0].verification_links,
            vec!["https://example.com/verify?token=abc".to_string()]
        );
        assert_eq!(inbox.messages[1].otp, None);
        assert!(inbox.messages[1].verification_links.is_empty());

        // 133: token salah → 404 mailbox_not_found (bukan pesan sukses kosong).
        let err = client
            .get_tempmail_inbox(&created.address, "tm_salah", &cancel)
            .await
            .expect_err("token salah harus 404");
        let ce = err
            .downcast_ref::<tiiezhu::TiiezhuClientError>()
            .expect("error harus TiiezhuClientError");
        assert_eq!(ce.status, 404);
        assert_eq!(ce.code.as_deref(), Some("mailbox_not_found"));

        // 133: batas server tercapai → 429 tempmail_rate_limit_exceeded.
        let err_429 = client
            .get_tempmail_inbox(&created.address, "tm_limit", &cancel)
            .await
            .expect_err("limit harus 429");
        let ce_429 = err_429
            .downcast_ref::<tiiezhu::TiiezhuClientError>()
            .expect("error harus TiiezhuClientError");
        assert_eq!(ce_429.status, 429);
        assert_eq!(ce_429.code.as_deref(), Some("tempmail_rate_limit_exceeded"));

        // 134: hapus mailbox + cek error 404 token salah.
        let del_err = client
            .delete_tempmail(&created.address, "tm_salah", &cancel)
            .await
            .expect_err("delete token salah harus 404");
        let ce_del = del_err
            .downcast_ref::<tiiezhu::TiiezhuClientError>()
            .expect("error harus TiiezhuClientError");
        assert_eq!(ce_del.status, 404);
        assert_eq!(ce_del.code.as_deref(), Some("mailbox_not_found"));

        let deleted = client
            .delete_tempmail(&created.address, &created.mailbox_token, &cancel)
            .await
            .unwrap();
        assert!(deleted.deleted);
        assert_eq!(deleted.address, "a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id");
        assert_eq!(deleted.provider, "cloudflare");

        srv.abort();
    }

    #[tokio::test]
    async fn tempmail_rejects_invalid_address_and_token_before_network() {
        // Tanpa URL API: input tidak valid ditolak duluan (validasi lokal),
        // input valid lolos validasi lalu gagal karena URL belum dikonfigurasi.
        let client = TiiezhuApiClient::new(
            None,
            Some("tz_test_invalid".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        assert!(client
            .get_tempmail_inbox("bukan-email", "tm_x", &cancel)
            .await
            .is_err());
        assert!(client
            .get_tempmail_inbox("a b@c.com", "tm_x", &cancel)
            .await
            .is_err());
        assert!(client
            .get_tempmail_inbox("a@b.com", "  ", &cancel)
            .await
            .is_err());
        assert!(client.delete_tempmail("a@b", "", &cancel).await.is_err());
        let err = client
            .get_tempmail_inbox("a@b.com", "tm_x", &cancel)
            .await
            .expect_err("tanpa URL harus gagal");
        assert!(
            err.to_string().contains("belum dikonfigurasi"),
            "input valid harus lolos validasi lalu gagal di URL: {err}"
        );
    }

    #[tokio::test]
    async fn client_tempmail_create_propagates_429_rate_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"error":{"code":"tempmail_rate_limit_exceeded","message":"Maks 10 mailbox aktif."}}"#;
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let client = TiiezhuApiClient::new(
            Some(format!("http://{addr}")),
            Some("tz_test_v46key0123456789abcdef".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let err = client
            .create_tempmail(None, &cancel)
            .await
            .expect_err("create 429 harus gagal");
        let ce = err
            .downcast_ref::<tiiezhu::TiiezhuClientError>()
            .expect("error harus TiiezhuClientError");
        assert_eq!(ce.status, 429);
        assert_eq!(ce.code.as_deref(), Some("tempmail_rate_limit_exceeded"));
        srv.abort();
    }

    #[tokio::test]
    async fn client_tempmail_restore_success_and_error_codes_v61() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let body_in = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let (status, reason, body) = if !first.starts_with("POST /v1/tempmail/restore ")
                    {
                        (
                            404,
                            "Not Found",
                            r#"{"error":{"code":"not_found","message":"Not found"}}"#,
                        )
                    } else if body_in.contains("0011223344556677@temp.tiiezhu.my.id") {
                        (
                            200,
                            "OK",
                            r#"{"restored":true,"address":"0011223344556677@temp.tiiezhu.my.id","provider":"cloudflare","expires_at_wib":"2026-12-17T19:00:00+07:00","mailbox_token":"tm_99999999-aaaa-bbbb-cccc-dddddddddddd.0123456789abcdef","previous_messages_restored":false,"note":"Mailbox dipulihkan."}"#,
                        )
                    } else if body_in.contains("0011223344556677@tiiezhu.web.id") {
                        (
                            200,
                            "OK",
                            r#"{"restored":true,"address":"0011223344556677@tiiezhu.web.id","provider":"cloudflare","expires_at_wib":"2026-12-17T19:00:00+07:00","mailbox_token":"tm_88888888-aaaa-bbbb-cccc-dddddddddddd.0123456789abcdef","previous_messages_restored":false,"note":"Mailbox dipulihkan."}"#,
                        )
                    } else if body_in.contains("1111111111111111@temp.tiiezhu.my.id") {
                        (
                            403,
                            "Forbidden",
                            r#"{"error":{"code":"mailbox_restore_forbidden","message":"Bukan milik key Anda."}}"#,
                        )
                    } else if body_in.contains("2222222222222222@temp.tiiezhu.my.id") {
                        (
                            409,
                            "Conflict",
                            r#"{"error":{"code":"mailbox_still_active","message":"Mailbox masih aktif."}}"#,
                        )
                    } else if body_in.contains("3333333333333333@temp.tiiezhu.my.id") {
                        (
                            429,
                            "Too Many Requests",
                            r#"{"error":{"code":"tempmail_rate_limit_exceeded","message":"Batas tercapai."}}"#,
                        )
                    } else {
                        (
                            400,
                            "Bad Request",
                            r#"{"error":{"code":"invalid_input","message":"Pola alamat salah."}}"#,
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let client = TiiezhuApiClient::new(
            Some(format!("http://{addr}")),
            Some("tz_test_v61key0123456789abcdef".into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        let ok = client
            .restore_tempmail("  0011223344556677@temp.tiiezhu.my.id  ", &cancel)
            .await
            .expect("restore valid harus 200");
        assert!(ok.restored);
        assert_eq!(ok.address, "0011223344556677@temp.tiiezhu.my.id");
        assert_eq!(ok.expires_at_wib, "2026-12-17T19:00:00+07:00");
        assert!(ok.mailbox_token.starts_with("tm_"));
        assert!(!ok.previous_messages_restored);

        let ok_alt = client
            .restore_tempmail("0011223344556677@tiiezhu.web.id", &cancel)
            .await
            .expect("restore domain kedua harus 200");
        assert!(ok_alt.restored);
        assert_eq!(ok_alt.address, "0011223344556677@tiiezhu.web.id");

        for (addr_in, exp_status, exp_code) in [
            ("bukan@example.com", 400u16, "invalid_input"),
            (
                "1111111111111111@temp.tiiezhu.my.id",
                403,
                "mailbox_restore_forbidden",
            ),
            (
                "2222222222222222@temp.tiiezhu.my.id",
                409,
                "mailbox_still_active",
            ),
            (
                "3333333333333333@temp.tiiezhu.my.id",
                429,
                "tempmail_rate_limit_exceeded",
            ),
        ] {
            let err = client
                .restore_tempmail(addr_in, &cancel)
                .await
                .expect_err("harus gagal");
            let ce = err
                .downcast_ref::<tiiezhu::TiiezhuClientError>()
                .expect("harus TiiezhuClientError");
            assert_eq!(ce.status, exp_status, "addr={addr_in}");
            assert_eq!(ce.code.as_deref(), Some(exp_code), "addr={addr_in}");
        }
        srv.abort();
    }

    #[test]
    fn mlbb_profile_jere_source_has_skins_total_but_no_skin_list() {
        // Kontrak v37 no. 153: Jere memberi angka skins_total + collection,
        // tapi skins/valuasi null — "tidak diketahui", bukan "tidak punya skin".
        let p: MlbbProfileResponse = serde_json::from_str(
            r#"{"platform":"mlbb","game_id":"12345678","server_id":"2001","nickname":"Pro","skins_total":250,"skins":null,"skins_valuation":null,"collection":{"level":12,"points":3450,"next_level_points":4000,"qualities":{"common":100,"exceptional":50,"deluxe":40,"exquisite":30,"grand":30},"maxed_qualities":2,"season":30},"hero_stats":[],"match_history":[],"first_recharge":[],"checked_at":"2026-12-05T02:00:00+07:00","cached":false,"source":"jere"}"#,
        )
        .unwrap();
        assert_eq!(p.source, "jere");
        assert_eq!(p.skins_total, Some(250));
        assert!(p.skins.is_none());
        assert!(p.skins_valuation.is_none());
        assert_eq!(p.collection.as_ref().unwrap().level, Some(12));
    }

    #[test]
    fn mlbb_profile_stalker_empty_skins_means_no_skins() {
        // Stalker menjawab tapi array kosong → skins Some([]), skins_total 0.
        let p: MlbbProfileResponse = serde_json::from_str(
            r#"{"platform":"mlbb","game_id":"12345678","server_id":"2001","nickname":"Newbie","skins_total":0,"skins":[],"skins_valuation":null,"hero_stats":[],"match_history":[],"first_recharge":[],"checked_at":"2026-12-05T02:00:00+07:00","cached":false,"source":"mlbb-stalker"}"#,
        )
        .unwrap();
        assert_eq!(p.skins.as_ref().unwrap().len(), 0);
        assert_eq!(p.skins_total, Some(0));
    }

    #[tokio::test]
    async fn stalk_game_ml_routes_to_mlbb_and_converts_card() {
        // v38: stalk ML TIDAK lagi memanggil /v1/stalk/game (Codashop mati)
        // — melainkan /v1/stalk/mlbb, dan hasilnya dikonversi ke kartu profil.
        // Bukti rute: mock /v1/stalk/game mengembalikan profil Roblox;
        // bila ML masih lewat sana, display_name-nya "Roblox", bukan "Pro Gamer".
        let key = "tz_test_v38mlroute0123456789abcd";
        let (base, srv) = spawn_mock_v14_server(key.into()).await;
        let client = TiiezhuApiClient::new(
            Some(base),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        for input in ["12345678 2001", "12345678(2001)", "12345678 (2001)"] {
            let p = client
                .stalk_game(GamePlatform::MobileLegends, input, &cancel)
                .await
                .unwrap();
            assert_eq!(p.display_name, "Pro Gamer", "input {input}");
            assert_eq!(p.username.as_deref(), Some("Pro Gamer"));
            assert_eq!(p.id.as_deref(), Some("12345678"));
            assert_eq!(p.platform_label, "Mobile Legends");
            assert!(
                p.fields.iter().any(|(k, v)| k == "Zone ID" && v == "2001"),
                "fields: {:?}",
                p.fields
            );
            assert!(
                p.fields
                    .iter()
                    .any(|(k, v)| k == "Rank" && v == "Mythical Glory"),
                "fields: {:?}",
                p.fields
            );
            assert!(
                p.fields.iter().any(|(k, v)| k == "Level" && v == "30"),
                "fields: {:?}",
                p.fields
            );
            // Mock tidak mengisi `verified` → tidak ada badge karangan.
            assert!(
                !p.fields.iter().any(|(k, _)| k == "Verified Badge"),
                "fields: {:?}",
                p.fields
            );
        }
        srv.abort();
    }

    #[tokio::test]
    async fn stalk_game_ml_errors_keep_api_codes_not_codashop_message() {
        // v38: error API diteruskan dengan kodenya — 404 player_not_found vs
        // 502 upstream_error — bukan lagi pesan Codashop "ID pemain tidak
        // ditemukan atau tidak valid." untuk semua kegagalan.
        let key = "tz_test_v38mlerrors0123456789ab";
        let (base, srv) = spawn_mock_v14_server(key.into()).await;
        let client = TiiezhuApiClient::new(
            Some(base),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let nf = client
            .stalk_game(GamePlatform::MobileLegends, "00000000 2001", &cancel)
            .await
            .unwrap_err();
        let ce = nf
            .downcast_ref::<tiiezhu::TiiezhuClientError>()
            .expect("error harus TiiezhuClientError");
        assert_eq!(ce.status, 404);
        assert_eq!(ce.code.as_deref(), Some("player_not_found"));
        assert!(!nf.to_string().contains("tidak ditemukan atau tidak valid"));

        let up = client
            .stalk_game(GamePlatform::MobileLegends, "99999999 2001", &cancel)
            .await
            .unwrap_err();
        let ce = up
            .downcast_ref::<tiiezhu::TiiezhuClientError>()
            .expect("error harus TiiezhuClientError");
        assert_eq!(ce.status, 502);
        assert_eq!(ce.code.as_deref(), Some("upstream_error"));
        assert!(!up.to_string().contains("tidak ditemukan atau tidak valid"));
        srv.abort();
    }

    #[test]
    fn mlbb_to_profile_shows_only_filled_fields() {
        // Rank/level/verified hanya tampil bila terisi; None tidak dikarang.
        let full: MlbbProfileResponse = serde_json::from_str(
            r#"{"platform":"mlbb","game_id":"963567685","server_id":"12841","nickname":"Test","rank_current":"Mythic","level":45,"verified":true,"hero_stats":[],"match_history":[],"first_recharge":[],"checked_at":"2026-12-05T12:00:00+07:00","cached":false,"source":"zapi"}"#,
        )
        .unwrap();
        let p = mlbb_to_profile(full);
        assert_eq!(p.display_name, "Test");
        assert_eq!(p.id.as_deref(), Some("963567685"));
        // v39: sumber lookup dasar dibawa ke tombol "🎒 Lihat skin".
        assert_eq!(p.ml_source.as_deref(), Some("zapi"));
        assert!(p.fields.iter().any(|(k, v)| k == "Zone ID" && v == "12841"));
        assert!(p
            .fields
            .iter()
            .any(|(k, v)| k == "Verified Badge" && v == "Ya ✅"));
        assert!(p.fields.iter().any(|(k, v)| k == "Rank" && v == "Mythic"));
        assert!(p.fields.iter().any(|(k, v)| k == "Level" && v == "45"));

        let minimal: MlbbProfileResponse = serde_json::from_str(
            r#"{"platform":"mlbb","game_id":"12345678","server_id":"2001","nickname":"NoRank","hero_stats":[],"match_history":[],"first_recharge":[],"checked_at":"2026-12-05T12:00:00+07:00","cached":false,"source":"zapi"}"#,
        )
        .unwrap();
        let p = mlbb_to_profile(minimal);
        assert_eq!(p.fields.len(), 1);
        assert_eq!(p.fields[0], ("Zone ID".to_string(), "2001".to_string()));
    }

    #[test]
    fn mlbb_lookup_timeout_is_120s_single_attempt() {
        // v38: satu percobaan panjang 120 detik (lookup dingin ~52 detik),
        // bukan 3x retry 50 detik.
        assert_eq!(MLBB_LOOKUP_TIMEOUT, Duration::from_secs(120));
        assert_eq!(MLBB_LOOKUP_MAX_ATTEMPTS, 1);
    }

    #[test]
    fn v44_genshin_hsr_uid_validation_mirrors_api() {
        assert_eq!(validate_genshin_uid("800123456").unwrap(), "800123456");
        assert_eq!(validate_genshin_uid(" 800123456 ").unwrap(), "800123456");
        assert!(validate_genshin_uid("80012345").is_err());
        assert!(validate_genshin_uid("8001234567").is_err());
        assert!(validate_genshin_uid("80012345a").is_err());
        assert!(validate_genshin_uid("").is_err());
        // HSR: 9 digit + awalan 8 (Asia) / 6 (Amerika) / 7 (Eropa).
        assert_eq!(validate_hsr_uid("800123456").unwrap(), "800123456");
        assert_eq!(validate_hsr_uid("600123456").unwrap(), "600123456");
        assert_eq!(validate_hsr_uid("700123456").unwrap(), "700123456");
        assert!(validate_hsr_uid("100123456").is_err());
        assert!(validate_hsr_uid("900123456").is_err());
        assert!(validate_hsr_uid("80012345").is_err());
    }

    #[test]
    fn v44_enka_lookup_timeout_is_60s_single_attempt() {
        // v44: API membatasi 25 dtk di server — 60 dtk sekali jalan cukup
        // untuk antrean + jaringan, tanpa retry.
        assert_eq!(ENKA_LOOKUP_TIMEOUT, Duration::from_secs(60));
        assert_eq!(ENKA_LOOKUP_MAX_ATTEMPTS, 1);
    }

    #[test]
    fn v44_genshin_hsr_profiles_parse_and_convert() {
        let g: GenshinProfileResponse = serde_json::from_str(
            r#"{"platform":"genshin","uid":"800123456","nickname":"Traveler","level":60,"world_level":8,"achievements":500,"abyss_floor":12,"abyss_level":3,"abyss_stars":36,"characters":[{"avatar_id":10000005,"level":90,"energy_type":3},{"avatar_id":10000007,"level":80}],"checked_at":"2026-12-06T15:00:00+07:00","cached":false,"source":"enka"}"#,
        )
        .unwrap();
        let p = genshin_to_profile(g);
        assert_eq!(p.platform_label, "Genshin Impact");
        assert_eq!(p.display_name, "Traveler");
        assert_eq!(p.id.as_deref(), Some("800123456"));
        assert!(p.fields.iter().any(|(k, v)| k == "Level" && v == "60"));
        assert!(p.fields.iter().any(|(k, v)| k == "World Level" && v == "8"));
        assert!(p
            .fields
            .iter()
            .any(|(k, v)| k == "Spiral Abyss" && v == "Lantai 12-3 (36★)"));
        assert!(p
            .fields
            .iter()
            .any(|(k, v)| k == "Karakter dipajang (2)" && v == "#10000005 Lv 90, #10000007 Lv 80"));

        // Minimal: field None tidak tampil sebagai 0/kosong.
        let g_min: GenshinProfileResponse = serde_json::from_str(
            r#"{"platform":"genshin","uid":"800123456","nickname":"NoData","characters":[],"checked_at":"2026-12-06T15:00:00+07:00","cached":false,"source":"enka"}"#,
        )
        .unwrap();
        assert!(genshin_to_profile(g_min).fields.is_empty());

        let h: HsrProfileResponse = serde_json::from_str(
            r#"{"platform":"hsr","uid":"800123456","nickname":"Trailblazer","level":70,"world_level":6,"achievements":300,"characters":[{"avatar_id":1001,"level":80,"eidolon":6,"light_cone":{"id":20000,"level":80,"rank":5},"relics":[{"id":30001,"kind":1,"level":15}]},{"avatar_id":1002,"level":70}],"checked_at":"2026-12-06T15:00:00+07:00","cached":false,"source":"enka"}"#,
        )
        .unwrap();
        let p = hsr_to_profile(h);
        assert_eq!(p.platform_label, "Honkai: Star Rail");
        assert!(p.fields.iter().any(|(k, v)| k == "Level" && v == "70"));
        assert!(p
            .fields
            .iter()
            .any(|(k, v)| k == "Karakter dipajang (2)"
                && v == "#1001 Lv 80 E6 LC Lv 80, #1002 Lv 70"));
    }

    #[test]
    fn v44_game_platform_parses_genshin_and_hsr() {
        use tiiezhu::GamePlatform;
        assert_eq!(
            GamePlatform::parse("genshin").unwrap(),
            GamePlatform::Genshin
        );
        assert_eq!(GamePlatform::parse("gi").unwrap(), GamePlatform::Genshin);
        assert_eq!(GamePlatform::parse("hsr").unwrap(), GamePlatform::Hsr);
        assert_eq!(GamePlatform::parse("honkai").unwrap(), GamePlatform::Hsr);
        assert_eq!(GamePlatform::parse("starrail").unwrap(), GamePlatform::Hsr);
        assert_eq!(GamePlatform::Genshin.code(), "genshin");
        assert_eq!(GamePlatform::Hsr.code(), "hsr");
        assert_eq!(GamePlatform::Genshin.label(), "Genshin Impact");
        assert_eq!(GamePlatform::Hsr.label(), "Honkai: Star Rail");
        assert!(GamePlatform::parse("pubg").is_err());
    }

    async fn spawn_slow_mock_server(delay_secs: u64) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await.unwrap_or(0);
                    tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                    let body = r#"{"ok":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn api_get_json_opts_per_request_timeout_overrides_client_timeout() {
        // v38: timeout per permintaan menimpa timeout client 50 detik.
        // Server lambat 2 detik: timeout 1 detik → error waktu habis;
        // timeout 5 detik → sukses.
        let key = "tz_test_v38timeout0123456789ab";
        let (base, srv) = spawn_slow_mock_server(2).await;
        let client = TiiezhuApiClient::new(
            Some(base),
            Some(key.into()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let err = client
            .api_get_json_opts("/v1/slow", &[], true, Duration::from_secs(1), 1, &cancel)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("waktu habis"),
            "error timeout harus menyebut waktu habis: {err}"
        );
        let ok = client
            .api_get_json_opts("/v1/slow", &[], true, Duration::from_secs(5), 1, &cancel)
            .await
            .unwrap();
        assert_eq!(ok.get("ok").and_then(Value::as_bool), Some(true));
        srv.abort();
    }

    #[test]
    fn roblox_profile_minimal_parses_with_defaults() {
        // Respons minimal: semua opsional absen → default, bukan gagal parse.
        let p: RobloxProfileResponse = serde_json::from_str(
            r#"{"platform":"roblox","user_id":42,"username":"someone","is_banned":false,"thumbnails":{},"checked_at":"2026-12-05T02:00:00+07:00","cached":true,"source":"roblox"}"#,
        )
        .unwrap();
        assert_eq!(p.username, "someone");
        assert!(!p.inventory_private);
        assert!(p.groups.is_empty());
        assert!(p.presence.is_none());
    }

    #[test]
    fn parses_v14_local_fallback_fixtures() {
        let lrc = parse_lrclib_search(
            br#"[{"trackName":"Song","artistName":"Art","plainLyrics":"Line 1"}]"#,
        )
        .unwrap();
        assert_eq!(lrc[0].plain_lyrics, "Line 1");

        let sfx = parse_myinstants_html(
            r#"<button onclick="play('/media/sounds/a.mp3','x','1')" title="Play Vine Boom sound"></button>"#,
            5,
        );
        assert_eq!(sfx[0].title, "Vine Boom");

        let pins = parse_bing_pinterest_images(
            r#"&quot;murl&quot;:&quot;https://i.pinimg.com/736x/a/b.jpg&quot;"#,
            5,
        );
        assert_eq!(pins[0].image_url, "https://i.pinimg.com/736x/a/b.jpg");

        let fx = parse_fxtwitter_profile("github", br#"{"code":200,"user":{"screen_name":"github","name":"GitHub","followers":50,"verification":{"verified":true}}}"#).unwrap();
        assert_eq!(fx.display_name, "GitHub");

        assert_eq!(
            parse_codashop_nickname(
                br#"{"success":true,"confirmationFields":{"username":"Pro+Gamer"}}"#
            )
            .unwrap(),
            "Pro Gamer"
        );
    }

    #[test]
    fn parse_myinstants_html_handles_multibyte_utf8_at_window_boundary() {
        // Place 4-byte emoji right across the ±400 byte slicing boundary (v1.13 audit fix).
        let prefix = "🔥".repeat(101); // 404 bytes; 404 - 400 = 4 (ok), add 1 ASCII byte -> 405 - 400 = 5 (mid-emoji!)
        let suffix = "🎵".repeat(101);
        let html = format!(
            "a{prefix}<button onclick=\"play('/media/sounds/boom.mp3','x','1')\" title=\"Play Vine Boom 🔥 sound\"></button>b{suffix}"
        );
        let items = parse_myinstants_html(&html, 5);
        assert_eq!(items.len(), 1);
        assert!(items[0].title.contains("Vine Boom"), "{}", items[0].title);
    }

    #[test]
    fn removebg_multipart_bodies_match_poof_and_bgninja_specs() {
        let img = b"\xff\xd8\xff\xe0dummyjpegbytes";
        let poof_body = build_poof_multipart_body(img, "jpg", "B1");
        let poof_text = String::from_utf8_lossy(&poof_body);
        assert!(
            poof_text.contains("name=\"format\"\r\n\r\npng\r\n"),
            "{poof_text}"
        );
        assert!(
            poof_text.contains("name=\"file\"; filename=\"photo.jpg\"\r\nContent-Type: image/jpeg"),
            "{poof_text}"
        );
        assert!(!poof_text.contains("name=\"size\""), "{poof_text}");
        assert!(!poof_text.contains("size=auto"), "{poof_text}");
        assert!(!poof_text.contains("image_file"), "{poof_text}");

        let bgninja_body = build_bgninja_multipart_body(img, "png", "B2");
        let bgninja_text = String::from_utf8_lossy(&bgninja_body);
        assert!(
            bgninja_text.contains("name=\"src\"\r\n\r\nfreetools\r\n"),
            "{bgninja_text}"
        );
        assert!(
            bgninja_text
                .contains("name=\"file\"; filename=\"photo.png\"\r\nContent-Type: image/png"),
            "{bgninja_text}"
        );
        assert!(!bgninja_text.contains("name=\"bg\""), "{bgninja_text}");
        assert!(!bgninja_text.contains("name=\"size\""), "{bgninja_text}");

        // Header injection attempt via ext is sanitized to safe jpg.
        let injected = build_poof_multipart_body(img, "jpg\"\r\nX-Evil: 1", "B3");
        let injected_text = String::from_utf8_lossy(&injected);
        assert!(!injected_text.contains("X-Evil"), "{injected_text}");
        assert!(
            injected_text.contains("filename=\"photo.jpg\""),
            "{injected_text}"
        );
    }

    #[test]
    fn removebg_fallback_decision_matrix() {
        // Fallback allowed ONLY for 402, 429, 5xx, and network/timeout.
        assert!(should_fallback_after_poof(PoofFailureKind::HttpStatus(402)));
        assert!(should_fallback_after_poof(PoofFailureKind::HttpStatus(429)));
        assert!(should_fallback_after_poof(PoofFailureKind::HttpStatus(500)));
        assert!(should_fallback_after_poof(PoofFailureKind::HttpStatus(502)));
        assert!(should_fallback_after_poof(PoofFailureKind::HttpStatus(503)));
        assert!(should_fallback_after_poof(PoofFailureKind::HttpStatus(504)));
        assert!(should_fallback_after_poof(PoofFailureKind::Network));

        // Fallback FORBIDDEN for 400 (bad image), 401/403 (bad key), other 4xx, 202, invalid response.
        assert!(!should_fallback_after_poof(PoofFailureKind::HttpStatus(
            400
        )));
        assert!(!should_fallback_after_poof(PoofFailureKind::HttpStatus(
            401
        )));
        assert!(!should_fallback_after_poof(PoofFailureKind::HttpStatus(
            403
        )));
        assert!(!should_fallback_after_poof(PoofFailureKind::HttpStatus(
            404
        )));
        assert!(!should_fallback_after_poof(PoofFailureKind::HttpStatus(
            413
        )));
        assert!(!should_fallback_after_poof(PoofFailureKind::HttpStatus(
            422
        )));
        assert!(!should_fallback_after_poof(PoofFailureKind::HttpStatus(
            202
        )));
        assert!(!should_fallback_after_poof(
            PoofFailureKind::InvalidResponse
        ));
    }

    async fn read_full_http_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;

        while let Ok(n) = sock.read(&mut tmp).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let hdrs = String::from_utf8_lossy(&buf[..pos]);
                    for line in hdrs.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    break;
                }
            }
        }
        buf
    }

    async fn spawn_mock_removebg_server(
        status: u16,
        content_type: &'static str,
        resp_body: Vec<u8>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let hits_c = hits.clone();
        let cap_c = captured.clone();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_c.fetch_add(1, Ordering::SeqCst);
                let cap = cap_c.clone();
                let body = resp_body.clone();
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    cap.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&req).into_owned());
                    let header = format!(
                        "HTTP/1.1 {status} Mock\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        (format!("http://{addr}/remove"), hits, captured, handle)
    }

    #[tokio::test]
    async fn removebg_poof_primary_and_bgninja_fallback_matrix() {
        use std::sync::atomic::Ordering;

        let valid_png = b"\x89PNG\r\n\x1a\nfake_png_payload_poof".to_vec();
        let valid_png_bg = b"\x89PNG\r\n\x1a\nfake_png_payload_bgninja".to_vec();
        let sample_jpg = b"\xff\xd8\xff\xe0samplejpg";
        let secret_key = "poof_secret_test_key_99887766";
        let client =
            TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into()).unwrap();
        let cancel = CancellationToken::new();

        // 1. Poof succeeds: verifies lowercase x-api-key, file + format=png, no size=auto, BGNinja untouched.
        let (poof_ok_url, poof_hits, poof_reqs, poof_srv) =
            spawn_mock_removebg_server(200, "image/png", valid_png.clone()).await;
        let (bg_ok_url, bg_hits, bg_reqs, bg_srv) =
            spawn_mock_removebg_server(200, "image/png", valid_png_bg.clone()).await;

        let out = client
            .remove_bg_impl(
                &poof_ok_url,
                &bg_ok_url,
                false,
                sample_jpg,
                "jpg",
                Some(secret_key),
                5 * 1024 * 1024,
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(out.source, RemoveBgSource::Poof);
        assert_eq!(out.png, valid_png);
        assert!(out.fallback_reason.is_none());
        assert_eq!(poof_hits.load(Ordering::SeqCst), 1);
        assert_eq!(bg_hits.load(Ordering::SeqCst), 0);
        let raw_poof = poof_reqs.lock().unwrap()[0].clone();
        assert!(
            raw_poof.contains(&format!("\r\nx-api-key: {secret_key}\r\n")),
            "Expected lowercase x-api-key header on wire: {raw_poof}"
        );
        assert!(raw_poof.contains("name=\"format\"\r\n\r\npng\r\n"));
        assert!(raw_poof.contains("name=\"file\"; filename=\"photo.jpg\""));
        assert!(!raw_poof.contains("name=\"size\""));
        poof_srv.abort();

        // 2. Empty POOF_API_KEY -> directly calls BGNinja, no auth header, file + src=freetools.
        let out_nokey = client
            .remove_bg_impl(
                &poof_ok_url,
                &bg_ok_url,
                false,
                sample_jpg,
                "jpg",
                None,
                5 * 1024 * 1024,
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(out_nokey.source, RemoveBgSource::BgNinja);
        assert_eq!(out_nokey.png, valid_png_bg);
        assert!(out_nokey.fallback_reason.is_none());
        assert_eq!(bg_hits.load(Ordering::SeqCst), 1);
        let raw_bg = bg_reqs.lock().unwrap()[0].clone();
        let bg_headers = raw_bg.split("\r\n\r\n").next().unwrap_or("");
        assert!(!bg_headers.to_ascii_lowercase().contains("x-api-key"));
        assert!(!bg_headers.to_ascii_lowercase().contains("authorization"));
        assert!(raw_bg.contains("name=\"src\"\r\n\r\nfreetools\r\n"));
        assert!(raw_bg.contains("name=\"file\"; filename=\"photo.jpg\""));
        assert!(!raw_bg.contains("name=\"bg\""));

        // 3. Fallbackable statuses (402, 429, 500, 503) -> try BGNinja ONCE and succeed.
        for (status, body) in [
            (
                402u16,
                r#"{"code":"insufficient_credits","message":"Credits exhausted"}"#,
            ),
            (
                429,
                r#"{"code":"rate_limit_exceeded","message":"Too many requests"}"#,
            ),
            (500, r#"{"error":"internal error"}"#),
            (503, r#"{"error":"service unavailable"}"#),
        ] {
            let before_bg = bg_hits.load(Ordering::SeqCst);
            let (p_url, p_hits, _, p_srv) =
                spawn_mock_removebg_server(status, "application/json", body.as_bytes().to_vec())
                    .await;
            let fb = client
                .remove_bg_impl(
                    &p_url,
                    &bg_ok_url,
                    false,
                    sample_jpg,
                    "jpg",
                    Some(secret_key),
                    5 * 1024 * 1024,
                    &cancel,
                )
                .await
                .unwrap_or_else(|e| panic!("Expected fallback on HTTP {status}, got err: {e}"));
            assert_eq!(fb.source, RemoveBgSource::BgNinja);
            assert!(fb.fallback_reason.is_some());
            assert_eq!(p_hits.load(Ordering::SeqCst), 1);
            assert_eq!(bg_hits.load(Ordering::SeqCst), before_bg + 1);
            p_srv.abort();
        }

        // 4. Network error on Poof (closed local port) -> falls back to BGNinja ONCE.
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let before_bg = bg_hits.load(Ordering::SeqCst);
        let fb_net = client
            .remove_bg_impl(
                &format!("http://{closed_addr}/remove"),
                &bg_ok_url,
                false,
                sample_jpg,
                "jpg",
                Some(secret_key),
                5 * 1024 * 1024,
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(fb_net.source, RemoveBgSource::BgNinja);
        assert!(fb_net.fallback_reason.is_some());
        assert_eq!(bg_hits.load(Ordering::SeqCst), before_bg + 1);

        // 5. Non-fallback statuses: 400 (invalid_image), 401, 403 -> NEVER call BGNinja.
        for (status, body, expected_msg) in [
            (
                400u16,
                r#"{"code":"invalid_image","message":"Cannot decode image"}"#,
                "invalid_image",
            ),
            (
                401,
                r#"{"code":"authentication_error","message":"Invalid API key"}"#,
                "POOF_API_KEY tidak valid",
            ),
            (
                403,
                r#"{"code":"forbidden","message":"Key disabled"}"#,
                "POOF_API_KEY tidak valid",
            ),
        ] {
            let before_bg = bg_hits.load(Ordering::SeqCst);
            let (p_url, p_hits, _, p_srv) =
                spawn_mock_removebg_server(status, "application/json", body.as_bytes().to_vec())
                    .await;
            let err = client
                .remove_bg_impl(
                    &p_url,
                    &bg_ok_url,
                    false,
                    sample_jpg,
                    "jpg",
                    Some(secret_key),
                    5 * 1024 * 1024,
                    &cancel,
                )
                .await
                .expect_err(&format!("HTTP {status} must NOT fallback"));
            let err_s = err.to_string();
            assert!(err_s.contains(expected_msg), "HTTP {status} err: {err_s}");
            assert!(!err_s.contains(secret_key), "Key leaked: {err_s}");
            assert_eq!(p_hits.load(Ordering::SeqCst), 1);
            assert_eq!(
                bg_hits.load(Ordering::SeqCst),
                before_bg,
                "BGNinja must NOT be called for Poof HTTP {status}"
            );
            p_srv.abort();
        }
        bg_srv.abort();

        // 6. Both Poof (402) and BGNinja (402) fail -> honestly reports BOTH errors without key.
        let (p402_url, _, _, p402_srv) = spawn_mock_removebg_server(
            402,
            "application/json",
            br#"{"code":"insufficient_credits","message":"No credits"}"#.to_vec(),
        )
        .await;
        let (bg402_url, _, _, bg402_srv) = spawn_mock_removebg_server(
            402,
            "application/json",
            br#"{"error":"Daily limit reached"}"#.to_vec(),
        )
        .await;
        let both_err = client
            .remove_bg_impl(
                &p402_url,
                &bg402_url,
                false,
                sample_jpg,
                "jpg",
                Some(secret_key),
                5 * 1024 * 1024,
                &cancel,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(both_err.contains("Poof gagal"), "{both_err}");
        assert!(both_err.contains("BGNinja juga gagal"), "{both_err}");
        assert!(both_err.contains("10/hari"), "{both_err}");
        assert!(!both_err.contains(secret_key), "Key leaked: {both_err}");
        p402_srv.abort();
        bg402_srv.abort();

        // 7. Non-PNG 200 response rejected on BGNinja & SSRF check blocks loopback when validate_ssrf=true.
        let (bad_png_url, _, _, bad_srv) =
            spawn_mock_removebg_server(200, "text/html", b"<html>not a png</html>".to_vec()).await;
        let bad_err = client
            .remove_bg_impl(
                &bad_png_url,
                &bad_png_url,
                false,
                sample_jpg,
                "jpg",
                None,
                5 * 1024 * 1024,
                &cancel,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(bad_err.contains("bukan gambar PNG"), "{bad_err}");

        let ssrf_err = client
            .remove_bg_impl(
                &bad_png_url,
                &bad_png_url,
                true,
                sample_jpg,
                "jpg",
                None,
                5 * 1024 * 1024,
                &cancel,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            ssrf_err.contains("lokal") || ssrf_err.contains("privat"),
            "SSRF guard must block loopback: {ssrf_err}"
        );
        bad_srv.abort();
    }

    #[test]
    fn ampreset_url_routing_direct_vs_utilityhub() {
        assert_eq!(
            classify_ampreset_url(&Url::parse("https://alight.link/abc123").unwrap()),
            Some(AmPresetUrlKind::DirectShare)
        );
        assert_eq!(
            classify_ampreset_url(
                &Url::parse("https://www.alightcreative.com/am/share/x").unwrap()
            ),
            Some(AmPresetUrlKind::DirectShare)
        );
        assert_eq!(
            classify_ampreset_url(
                &Url::parse("https://www.tiktok.com/@creator/video/7106594312292453675").unwrap()
            ),
            Some(AmPresetUrlKind::UtilityHubAlight)
        );
        assert_eq!(
            classify_ampreset_url(&Url::parse("https://vt.tiktok.com/ZSYabc123/").unwrap()),
            Some(AmPresetUrlKind::UtilityHubAlight)
        );
        assert_eq!(
            classify_ampreset_url(
                &Url::parse("https://whatsapp.com/channel/0029VaExample123").unwrap()
            ),
            Some(AmPresetUrlKind::UtilityHubAlight)
        );
        assert_eq!(
            classify_ampreset_url(&Url::parse("https://whatsapp.com/send?phone=628123").unwrap()),
            None
        );
        assert_eq!(
            classify_ampreset_url(&Url::parse("https://evil.example.com/preset").unwrap()),
            None
        );
    }

    #[test]
    fn parse_utilityhub_ampreset_json_with_presets_and_dedup() {
        let v = serde_json::json!({
            "success": true,
            "platform": "tiktok",
            "data": {
                "title": "JJ Jedag Jedug Viral",
                "author": "amcreator",
                "thumbnail": "https://cdn.example.com/thumb.jpg",
                "scrapedCaption": "Preset 5MB ada di komentar ya guys!",
                "presets_found": true,
                "presets": [
                    {
                        "url": "https://bit.ly/am5mb",
                        "resolvedUrl": "https://alight.link/u/abc123",
                        "service": "Preset Direct <5MB (Alight Motion)",
                        "source": "Komentar",
                        "type": "alight.link",
                        "badgeType": "direct_5mb"
                    },
                    {
                        "url": "https://alight.link/u/abc123",
                        "service": "Preset Direct <5MB",
                        "source": "Caption"
                    },
                    {
                        "url": "javascript:alert(1)",
                        "service": "Bad"
                    },
                    {
                        "url": "https://drive.google.com/file/d/xyz/view",
                        "service": "Preset XML",
                        "source": "Bio",
                        "type": "gdrive",
                        "badgeType": "xml_drive"
                    }
                ]
            }
        });
        let res = parse_utilityhub_ampreset_json(
            &v,
            "https://www.tiktok.com/@amcreator/video/7106594312292453675",
        )
        .unwrap();
        assert_eq!(res.title, "JJ Jedag Jedug Viral");
        assert_eq!(res.source, "utilityhub-alight");
        assert_eq!(res.canonical_url, "https://alight.link/u/abc123");
        assert_eq!(
            res.thumbnail_url.as_deref(),
            Some("https://cdn.example.com/thumb.jpg")
        );
        assert_eq!(res.projects.len(), 2);
        assert!(res.projects[0].contains("https://alight.link/u/abc123"));
        assert!(res.projects[0].contains("Komentar"));
        assert!(res.projects[1].contains("https://drive.google.com/file/d/xyz/view"));
        let desc = res.description.unwrap();
        assert!(desc.contains("@amcreator"));
        assert!(desc.contains("Preset 5MB"));
    }

    #[test]
    fn parse_utilityhub_ampreset_json_empty_and_error() {
        let empty = serde_json::json!({
            "success": true,
            "platform": "tiktok",
            "data": {
                "title": "TikTok Video by @tiktok",
                "author": "tiktok",
                "presets_found": false,
                "presets": []
            }
        });
        let orig = "https://www.tiktok.com/@tiktok/video/7106594312292453675";
        let res = parse_utilityhub_ampreset_json(&empty, orig).unwrap();
        assert!(res.projects.is_empty());
        assert_eq!(res.canonical_url, orig);
        assert!(res
            .description
            .as_deref()
            .unwrap_or("")
            .contains("Belum ditemukan tautan preset AM"));

        let err_obj = serde_json::json!({
            "error": "Gagal mengambil video TikTok. Pastikan video bersifat publik."
        });
        let err = parse_utilityhub_ampreset_json(&err_obj, orig)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Gagal mengambil video TikTok"), "{err}");
    }

    #[tokio::test]
    async fn utilityhub_ampreset_http_client_mock_and_ssrf() {
        use std::sync::atomic::Ordering;

        let client =
            TiiezhuApiClient::new(None, None, None, "yt-dlp".to_string(), "ffmpeg".to_string())
                .unwrap();
        let cancel = CancellationToken::new();
        let target_url = "https://www.tiktok.com/@amcreator/video/7106594312292453675";

        let ok_body = serde_json::json!({
            "success": true,
            "platform": "tiktok",
            "data": {
                "title": "Edit JJ AM",
                "author": "amcreator",
                "presets": [{
                    "url": "https://alight.link/demo1",
                    "service": "Preset Direct <5MB",
                    "source": "Caption"
                }]
            }
        })
        .to_string()
        .into_bytes();
        let (ok_url, ok_hits, ok_reqs, ok_srv) =
            spawn_mock_removebg_server(200, "application/json", ok_body).await;
        let out = client
            .resolve_ampreset_utilityhub_impl(&ok_url, false, target_url, &cancel)
            .await
            .unwrap();
        assert_eq!(out.source, "utilityhub-alight");
        assert_eq!(out.canonical_url, "https://alight.link/demo1");
        assert_eq!(ok_hits.load(Ordering::SeqCst), 1);
        let raw_req = ok_reqs.lock().unwrap()[0].clone();
        assert!(raw_req.starts_with("POST "), "{raw_req}");
        assert!(raw_req.contains("\"type\":\"alight\""), "{raw_req}");
        assert!(raw_req.contains(target_url), "{raw_req}");
        ok_srv.abort();

        // HTTP 400 error -> single request, no retry hammering, honest error.
        let (err_url, err_hits, _, err_srv) = spawn_mock_removebg_server(
            400,
            "application/json",
            br#"{"error":"Video privat atau tidak valid"}"#.to_vec(),
        )
        .await;
        let err = client
            .resolve_ampreset_utilityhub_impl(&err_url, false, target_url, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Video privat"), "{err}");
        assert_eq!(err_hits.load(Ordering::SeqCst), 1);

        // SSRF guard rejects loopback endpoint when validate_ssrf = true.
        let ssrf_err = client
            .resolve_ampreset_utilityhub_impl(&err_url, true, target_url, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            ssrf_err.contains("lokal") || ssrf_err.contains("privat"),
            "{ssrf_err}"
        );
        err_srv.abort();
    }

    // ========================================================================
    // v45: Mock & unit tests untuk 10 endpoint API v1.31
    // ========================================================================

    async fn spawn_mock_v131_server(key: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // PNG 1x1 valid + WebP minimal + OGG minimal untuk fixture base64.
        let tiny_png_b64 = base64::engine::general_purpose::STANDARD.encode(PNG_MAGIC);
        let tiny_webp_b64 = base64::engine::general_purpose::STANDARD
            .encode(b"RIFF\x10\x00\x00\x00WEBPVP8 12345678");
        let tiny_ogg_b64 = base64::engine::general_purpose::STANDARD
            .encode(b"OggS\x00\x02\x00\x00\x00\x00\x00\x00123456");

        let handle = tokio::spawn(async move {
            let expected_auth = format!("authorization: bearer {key}");
            while let Ok((mut sock, _)) = listener.accept().await {
                let auth_chk = expected_auth.clone();
                let png_b64 = tiny_png_b64.clone();
                let webp_b64 = tiny_webp_b64.clone();
                let ogg_b64 = tiny_ogg_b64.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let lower = req.to_ascii_lowercase();
                    if !lower.contains(&auth_chk) {
                        let body = r#"{"error":"unauthorized","message":"missing key"}"#;
                        let resp = format!(
                            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let (status, body): (&str, String) = if first
                        .starts_with("GET /v1/download/instagram?")
                    {
                        if first.contains("notfound") {
                            (
                                "404 Not Found",
                                r#"{"error":"resource_not_found","message":"Konten tidak ditemukan"}"#
                                    .into(),
                            )
                        } else {
                            (
                                "200 OK",
                                r#"{"platform":"instagram","result":{"title":"Space photo","medias":[{"url":"https://cdn.example.com/1.jpg","type":"image"},{"url":"https://cdn.example.com/2.mp4","type":"video"}]},"cached":false,"source":"jere"}"#
                                    .into(),
                            )
                        }
                    } else if first.starts_with("GET /v1/download/sticker-telegram?pack=") {
                        (
                            "200 OK",
                            r#"{"platform":"sticker-telegram","result":{"title":"Default","type":"Biasa","stickers":[{"file_id":"f1","emoji":"🔥","url":"https://cdn.example.com/s1.webp"}]},"cached":false,"source":"jere"}"#
                                .into(),
                        )
                    } else if first.starts_with("GET /v1/tools/hd-photo?") {
                        if first.contains("noext") {
                            (
                                "400 Bad Request",
                                r#"{"error":"invalid_input","message":"Parameter query 'url' harus berupa URL gambar publik."}"#
                                    .into(),
                            )
                        } else {
                            (
                                "200 OK",
                                r#"{"platform":"hd-photo","result":{"url":"https://cdn.example.com/hd.png","width":512,"height":512,"scale":2},"cached":false,"source":"jere"}"#
                                    .into(),
                            )
                        }
                    } else if first.starts_with("GET /v1/tools/removebg?") {
                        if first.contains("unconfigured") {
                            (
                                "503 Service Unavailable",
                                r#"{"error":"provider_not_configured","message":"Provider Jere belum dikonfigurasi."}"#
                                    .into(),
                            )
                        } else {
                            (
                                "200 OK",
                                format!(
                                    r#"{{"platform":"removebg","result":{{"mime_type":"image/png","size_bytes":8,"image":"data:image/png;base64,{png_b64}"}},"cached":false,"source":"jere"}}"#
                                ),
                            )
                        }
                    } else if first.starts_with("GET /v1/tools/cek-aislop?") {
                        (
                            "200 OK",
                            r#"{"platform":"cek-aislop","result":{"url":"https://example.com","title":"Example Domain","ai_score":12,"verdict":"Kemungkinan ditulis manusia"},"cached":false,"source":"jere"}"#
                                .into(),
                        )
                    } else if first.starts_with("GET /v1/tools/google-search?") {
                        if first.contains("ratelimit") {
                            (
                                "429 Too Many Requests",
                                r#"{"error":"upstream_rate_limited","message":"Batas permintaan tercapai"}"#
                                    .into(),
                            )
                        } else {
                            (
                                "200 OK",
                                r#"{"platform":"google","result":{"summary":"Jakarta adalah ibu kota Indonesia.","results":[{"title":"Jakarta - Wikipedia","url":"https://id.wikipedia.org/wiki/Jakarta","snippet":"Ibu kota Indonesia."}]},"cached":false,"source":"jere"}"#
                                    .into(),
                            )
                        }
                    } else if first.starts_with("GET /v1/tools/obfuscate-lua?") {
                        (
                            "200 OK",
                            r#"{"platform":"obfuscate-lua","result":"local _0x1=1;print(_0x1)","cached":false,"source":"jere"}"#
                                .into(),
                        )
                    } else if first.starts_with("GET /v1/maker/welcome?")
                        && first.contains("username=")
                        && first.contains("groupname=")
                        && first.contains("avatar=")
                    {
                        (
                            "200 OK",
                            format!(
                                r#"{{"platform":"welcome","result":{{"mime_type":"image/png","size_bytes":8,"image":"data:image/png;base64,{png_b64}"}},"cached":false,"source":"jere"}}"#
                            ),
                        )
                    } else if first.starts_with("GET /v1/maker/audiosticker?")
                        && first.contains("media=")
                        && first.contains("audio=")
                        && first.contains("pack=")
                        && first.contains("author=")
                    {
                        (
                            "200 OK",
                            format!(
                                r#"{{"platform":"audiosticker","result":{{"webp":"data:image/webp;base64,{webp_b64}","ogg":"data:audio/ogg;base64,{ogg_b64}","isAnimated":false,"seconds":12,"pack":"Demo","author":"Bot"}},"cached":false,"source":"jere"}}"#
                            ),
                        )
                    } else if first.starts_with("GET /v1/maker/timpateks?")
                        && first.contains("bg=")
                        && first.contains("text=")
                    {
                        if first.contains("ERR") {
                            (
                                "400 Bad Request",
                                r#"{"error":"invalid_input","message":"Format text salah, pastikan menggunakan pemisah |"}"#
                                    .into(),
                            )
                        } else {
                            (
                                "200 OK",
                                format!(
                                    r#"{{"platform":"timpateks","result":{{"mime_type":"image/png","size_bytes":8,"image":"data:image/png;base64,{png_b64}"}},"cached":false,"source":"jere"}}"#
                                ),
                            )
                        }
                    } else {
                        (
                            "404 Not Found",
                            r#"{"error":"not_found","message":"unknown route"}"#.into(),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn v45_mock_server_all_10_endpoints_success_and_errors() {
        let key = "tz_test_v45_mock_0123456789abcdef".to_string();
        let (base, srv) = spawn_mock_v131_server(key.clone()).await;
        let client = TiiezhuApiClient::new(
            Some(base),
            Some(key),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();

        // 1. Instagram
        let ig = client
            .download_instagram_v131("https://www.instagram.com/p/ABC123/", &cancel)
            .await
            .unwrap();
        assert_eq!(ig.title.as_deref(), Some("Space photo"));
        assert_eq!(ig.medias.len(), 2);
        assert!(!ig.medias[0].is_video);
        assert!(ig.medias[1].is_video);
        let ig_404 = client
            .download_instagram_v131("https://www.instagram.com/p/notfound/", &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            ig_404
                .downcast_ref::<crate::tiiezhu::TiiezhuClientError>()
                .map(|e| e.status),
            Some(404)
        );

        // 2. Sticker Telegram via resolve_sticker_pack (t.me/addstickers/...) & tg: prefix
        let st1 = client
            .resolve_sticker_pack("https://t.me/addstickers/Default", &cancel)
            .await
            .unwrap();
        assert_eq!(st1.name, "Default");
        assert_eq!(st1.stickers.len(), 1);
        let st2 = client
            .resolve_sticker_pack("tg:Default", &cancel)
            .await
            .unwrap();
        assert_eq!(st2.pack_id, "Default");

        // 3. HD Photo (sukses + 400 URL tanpa ekstensi)
        let hd = client
            .upscale_photo_v131("https://example.com/foto.png", &cancel)
            .await
            .unwrap();
        assert!(matches!(
            hd,
            V131ImageOutput::Url {
                width: Some(512),
                height: Some(512),
                scale: Some(2),
                ..
            }
        ));
        let hd_400 = client
            .upscale_photo_v131("https://example.com/noext", &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            hd_400
                .downcast_ref::<crate::tiiezhu::TiiezhuClientError>()
                .map(|e| e.status),
            Some(400)
        );

        // 4. RemoveBG URL (sukses base64 data URI + 503 provider_not_configured)
        let rb = client
            .remove_bg_url_v131("https://example.com/foto.png", &cancel)
            .await
            .unwrap();
        match rb {
            V131ImageOutput::DataUri { bytes, ext } => {
                assert_eq!(ext, "png");
                assert_eq!(bytes, PNG_MAGIC);
            }
            other => panic!("harus DataUri, dapat {other:?}"),
        }
        let rb_503 = client
            .remove_bg_url_v131("https://example.com/unconfigured.png", &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            rb_503
                .downcast_ref::<crate::tiiezhu::TiiezhuClientError>()
                .map(|e| e.status),
            Some(503)
        );

        // 5. Cek AI-Slop
        let slop = client
            .check_aislop_v131("https://example.com", &cancel)
            .await
            .unwrap();
        assert_eq!(slop.score_text.as_deref(), Some("12"));
        assert_eq!(slop.verdict.as_deref(), Some("Kemungkinan ditulis manusia"));

        // 6. Google Search (sukses + 429 rate limit)
        let gs = client.google_search_v131("Jakarta", &cancel).await.unwrap();
        assert!(gs.summary.as_deref().unwrap().contains("Jakarta"));
        assert_eq!(gs.items.len(), 1);
        let gs_429 = client
            .google_search_v131("ratelimit", &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            gs_429
                .downcast_ref::<crate::tiiezhu::TiiezhuClientError>()
                .map(|e| e.status),
            Some(429)
        );

        // 7. Obfuscate Lua
        let lua = client
            .obfuscate_lua_v131("https://example.com/script.lua", &cancel)
            .await
            .unwrap();
        assert!(matches!(lua, ObfuscateLuaOutput::Code(c) if c.contains("_0x1")));

        // 8. Welcome banner (base64 PNG)
        let wel = client
            .make_welcome_v131("Budi", "Grup", "https://example.com/a.png", &cancel)
            .await
            .unwrap();
        assert!(matches!(wel, V131ImageOutput::DataUri { ext, .. } if ext == "png"));

        // 9. AudioSticker (base64 WebP + OGG)
        let ast = client
            .make_audiosticker_v131(
                "https://example.com/a.png",
                "https://example.com/b.mp3",
                "Demo",
                "Bot",
                &cancel,
            )
            .await
            .unwrap();
        assert!(ast.sticker_bytes.is_some());
        assert!(ast.audio_bytes.is_some());
        assert_eq!(ast.seconds, Some(12));

        // 10. TimpaTeks (sukses base64 PNG + 400 dari API)
        let tt = client
            .make_timpateks_v131("https://example.com/bg.png", "HELLO|WORLD", &cancel)
            .await
            .unwrap();
        assert!(matches!(tt, V131ImageOutput::DataUri { ext, .. } if ext == "png"));
        let tt_400 = client
            .make_timpateks_v131("https://example.com/bg.png", "ERR|BAD", &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            tt_400
                .downcast_ref::<crate::tiiezhu::TiiezhuClientError>()
                .map(|e| e.status),
            Some(400)
        );

        srv.abort();
    }

    #[test]
    fn v45_validators_reject_invalid_inputs_and_ssrf_hosts() {
        // TimpaTeks wajib pemisah '|'.
        assert!(validate_timpateks_text("ATAS|BAWAH").is_ok());
        assert!(validate_timpateks_text("TANPA_PIPA").is_err());
        assert!(validate_timpateks_text("ATAS|").is_err());
        assert!(validate_timpateks_text("|BAWAH").is_err());

        // Instagram URL.
        assert!(validate_instagram_post_url("https://www.instagram.com/reel/XYZ123/").is_ok());
        assert!(validate_instagram_post_url("https://www.instagram.com/").is_err());
        assert!(validate_instagram_post_url("https://www.tiktok.com/@a/video/1").is_err());

        // Image URL & SSRF literal host.
        assert!(validate_v131_image_url("https://example.com/a.png").is_ok());
        assert!(validate_v131_image_url("https://example.com/noext").is_ok());
        assert!(validate_v131_image_url("https://example.com/doc.pdf").is_err());
        assert!(validate_v131_image_url("http://127.0.0.1/a.png").is_err());
        assert!(validate_v131_image_url("http://localhost/a.png").is_err());
        assert!(validate_v131_image_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_v131_image_url("file:///etc/passwd").is_err());

        // Lua URL.
        assert!(validate_lua_file_url("https://example.com/a.lua").is_ok());
        assert!(validate_lua_file_url("https://example.com/a.txt").is_err());

        // Sticker Telegram vs Sticker.ly routing.
        assert_eq!(
            extract_telegram_sticker_pack("https://t.me/addstickers/My_Pack1").as_deref(),
            Some("https://t.me/addstickers/My_Pack1")
        );
        assert_eq!(
            extract_telegram_sticker_pack("t.me/addstickers/Default").as_deref(),
            Some("https://t.me/addstickers/Default")
        );
        assert_eq!(
            extract_telegram_sticker_pack("tg:Default").as_deref(),
            Some("Default")
        );
        assert_eq!(
            extract_telegram_sticker_pack("https://sticker.ly/s/UGB2EM"),
            None
        );
        assert_eq!(extract_telegram_sticker_pack("UGB2EM"), None);
    }
}
