use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{
    HeaderValue, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, LOCATION, ORIGIN, REFERER, SET_COOKIE,
    USER_AGENT,
};
use reqwest::{Client, Response, Url};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant as TokioInstant;

use crate::errsafe::safe_err;
use crate::i18n::{t, tf, Lang};
use crate::omniget::{self, CancellationToken, OmnigetError};
use crate::ssrf;

const MOBILE_UA: &str = "Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Mobile Safari/537.36";
const API_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const AUTH_TASK_TIMEOUT: Duration = Duration::from_secs(30);
const AUTH_TASK_POLL_INTERVAL: Duration = Duration::from_millis(800);
const AUTH_DELETE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 5;
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_FOLDER_DEPTH: usize = 3;
const MAX_FOLDER_REQUESTS: usize = 10;
const MAX_COLLECTED_FILES: usize = 50;
const CACHE_TTL: Duration = Duration::from_secs(1800);
const MAX_CACHE_ENTRIES: usize = 500;

const UCDRIVE_INTL_HOSTS: &[&str] = &["uc-share.com", "drive.ucweb.com"];
const UCDRIVE_CN_HOSTS: &[&str] = &["drive.uc.cn"];
const INTL_API_BASE: &str = "https://m-intldrive.ucweb.com";
const CN_API_BASE: &str = "https://pc-api.uc.cn";

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "m4v", "avi", "ts", "flv", "3gp",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UcDriveError {
    InvalidSharePath,
    PasscodeRequired,
    InvalidPasscode,
    Unavailable,
    PreviewUnavailable,
}

impl fmt::Display for UcDriveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSharePath => write!(f, "Tautan UC Drive harus berformat /s/<kode>."),
            Self::PasscodeRequired => write!(
                f,
                "Tautan UC Drive ini dilindungi passcode. Hanya tautan publik tanpa passcode yang didukung."
            ),
            Self::InvalidPasscode => write!(f, "Passcode tautan UC Drive tidak cocok."),
            Self::Unavailable => {
                write!(f, "Tautan UC Drive tidak ditemukan, sudah kedaluwarsa, atau dihapus.")
            }
            Self::PreviewUnavailable => {
                write!(f, "Tautan putar video publik UC Drive tidak tersedia untuk berkas ini.")
            }
        }
    }
}

impl std::error::Error for UcDriveError {}

pub fn localize_err(lang: Lang, err: &anyhow::Error) -> String {
    if let Some(uc_err) = err.downcast_ref::<UcDriveError>() {
        let key = match uc_err {
            UcDriveError::InvalidSharePath => "ucdrive.err_invalid_path",
            UcDriveError::PasscodeRequired => "ucdrive.err_passcode_required",
            UcDriveError::InvalidPasscode => "ucdrive.err_invalid_passcode",
            UcDriveError::Unavailable => "ucdrive.err_unavailable",
            UcDriveError::PreviewUnavailable => "ucdrive.err_preview_unavailable",
        };
        return t(lang, key).to_string();
    }
    safe_err(err)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UcDriveTarget {
    pub share_url: String,
    pub pwd_id: String,
    pub passcode: String,
    pub api_base: &'static str,
    pub referer: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UcDriveFile {
    pub fid: String,
    pub share_fid_token: String,
    pub filename: String,
    pub size_bytes: u64,
    pub duration_secs: u64,
    pub format_type: String,
    pub obj_category: String,
    pub thumbnail_url: Option<String>,
    pub is_dir: bool,
}

#[derive(Debug, Clone)]
pub struct UcDriveShare {
    pub target: UcDriveTarget,
    pub title: String,
    pub stoken: String,
    pub files: Vec<UcDriveFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UcDrivePlayInfo {
    pub url: String,
    pub size_bytes: u64,
    pub duration_secs: u64,
    pub resolution: String,
    pub is_preview_truncated: bool,
}

#[derive(Debug, Clone)]
pub struct UcDriveDownload {
    pub title: String,
    pub file_path: PathBuf,
    pub size: u64,
    pub duration_secs: u64,
    pub is_preview_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    TaskId(String),
    SavedFid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskPollState {
    Pending,
    Completed(String),
    Failed(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthDownloadTarget {
    pub url: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFallbackAction {
    UsePublicPreview,
    TryAuthThenFallbackPreview,
}

enum AuthAttemptError {
    Fallback(&'static str),
    Fatal(anyhow::Error),
}

fn cookie_store() -> &'static Mutex<Option<String>> {
    static COOKIE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    COOKIE.get_or_init(|| Mutex::new(None))
}

pub fn init_cookie(cookie: Option<String>) {
    let cleaned = cookie
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty());
    let mut guard = cookie_store().lock().unwrap_or_else(|e| e.into_inner());
    *guard = cleaned;
}

pub fn has_cookie() -> bool {
    let guard = cookie_store().lock().unwrap_or_else(|e| e.into_inner());
    guard.as_deref().is_some_and(|s| !s.trim().is_empty())
}

fn current_cookie() -> Option<String> {
    let guard = cookie_store().lock().unwrap_or_else(|e| e.into_inner());
    guard.clone().filter(|s| !s.trim().is_empty())
}

fn is_uc_session_host(host: &str) -> bool {
    let clean = host.trim().trim_end_matches('.');
    !clean.is_empty()
        && !ssrf::is_forbidden_literal_host(clean)
        && (host_matches(clean, "ucweb.com") || host_matches(clean, "uc.cn"))
}

pub fn is_cookie_allowed_host(host: &str, download_cdn_host: Option<&str>) -> bool {
    let clean = host.trim().trim_end_matches('.');
    if clean.is_empty() || ssrf::is_forbidden_literal_host(clean) {
        return false;
    }
    if is_uc_session_host(clean) {
        return true;
    }
    download_cdn_host
        .map(|h| h.trim().trim_end_matches('.'))
        .filter(|h| !h.is_empty() && !ssrf::is_forbidden_literal_host(h))
        .is_some_and(|cdn| clean.eq_ignore_ascii_case(cdn))
}

pub fn should_send_cookie_to_url(raw_url: &str, download_cdn_host: Option<&str>) -> bool {
    Url::parse(raw_url)
        .ok()
        .filter(|u| u.scheme().eq_ignore_ascii_case("https"))
        .and_then(|u| {
            u.host_str()
                .map(|h| is_cookie_allowed_host(h, download_cdn_host))
        })
        .unwrap_or(false)
}

pub fn merge_cookie_header(existing: &str, set_cookies: &[&str]) -> String {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for part in existing.split(';') {
        let trimmed = part.trim();
        let Some((name, val)) = trimmed.split_once('=') else {
            continue;
        };
        let (name, val) = (name.trim(), val.trim());
        if name.is_empty()
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
            || val.chars().any(char::is_control)
        {
            continue;
        }
        if let Some(slot) = pairs.iter_mut().find(|(k, _)| k == name) {
            slot.1 = val.to_string();
        } else {
            pairs.push((name.to_string(), val.to_string()));
        }
    }

    for raw in set_cookies {
        let first = raw.split(';').next().unwrap_or("").trim();
        let Some((name, val)) = first.split_once('=') else {
            continue;
        };
        let (name, val) = (name.trim(), val.trim());
        if name.is_empty()
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
            || val.chars().any(char::is_control)
        {
            continue;
        }
        if val.is_empty() {
            pairs.retain(|(k, _)| k != name);
        } else if let Some(slot) = pairs.iter_mut().find(|(k, _)| k == name) {
            slot.1 = val.to_string();
        } else {
            pairs.push((name.to_string(), val.to_string()));
        }
    }

    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn absorb_set_cookies(resp: &Response) {
    let raw: Vec<&str> = resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    if raw.is_empty() {
        return;
    }
    let mut guard = cookie_store().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_deref() {
        let merged = merge_cookie_header(existing, &raw);
        if !merged.is_empty() {
            *guard = Some(merged);
        }
    }
}

fn is_auth_api_code(code: i64) -> bool {
    matches!(code, 401 | 403 | 31001..=31009)
}

fn extract_saved_fid(data: &Value) -> Option<String> {
    let save_as = data.get("save_as");
    let candidates = [
        save_as
            .and_then(|s| s.get("top_fids"))
            .and_then(Value::as_array)
            .and_then(|a| a.first()),
        save_as
            .and_then(|s| s.get("save_as_top_fids"))
            .and_then(Value::as_array)
            .and_then(|a| a.first()),
        save_as
            .and_then(|s| s.get("save_as_select_top_fids"))
            .and_then(Value::as_array)
            .and_then(|a| a.first()),
        save_as
            .and_then(|s| s.get("fids"))
            .and_then(Value::as_array)
            .and_then(|a| a.first()),
        data.get("top_fids")
            .and_then(Value::as_array)
            .and_then(|a| a.first()),
        data.get("fid"),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn parse_save_response(body: &Value) -> std::result::Result<SaveOutcome, &'static str> {
    if let Some(code) = body.get("code").and_then(Value::as_i64) {
        if code != 0 {
            return Err(if is_auth_api_code(code) {
                "auth_api_code"
            } else {
                "save_api_code"
            });
        }
    }
    let data = body.get("data").ok_or("save_missing_data")?;
    if data.get("finish").and_then(Value::as_bool) == Some(true) {
        if let Some(fid) = extract_saved_fid(data) {
            return Ok(SaveOutcome::SavedFid(fid));
        }
    }
    let task_id = data
        .get("task_id")
        .and_then(|v| {
            v.as_str()
                .map(|s| s.trim().to_string())
                .or_else(|| v.as_u64().map(|n| n.to_string()))
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty())
        .ok_or("save_missing_task_id")?;
    Ok(SaveOutcome::TaskId(task_id))
}

pub fn parse_task_response(body: &Value) -> std::result::Result<TaskPollState, &'static str> {
    if let Some(code) = body.get("code").and_then(Value::as_i64) {
        if code != 0 {
            return Err(if is_auth_api_code(code) {
                "auth_api_code"
            } else {
                "task_api_code"
            });
        }
    }
    let data = body.get("data").ok_or("task_missing_data")?;
    let status = data
        .get("status")
        .and_then(Value::as_i64)
        .ok_or("task_missing_status")?;
    match status {
        2 => extract_saved_fid(data)
            .map(TaskPollState::Completed)
            .ok_or("task_missing_fid"),
        0 | 1 => Ok(TaskPollState::Pending),
        other => Ok(TaskPollState::Failed(other)),
    }
}

pub fn parse_download_url_response(
    body: &Value,
) -> std::result::Result<AuthDownloadTarget, &'static str> {
    if let Some(code) = body.get("code").and_then(Value::as_i64) {
        if code != 0 {
            return Err(if is_auth_api_code(code) {
                "auth_api_code"
            } else {
                "download_api_code"
            });
        }
    }
    let data = body.get("data").ok_or("download_missing_data")?;
    let item = data
        .as_array()
        .and_then(|a| a.first())
        .or_else(|| data.is_object().then_some(data))
        .ok_or("download_missing_item")?;
    let raw_url = item
        .get("download_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("download_missing_url")?;
    let parsed = Url::parse(raw_url).map_err(|_| "download_invalid_url")?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed
            .host_str()
            .is_none_or(ssrf::is_forbidden_literal_host)
    {
        return Err("download_forbidden_host");
    }
    let size_bytes = item.get("size").and_then(Value::as_u64).unwrap_or(0);
    Ok(AuthDownloadTarget {
        url: parsed.to_string(),
        size_bytes,
    })
}

pub fn decide_download_strategy(
    has_cookie: bool,
    play: &UcDrivePlayInfo,
    file: &UcDriveFile,
    max_bytes: u64,
) -> AuthFallbackAction {
    let needs_full = play.is_preview_truncated
        || (play.resolution != "raw" && file.duration_secs == 0 && play.duration_secs >= 118);
    let fits_limit = file.size_bytes == 0 || file.size_bytes <= max_bytes;
    if has_cookie && needs_full && fits_limit {
        AuthFallbackAction::TryAuthThenFallbackPreview
    } else {
        AuthFallbackAction::UsePublicPreview
    }
}

async fn run_with_auth_fallback<FAuth, FPub, FutAuth, FutPub>(
    strategy: AuthFallbackAction,
    auth_fn: FAuth,
    public_fn: FPub,
) -> Result<UcDriveDownload>
where
    FAuth: FnOnce() -> FutAuth,
    FPub: FnOnce() -> FutPub,
    FutAuth: std::future::Future<Output = std::result::Result<UcDriveDownload, AuthAttemptError>>,
    FutPub: std::future::Future<Output = Result<UcDriveDownload>>,
{
    match strategy {
        AuthFallbackAction::UsePublicPreview => public_fn().await,
        AuthFallbackAction::TryAuthThenFallbackPreview => match auth_fn().await {
            Ok(dl) => Ok(dl),
            Err(AuthAttemptError::Fatal(e)) => Err(e),
            Err(AuthAttemptError::Fallback(reason)) => {
                tracing::warn!(
                    reason,
                    "Unduhan penuh UC Drive gagal; fallback ke preview publik 120 dtk"
                );
                public_fn().await
            }
        },
    }
}

fn host_matches(host: &str, domain: &str) -> bool {
    let clean = host.trim_end_matches('.');
    clean.eq_ignore_ascii_case(domain)
        || (clean.len() > domain.len() + 1
            && clean[clean.len() - domain.len()..].eq_ignore_ascii_case(domain)
            && clean.as_bytes()[clean.len() - domain.len() - 1] == b'.')
}

pub fn is_ucdrive_host(host: &str) -> bool {
    UCDRIVE_INTL_HOSTS
        .iter()
        .chain(UCDRIVE_CN_HOSTS.iter())
        .any(|d| host_matches(host, d))
}

pub fn is_ucdrive_url(raw: &str) -> bool {
    let Ok(clean) = omniget::validate_url(raw) else {
        return false;
    };
    let Ok(parsed) = Url::parse(&clean) else {
        return false;
    };
    parsed.host_str().is_some_and(is_ucdrive_host)
}

pub fn parse_ucdrive_url(raw: &str) -> Result<UcDriveTarget> {
    let clean = omniget::validate_url(raw)?;
    let parsed = Url::parse(&clean).context("URL UC Drive tidak valid")?;
    let host = parsed
        .host_str()
        .context("Host URL UC Drive tidak valid")?
        .to_ascii_lowercase();

    if ssrf::is_forbidden_literal_host(&host) {
        bail!("Tautan menuju alamat lokal tidak diizinkan.");
    }

    let (api_base, referer) = if UCDRIVE_INTL_HOSTS.iter().any(|d| host_matches(&host, d)) {
        (INTL_API_BASE, "https://uc-share.com/")
    } else if UCDRIVE_CN_HOSTS.iter().any(|d| host_matches(&host, d)) {
        (CN_API_BASE, "https://drive.uc.cn/")
    } else {
        bail!("Host bukan tautan UC Drive.");
    };

    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    let pwd_id = if segs.len() >= 2 && segs[0].eq_ignore_ascii_case("s") {
        segs[1].trim()
    } else {
        return Err(UcDriveError::InvalidSharePath.into());
    };

    if !(4..=64).contains(&pwd_id.len())
        || !pwd_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(UcDriveError::InvalidSharePath.into());
    }

    let passcode = parsed
        .query_pairs()
        .find_map(|(k, v)| {
            let kl = k.to_ascii_lowercase();
            (kl == "pwd" || kl == "passcode")
                .then(|| v.trim().to_string())
                .filter(|s| !s.is_empty() && s.len() <= 32)
        })
        .unwrap_or_default();

    Ok(UcDriveTarget {
        share_url: clean,
        pwd_id: pwd_id.to_string(),
        passcode,
        api_base,
        referer,
    })
}

pub fn is_video_file(file: &UcDriveFile) -> bool {
    if file.is_dir {
        return false;
    }
    if file.obj_category.eq_ignore_ascii_case("video") {
        return true;
    }
    if file.format_type.to_ascii_lowercase().starts_with("video/") {
        return true;
    }
    file.filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.trim().to_ascii_lowercase())
        .is_some_and(|ext| VIDEO_EXTS.contains(&ext.as_str()))
}

pub fn select_video_files(files: &[UcDriveFile]) -> Vec<UcDriveFile> {
    files.iter().filter(|f| is_video_file(f)).cloned().collect()
}

pub fn pick_default_video(videos: &[UcDriveFile], max_bytes: u64) -> Option<UcDriveFile> {
    videos
        .iter()
        .find(|f| f.size_bytes > 0 && f.size_bytes <= max_bytes)
        .or_else(|| videos.first())
        .cloned()
}

fn map_uc_code(code: i64) -> Option<UcDriveError> {
    match code {
        0 => None,
        41008 => Some(UcDriveError::PasscodeRequired),
        41007 => Some(UcDriveError::InvalidPasscode),
        41006 | 41009 | 41010 | 41011 | 41012 | 41019 | 41026 | 41028 | 41029 | 41031 => {
            Some(UcDriveError::Unavailable)
        }
        _ => None,
    }
}

fn parse_file_item(v: &Value) -> Option<UcDriveFile> {
    let fid = v.get("fid")?.as_str()?.trim();
    if fid.is_empty() {
        return None;
    }
    let is_dir = v.get("dir").and_then(Value::as_bool).unwrap_or(false)
        || v.get("file_type").and_then(Value::as_u64) == Some(0);
    let filename = v
        .get("file_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("video.mp4")
        .to_string();
    let share_fid_token = v
        .get("share_fid_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let size_bytes = v.get("size").and_then(Value::as_u64).unwrap_or(0);
    let duration_secs = v.get("duration").and_then(Value::as_u64).unwrap_or(0);
    let format_type = v
        .get("format_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let obj_category = v
        .get("obj_category")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let thumbnail_url = v
        .get("thumbnail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .map(str::to_string);

    Some(UcDriveFile {
        fid: fid.to_string(),
        share_fid_token,
        filename,
        size_bytes,
        duration_secs,
        format_type,
        obj_category,
        thumbnail_url,
        is_dir,
    })
}

fn parse_file_list(arr: Option<&Vec<Value>>) -> Vec<UcDriveFile> {
    arr.map(|list| list.iter().filter_map(parse_file_item).collect())
        .unwrap_or_default()
}

pub fn parse_v2_detail_response(body: &Value, target: &UcDriveTarget) -> Result<UcDriveShare> {
    if let Some(code) = body.get("code").and_then(Value::as_i64) {
        if let Some(uc_err) = map_uc_code(code) {
            return Err(uc_err.into());
        }
        if code != 0 {
            bail!("API UC Drive mengembalikan kode kesalahan {code}");
        }
    }

    let data = body
        .get("data")
        .context("Respon v2/detail UC Drive tidak memiliki bidang data")?;
    let token_info = data.get("token_info");
    let detail_info = data.get("detail_info");

    let stoken = token_info
        .and_then(|t| t.get("stoken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("stoken UC Drive tidak ditemukan")?
        .to_string();

    let title = detail_info
        .and_then(|d| d.get("share"))
        .and_then(|s| s.get("title"))
        .and_then(Value::as_str)
        .or_else(|| {
            token_info
                .and_then(|t| t.get("title"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("UC Drive")
        .to_string();

    let mut files = parse_file_list(
        detail_info
            .and_then(|d| d.get("list"))
            .and_then(Value::as_array),
    );
    if files.is_empty() {
        if let Some(first) = detail_info
            .and_then(|d| d.get("share"))
            .and_then(|s| s.get("first_file"))
            .and_then(parse_file_item)
        {
            files.push(first);
        }
    }

    Ok(UcDriveShare {
        target: target.clone(),
        title,
        stoken,
        files,
    })
}

pub fn parse_folder_detail_response(body: &Value) -> Result<Vec<UcDriveFile>> {
    if let Some(code) = body.get("code").and_then(Value::as_i64) {
        if let Some(uc_err) = map_uc_code(code) {
            return Err(uc_err.into());
        }
        if code != 0 {
            bail!("API daftar folder UC Drive gagal (kode {code})");
        }
    }
    Ok(parse_file_list(
        body.get("data")
            .and_then(|d| d.get("list"))
            .and_then(Value::as_array),
    ))
}

fn extract_balanced_json_object(s: &str, open_brace_idx: usize) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.get(open_brace_idx) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escape = false;
    for (rel, &b) in bytes[open_brace_idx..].iter().enumerate() {
        if in_str {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&s[open_brace_idx..=open_brace_idx + rel]);
                }
            }
            _ => {}
        }
    }
    None
}

pub fn parse_ssr_initial_data(html: &str, target: &UcDriveTarget) -> Result<UcDriveShare> {
    let init_val = if let Some(pos) = html.find("__INITIAL_PROPS__") {
        let brace = html[pos..]
            .find('{')
            .map(|r| pos + r)
            .context("JSON __INITIAL_PROPS__ tidak ditemukan")?;
        let raw = extract_balanced_json_object(html, brace)
            .context("JSON __INITIAL_PROPS__ tidak lengkap")?;
        let parsed: Value =
            serde_json::from_str(raw).context("Gagal membaca JSON __INITIAL_PROPS__")?;
        parsed.get("initialData").cloned().unwrap_or(parsed)
    } else if let Some(pos) = html.find("\"initialData\"") {
        let brace = html[pos..]
            .find('{')
            .map(|r| pos + r)
            .context("Objek initialData tidak ditemukan")?;
        let raw =
            extract_balanced_json_object(html, brace).context("JSON initialData tidak lengkap")?;
        serde_json::from_str(raw).context("Gagal membaca JSON initialData")?
    } else {
        bail!("Data SSR initialData UC Drive tidak ditemukan pada halaman");
    };

    if let Some(code) = init_val.get("code").and_then(Value::as_i64) {
        if let Some(uc_err) = map_uc_code(code) {
            return Err(uc_err.into());
        }
        if code != 0 {
            bail!("Halaman UC Drive mengembalikan kode {code}");
        }
    }

    let stoken_detail = init_val.get("stokenDetail");
    let share_detail = init_val.get("shareDetail");

    let stoken = stoken_detail
        .and_then(|s| s.get("stoken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("stoken tidak ditemukan pada SSR UC Drive")?
        .to_string();

    let title = share_detail
        .and_then(|d| d.get("share"))
        .and_then(|s| s.get("title"))
        .and_then(Value::as_str)
        .or_else(|| {
            stoken_detail
                .and_then(|s| s.get("title"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("UC Drive")
        .to_string();

    let mut files = parse_file_list(
        share_detail
            .and_then(|d| d.get("list"))
            .and_then(Value::as_array),
    );
    if files.is_empty() {
        if let Some(first) = share_detail
            .and_then(|d| d.get("share"))
            .and_then(|s| s.get("first_file"))
            .and_then(parse_file_item)
        {
            files.push(first);
        }
    }

    Ok(UcDriveShare {
        target: target.clone(),
        title,
        stoken,
        files,
    })
}

pub fn parse_video_preview_response(
    body: &Value,
    orig_duration_secs: u64,
) -> Result<UcDrivePlayInfo> {
    if let Some(code) = body.get("code").and_then(Value::as_i64) {
        if let Some(uc_err) = map_uc_code(code) {
            return Err(uc_err.into());
        }
        if code != 0 {
            return Err(UcDriveError::PreviewUnavailable.into());
        }
    }

    let play_info = body
        .get("data")
        .and_then(|d| d.get("play_info"))
        .ok_or(UcDriveError::PreviewUnavailable)?;
    let url = play_info
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or(UcDriveError::PreviewUnavailable)?;

    let parsed = Url::parse(url).map_err(|_| UcDriveError::PreviewUnavailable)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed
            .host_str()
            .is_none_or(ssrf::is_forbidden_literal_host)
    {
        bail!("Tautan media UC Drive menuju alamat tidak valid.");
    }

    let size_bytes = play_info.get("size").and_then(Value::as_u64).unwrap_or(0);
    let duration_secs = play_info
        .get("duration")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let resolution = play_info
        .get("resolution")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    // UC Drive's public non-login video_preview trims videos longer than 120s to low/120s.
    let is_preview_truncated = resolution != "raw"
        && orig_duration_secs > 0
        && duration_secs > 0
        && duration_secs + 2 < orig_duration_secs;

    Ok(UcDrivePlayInfo {
        url: parsed.to_string(),
        size_bytes,
        duration_secs,
        resolution,
        is_preview_truncated,
    })
}

fn no_redirect_client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let built = Client::builder()
        .user_agent(MOBILE_UA)
        .connect_timeout(CONNECT_TIMEOUT)
        // Follow redirects manually so every hop goes through DNS SSRF validation.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("Gagal membuat HTTP client UC Drive")?;
    Ok(CLIENT.get_or_init(|| built))
}

async fn get_public_with_redirects(
    raw_url: &str,
    referer: Option<&str>,
    accept: &str,
    req_timeout: Duration,
    cancel: &CancellationToken,
    deadline: TokioInstant,
) -> Result<(Response, String)> {
    get_with_redirects_inner(
        raw_url,
        referer,
        accept,
        req_timeout,
        cancel,
        deadline,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn get_with_redirects_inner(
    raw_url: &str,
    referer: Option<&str>,
    accept: &str,
    req_timeout: Duration,
    cancel: &CancellationToken,
    deadline: TokioInstant,
    cookie: Option<&str>,
    download_cdn_host: Option<&str>,
) -> Result<(Response, String)> {
    let client = no_redirect_client()?;
    let mut current = ssrf::validate_public_url(raw_url).await?;

    for hop in 0..=MAX_REDIRECTS {
        let mut req = client
            .get(&current)
            .header(USER_AGENT, MOBILE_UA)
            .header("Accept", accept)
            .timeout(req_timeout);
        if let Some(r) = referer {
            req = req.header(REFERER, r);
        }
        let mut sent_cookie = false;
        if let Some(raw_cookie) = cookie {
            if should_send_cookie_to_url(&current, download_cdn_host) {
                let hv = HeaderValue::from_str(raw_cookie)
                    .map_err(|_| anyhow!("Header cookie sesi UC Drive tidak valid"))?;
                req = req.header(COOKIE, hv);
                sent_cookie = true;
            }
        }

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
            _ = tokio::time::sleep_until(deadline) => return Err(OmnigetError::Timeout.into()),
            res = req.send() => res.map_err(|e| anyhow!("Gagal menghubungi server UC Drive: {}", e.without_url()))?,
        };

        if sent_cookie
            && Url::parse(&current)
                .ok()
                .and_then(|u| u.host_str().map(is_uc_session_host))
                .unwrap_or(false)
        {
            absorb_set_cookies(&resp);
        }

        if resp.status().is_redirection() {
            if hop == MAX_REDIRECTS {
                bail!("Terlalu banyak redirect dari server UC Drive");
            }
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("Redirect UC Drive tanpa header Location")?;
            let next = Url::parse(&current)
                .ok()
                .and_then(|base| base.join(loc).ok())
                .context("URL redirect UC Drive tidak valid")?;
            current = ssrf::validate_public_url(next.as_str()).await?;
            continue;
        }

        return Ok((resp, current));
    }

    bail!("Terlalu banyak redirect dari server UC Drive")
}

async fn post_uc_authed_json(
    url: &str,
    referer: &str,
    cookie: &str,
    payload: &Value,
    req_timeout: Duration,
    cancel: &CancellationToken,
    deadline: TokioInstant,
) -> std::result::Result<Value, AuthAttemptError> {
    let validated = ssrf::validate_public_url(url)
        .await
        .map_err(|_| AuthAttemptError::Fallback("ssrf_blocked"))?;
    if !should_send_cookie_to_url(&validated, None) {
        return Err(AuthAttemptError::Fallback("cookie_host_denied"));
    }
    let cookie_hv = HeaderValue::from_str(cookie)
        .map_err(|_| AuthAttemptError::Fallback("invalid_cookie_header"))?;
    let client = no_redirect_client().map_err(|_| AuthAttemptError::Fallback("client_init"))?;
    let origin = referer.trim_end_matches('/');

    let req = client
        .post(&validated)
        .header(USER_AGENT, MOBILE_UA)
        .header(REFERER, referer)
        .header(ORIGIN, origin)
        .header("Accept", "application/json, text/plain, */*")
        .header(COOKIE, cookie_hv)
        .json(payload)
        .timeout(req_timeout);

    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AuthAttemptError::Fatal(OmnigetError::Cancelled.into())),
        _ = tokio::time::sleep_until(deadline) => return Err(AuthAttemptError::Fatal(OmnigetError::Timeout.into())),
        res = req.send() => res.map_err(|_| AuthAttemptError::Fallback("network_error"))?,
    };

    absorb_set_cookies(&resp);
    let status = resp.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Err(AuthAttemptError::Fallback("auth_http_401_403"));
    }
    let text = read_bounded_text(resp, MAX_HTML_BYTES, cancel, deadline)
        .await
        .map_err(|e| {
            if e.downcast_ref::<OmnigetError>().is_some() {
                AuthAttemptError::Fatal(e)
            } else {
                AuthAttemptError::Fallback("read_body_failed")
            }
        })?;
    if !status.is_success() {
        return Err(AuthAttemptError::Fallback("auth_http_error"));
    }
    let body: Value =
        serde_json::from_str(&text).map_err(|_| AuthAttemptError::Fallback("invalid_json"))?;
    Ok(body)
}

async fn get_uc_authed_json(
    url: &str,
    referer: &str,
    cookie: &str,
    req_timeout: Duration,
    cancel: &CancellationToken,
    deadline: TokioInstant,
) -> std::result::Result<Value, AuthAttemptError> {
    let validated = ssrf::validate_public_url(url)
        .await
        .map_err(|_| AuthAttemptError::Fallback("ssrf_blocked"))?;
    if !should_send_cookie_to_url(&validated, None) {
        return Err(AuthAttemptError::Fallback("cookie_host_denied"));
    }
    let cookie_hv = HeaderValue::from_str(cookie)
        .map_err(|_| AuthAttemptError::Fallback("invalid_cookie_header"))?;
    let client = no_redirect_client().map_err(|_| AuthAttemptError::Fallback("client_init"))?;

    let req = client
        .get(&validated)
        .header(USER_AGENT, MOBILE_UA)
        .header(REFERER, referer)
        .header("Accept", "application/json, text/plain, */*")
        .header(COOKIE, cookie_hv)
        .timeout(req_timeout);

    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AuthAttemptError::Fatal(OmnigetError::Cancelled.into())),
        _ = tokio::time::sleep_until(deadline) => return Err(AuthAttemptError::Fatal(OmnigetError::Timeout.into())),
        res = req.send() => res.map_err(|_| AuthAttemptError::Fallback("network_error"))?,
    };

    absorb_set_cookies(&resp);
    let status = resp.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Err(AuthAttemptError::Fallback("auth_http_401_403"));
    }
    let text = read_bounded_text(resp, MAX_HTML_BYTES, cancel, deadline)
        .await
        .map_err(|e| {
            if e.downcast_ref::<OmnigetError>().is_some() {
                AuthAttemptError::Fatal(e)
            } else {
                AuthAttemptError::Fallback("read_body_failed")
            }
        })?;
    if !status.is_success() {
        return Err(AuthAttemptError::Fallback("auth_http_error"));
    }
    let body: Value =
        serde_json::from_str(&text).map_err(|_| AuthAttemptError::Fallback("invalid_json"))?;
    Ok(body)
}

async fn best_effort_delete_saved_file(api_base: &str, referer: &str, saved_fid: &str) {
    let Some(cookie) = current_cookie() else {
        return;
    };
    let url = format!("{api_base}/1/clouddrive/file/delete?pr=UCBrowser&fr=pc");
    let payload = json!({
        "action_type": 2,
        "filelist": [saved_fid],
        "exclude_fids": []
    });
    // Use a fresh token so cleanup still runs even if the user cancelled the download.
    let cleanup_cancel = CancellationToken::new();
    let deadline = TokioInstant::now() + AUTH_DELETE_TIMEOUT;
    if let Err(err) = post_uc_authed_json(
        &url,
        referer,
        &cookie,
        &payload,
        AUTH_DELETE_TIMEOUT,
        &cleanup_cancel,
        deadline,
    )
    .await
    {
        let reason = match err {
            AuthAttemptError::Fallback(r) => r,
            AuthAttemptError::Fatal(_) => "delete_timeout",
        };
        tracing::warn!(reason, "Gagal menghapus salinan sementara UC Drive");
    }
}

async fn read_bounded_text(
    resp: Response,
    max_bytes: usize,
    cancel: &CancellationToken,
    deadline: TokioInstant,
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
        let chunk = chunk.context("Gagal membaca respon UC Drive")?;
        if buf.len() + chunk.len() > max_bytes {
            let take = max_bytes.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..take]);
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn fetch_v2_detail(
    target: &UcDriveTarget,
    cancel: &CancellationToken,
) -> Result<UcDriveShare> {
    let url = format!(
        "{}/1/clouddrive/share/sharepage/v2/detail?pr=UCBrowser&fr=pc",
        target.api_base
    );
    let validated = ssrf::validate_public_url(&url).await?;
    let client = no_redirect_client()?;
    let deadline = TokioInstant::now() + API_TIMEOUT;
    let origin = target.referer.trim_end_matches('/');

    let payload = json!({
        "pwd_id": target.pwd_id,
        "passcode": target.passcode,
        "force": 0,
        "page": 1,
        "size": 50,
        "fetch_banner": 0,
        "fetch_share": 1,
        "fetch_total": 1,
        "sort": ""
    });

    let req = client
        .post(&validated)
        .header(USER_AGENT, MOBILE_UA)
        .header(REFERER, target.referer)
        .header(ORIGIN, origin)
        .header("Accept", "application/json, text/plain, */*")
        .json(&payload)
        .timeout(API_TIMEOUT);

    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(OmnigetError::Cancelled.into()),
        _ = tokio::time::sleep_until(deadline) => return Err(OmnigetError::Timeout.into()),
        res = req.send() => res.map_err(|e| anyhow!("Gagal menghubungi API UC Drive: {}", e.without_url()))?,
    };

    let status = resp.status();
    let text = read_bounded_text(resp, MAX_HTML_BYTES, cancel, deadline).await?;
    let body: Value = serde_json::from_str(&text).with_context(|| {
        format!(
            "Respon v2/detail UC Drive bukan JSON (HTTP {})",
            status.as_u16()
        )
    })?;
    parse_v2_detail_response(&body, target)
}

async fn fetch_ssr_fallback(
    target: &UcDriveTarget,
    cancel: &CancellationToken,
) -> Result<UcDriveShare> {
    let deadline = TokioInstant::now() + API_TIMEOUT;
    let (resp, _) = get_public_with_redirects(
        &target.share_url,
        None,
        "text/html,application/xhtml+xml,*/*;q=0.8",
        API_TIMEOUT,
        cancel,
        deadline,
    )
    .await?;
    if !resp.status().is_success() {
        bail!(
            "Halaman UC Drive mengembalikan HTTP {}",
            resp.status().as_u16()
        );
    }
    let html = read_bounded_text(resp, MAX_HTML_BYTES, cancel, deadline).await?;
    parse_ssr_initial_data(&html, target)
}

async fn fetch_folder_entries(
    target: &UcDriveTarget,
    stoken: &str,
    pdir_fid: &str,
    cancel: &CancellationToken,
) -> Result<Vec<UcDriveFile>> {
    let mut url = Url::parse(&format!(
        "{}/1/clouddrive/share/sharepage/detail",
        target.api_base
    ))
    .context("URL detail UC Drive tidak valid")?;
    url.query_pairs_mut()
        .append_pair("pr", "UCBrowser")
        .append_pair("fr", "pc")
        .append_pair("pwd_id", &target.pwd_id)
        .append_pair("stoken", stoken)
        .append_pair("pdir_fid", pdir_fid)
        .append_pair("force", "0")
        .append_pair("_page", "1")
        .append_pair("_size", "50")
        .append_pair("_fetch_banner", "0")
        .append_pair("_fetch_share", "0")
        .append_pair("_fetch_total", "1")
        .append_pair("_sort", "");

    let deadline = TokioInstant::now() + API_TIMEOUT;
    let (resp, _) = get_public_with_redirects(
        url.as_str(),
        Some(target.referer),
        "application/json, text/plain, */*",
        API_TIMEOUT,
        cancel,
        deadline,
    )
    .await?;
    let status = resp.status();
    let text = read_bounded_text(resp, MAX_HTML_BYTES, cancel, deadline).await?;
    let body: Value = serde_json::from_str(&text).with_context(|| {
        format!(
            "Respon folder UC Drive bukan JSON (HTTP {})",
            status.as_u16()
        )
    })?;
    parse_folder_detail_response(&body)
}

pub async fn resolve_share(raw_url: &str, cancel: &CancellationToken) -> Result<UcDriveShare> {
    let target = parse_ucdrive_url(raw_url)?;
    ssrf::validate_public_url(&target.share_url).await?;

    let mut share = match fetch_v2_detail(&target, cancel).await {
        Ok(s) => s,
        Err(e) if e.downcast_ref::<OmnigetError>().is_some() => return Err(e),
        Err(e) if e.downcast_ref::<UcDriveError>().is_some() => return Err(e),
        Err(_) => fetch_ssr_fallback(&target, cancel).await?,
    };

    let mut files = Vec::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    for item in share.files.drain(..) {
        if item.is_dir {
            queue.push_back((item.fid, 1));
        } else {
            files.push(item);
        }
    }

    let mut req_count = 0usize;
    while let Some((dir_fid, depth)) = queue.pop_front() {
        if depth > MAX_FOLDER_DEPTH
            || req_count >= MAX_FOLDER_REQUESTS
            || files.len() >= MAX_COLLECTED_FILES
        {
            break;
        }
        req_count += 1;
        let entries = fetch_folder_entries(&share.target, &share.stoken, &dir_fid, cancel).await?;
        for entry in entries {
            if files.len() >= MAX_COLLECTED_FILES {
                break;
            }
            if entry.is_dir {
                if depth < MAX_FOLDER_DEPTH {
                    queue.push_back((entry.fid, depth + 1));
                }
            } else {
                files.push(entry);
            }
        }
    }

    share.files = files;
    Ok(share)
}

pub async fn resolve_video_play_url(
    share: &UcDriveShare,
    file: &UcDriveFile,
    cancel: &CancellationToken,
) -> Result<UcDrivePlayInfo> {
    if file.share_fid_token.is_empty() {
        return Err(UcDriveError::PreviewUnavailable.into());
    }
    let mut url = Url::parse(&format!(
        "{}/1/clouddrive/share/sharepage/video_preview",
        share.target.api_base
    ))
    .context("URL video_preview UC Drive tidak valid")?;
    url.query_pairs_mut()
        .append_pair("pr", "UCBrowser")
        .append_pair("fr", "pc")
        .append_pair("pwd_id", &share.target.pwd_id)
        .append_pair("stoken", &share.stoken)
        .append_pair("fid", &file.fid)
        .append_pair("fid_token", &file.share_fid_token);

    let deadline = TokioInstant::now() + API_TIMEOUT;
    let (resp, _) = get_public_with_redirects(
        url.as_str(),
        Some(share.target.referer),
        "application/json, text/plain, */*",
        API_TIMEOUT,
        cancel,
        deadline,
    )
    .await?;
    let status = resp.status();
    let text = read_bounded_text(resp, MAX_HTML_BYTES, cancel, deadline).await?;
    let body: Value = serde_json::from_str(&text).with_context(|| {
        format!(
            "Respon video_preview UC Drive bukan JSON (HTTP {})",
            status.as_u16()
        )
    })?;
    let play = parse_video_preview_response(&body, file.duration_secs)?;
    ssrf::validate_public_url(&play.url).await?;
    Ok(play)
}

fn sanitize_video_filename(name: &str) -> String {
    let base: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(100)
        .collect();
    let trimmed = base.trim_matches('.');
    if trimmed.is_empty() {
        return "ucdrive_video.mp4".to_string();
    }
    let has_video_ext = trimmed
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .is_some_and(|e| matches!(e.as_str(), "mp4" | "mkv" | "webm" | "mov"));
    if has_video_ext {
        trimmed.to_string()
    } else {
        format!("{trimmed}.mp4")
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_response_to_file(
    resp: Response,
    share: &UcDriveShare,
    file: &UcDriveFile,
    out_dir: &Path,
    max_bytes: u64,
    deadline: TokioInstant,
    cancel: &CancellationToken,
    duration_secs: u64,
    is_preview_truncated: bool,
) -> Result<UcDriveDownload> {
    if !resp.status().is_success() {
        bail!(
            "Server video UC Drive mengembalikan HTTP {}",
            resp.status().as_u16()
        );
    }

    let ctype = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ctype.contains("text/html")
        || ctype.starts_with("image/")
        || ctype.contains("text/plain")
        || ctype.contains("application/json")
    {
        bail!("Respon UC Drive bukan berkas video ({ctype})");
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

    tokio::fs::create_dir_all(out_dir)
        .await
        .context("Gagal membuat folder unduhan UC Drive")?;
    let safe_name = sanitize_video_filename(&file.filename);
    let dest = out_dir.join(&safe_name);
    let mut out = tokio::fs::File::create(&dest).await?;
    let mut written = 0u64;
    let mut stream = resp.bytes_stream();

    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                drop(out);
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(OmnigetError::Cancelled.into());
            }
            _ = tokio::time::sleep_until(deadline) => {
                drop(out);
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(OmnigetError::Timeout.into());
            }
            item = stream.next() => item,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.context("Koneksi terputus saat mengunduh video UC Drive")?;
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            drop(out);
            let _ = tokio::fs::remove_file(&dest).await;
            bail!(
                "Ukuran video melebihi batas {} MB",
                (max_bytes / 1_048_576).max(1)
            );
        }
        out.write_all(&chunk).await?;
    }

    out.flush().await?;
    if written == 0 {
        let _ = tokio::fs::remove_file(&dest).await;
        bail!("Berkas video UC Drive kosong (0 byte)");
    }

    Ok(UcDriveDownload {
        title: if file.filename.trim().is_empty() {
            share.title.clone()
        } else {
            file.filename.clone()
        },
        file_path: dest,
        size: written,
        duration_secs: if duration_secs > 0 {
            duration_secs
        } else {
            file.duration_secs
        },
        is_preview_truncated,
    })
}

async fn try_download_authenticated(
    share: &UcDriveShare,
    file: &UcDriveFile,
    out_dir: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> std::result::Result<UcDriveDownload, AuthAttemptError> {
    let Some(initial_cookie) = current_cookie() else {
        return Err(AuthAttemptError::Fallback("no_cookie"));
    };
    if file.share_fid_token.is_empty() {
        return Err(AuthAttemptError::Fallback("missing_fid_token"));
    }
    if file.size_bytes > max_bytes {
        return Err(AuthAttemptError::Fallback("full_file_over_limit"));
    }

    let deadline = TokioInstant::now() + Duration::from_secs(timeout_secs.max(30));
    let save_url = format!(
        "{}/1/clouddrive/share/sharepage/save?pr=UCBrowser&fr=pc",
        share.target.api_base
    );
    let save_payload = json!({
        "fid_list": [&file.fid],
        "fid_token_list": [&file.share_fid_token],
        "to_pdir_fid": "0",
        "pwd_id": &share.target.pwd_id,
        "stoken": &share.stoken,
        "pdir_fid": "0",
        "scene": "link"
    });
    let save_body = post_uc_authed_json(
        &save_url,
        share.target.referer,
        &initial_cookie,
        &save_payload,
        API_TIMEOUT,
        cancel,
        deadline,
    )
    .await?;
    let save_outcome = parse_save_response(&save_body).map_err(AuthAttemptError::Fallback)?;

    let saved_fid = match save_outcome {
        SaveOutcome::SavedFid(fid) => fid,
        SaveOutcome::TaskId(task_id) => {
            let poll_deadline = (TokioInstant::now() + AUTH_TASK_TIMEOUT).min(deadline);
            let mut retry_index = 0u32;
            loop {
                let Some(cookie) = current_cookie() else {
                    return Err(AuthAttemptError::Fallback("no_cookie"));
                };
                let mut task_url =
                    Url::parse(&format!("{}/1/clouddrive/task", share.target.api_base))
                        .map_err(|_| AuthAttemptError::Fallback("invalid_task_url"))?;
                task_url
                    .query_pairs_mut()
                    .append_pair("pr", "UCBrowser")
                    .append_pair("fr", "pc")
                    .append_pair("task_id", &task_id)
                    .append_pair("retry_index", &retry_index.to_string());

                let task_body = match get_uc_authed_json(
                    task_url.as_str(),
                    share.target.referer,
                    &cookie,
                    API_TIMEOUT,
                    cancel,
                    poll_deadline,
                )
                .await
                {
                    Ok(v) => v,
                    Err(AuthAttemptError::Fatal(e))
                        if matches!(
                            e.downcast_ref::<OmnigetError>(),
                            Some(OmnigetError::Timeout)
                        ) && TokioInstant::now() < deadline =>
                    {
                        return Err(AuthAttemptError::Fallback("task_timeout"));
                    }
                    Err(e) => return Err(e),
                };

                match parse_task_response(&task_body).map_err(AuthAttemptError::Fallback)? {
                    TaskPollState::Completed(fid) => break fid,
                    TaskPollState::Failed(_) => {
                        return Err(AuthAttemptError::Fallback("task_failed"));
                    }
                    TaskPollState::Pending => {
                        retry_index = retry_index.saturating_add(1);
                        let sleep_until =
                            (TokioInstant::now() + AUTH_TASK_POLL_INTERVAL).min(poll_deadline);
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(AuthAttemptError::Fatal(OmnigetError::Cancelled.into())),
                            _ = tokio::time::sleep_until(sleep_until) => {
                                if TokioInstant::now() >= poll_deadline {
                                    if TokioInstant::now() >= deadline {
                                        return Err(AuthAttemptError::Fatal(OmnigetError::Timeout.into()));
                                    }
                                    return Err(AuthAttemptError::Fallback("task_timeout"));
                                }
                            }
                        }
                    }
                }
            }
        }
    };

    let result = async {
        let Some(dl_cookie) = current_cookie() else {
            return Err(AuthAttemptError::Fallback("no_cookie"));
        };
        let dl_api_url = format!(
            "{}/1/clouddrive/file/download?pr=UCBrowser&fr=pc",
            share.target.api_base
        );
        let dl_payload = json!({ "fids": [&saved_fid] });
        let dl_body = post_uc_authed_json(
            &dl_api_url,
            share.target.referer,
            &dl_cookie,
            &dl_payload,
            API_TIMEOUT,
            cancel,
            deadline,
        )
        .await?;
        let target = parse_download_url_response(&dl_body).map_err(AuthAttemptError::Fallback)?;
        if target.size_bytes > max_bytes {
            return Err(AuthAttemptError::Fallback("full_file_over_limit"));
        }

        let cdn_host = Url::parse(&target.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .ok_or(AuthAttemptError::Fallback("download_invalid_url"))?;
        let remaining = deadline.saturating_duration_since(TokioInstant::now());
        let stream_cookie = current_cookie();
        let (resp, _) = get_with_redirects_inner(
            &target.url,
            Some(share.target.referer),
            "video/*,application/octet-stream;q=0.9,*/*;q=0.5",
            remaining,
            cancel,
            deadline,
            stream_cookie.as_deref(),
            Some(cdn_host.as_str()),
        )
        .await
        .map_err(|e| {
            if e.downcast_ref::<OmnigetError>().is_some() {
                AuthAttemptError::Fatal(e)
            } else {
                AuthAttemptError::Fallback("auth_download_request_failed")
            }
        })?;

        if matches!(resp.status().as_u16(), 401 | 403) {
            return Err(AuthAttemptError::Fallback("auth_http_401_403"));
        }
        stream_response_to_file(
            resp,
            share,
            file,
            out_dir,
            max_bytes,
            deadline,
            cancel,
            file.duration_secs,
            false,
        )
        .await
        .map_err(|e| {
            if e.downcast_ref::<OmnigetError>().is_some() {
                AuthAttemptError::Fatal(e)
            } else if e.to_string().contains("melebihi batas") {
                AuthAttemptError::Fallback("full_file_over_limit")
            } else {
                AuthAttemptError::Fallback("auth_stream_failed")
            }
        })
    }
    .await;

    best_effort_delete_saved_file(share.target.api_base, share.target.referer, &saved_fid).await;
    result
}

async fn download_public_preview(
    share: &UcDriveShare,
    file: &UcDriveFile,
    play: &UcDrivePlayInfo,
    out_dir: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<UcDriveDownload> {
    if play.size_bytes > max_bytes {
        bail!(
            "Ukuran video ({:.1} MB) melebihi batas {} MB",
            play.size_bytes as f64 / 1_048_576.0,
            (max_bytes / 1_048_576).max(1)
        );
    }

    let deadline = TokioInstant::now() + Duration::from_secs(timeout_secs.max(30));
    let remaining = deadline.saturating_duration_since(TokioInstant::now());
    let (resp, _) = get_public_with_redirects(
        &play.url,
        Some(share.target.referer),
        "video/*,application/octet-stream;q=0.9,*/*;q=0.5",
        remaining,
        cancel,
        deadline,
    )
    .await?;

    stream_response_to_file(
        resp,
        share,
        file,
        out_dir,
        max_bytes,
        deadline,
        cancel,
        play.duration_secs,
        play.is_preview_truncated,
    )
    .await
}

pub async fn download_resolved_video(
    share: &UcDriveShare,
    file: &UcDriveFile,
    play: &UcDrivePlayInfo,
    out_dir: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<UcDriveDownload> {
    let cookie_present = has_cookie();
    let strategy = decide_download_strategy(cookie_present, play, file, max_bytes);
    if cookie_present && play.is_preview_truncated && file.size_bytes > max_bytes {
        tracing::warn!(
            reason = "full_file_over_limit",
            "Ukuran video penuh UC Drive melebihi batas; fallback ke preview publik 120 dtk"
        );
    }
    run_with_auth_fallback(
        strategy,
        || try_download_authenticated(share, file, out_dir, max_bytes, timeout_secs, cancel),
        || download_public_preview(share, file, play, out_dir, max_bytes, timeout_secs, cancel),
    )
    .await
}

pub async fn download_video_file(
    share: &UcDriveShare,
    file: &UcDriveFile,
    out_dir: &Path,
    max_bytes: u64,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<UcDriveDownload> {
    match resolve_video_play_url(share, file, cancel).await {
        Ok(play) => {
            download_resolved_video(share, file, &play, out_dir, max_bytes, timeout_secs, cancel)
                .await
        }
        Err(e)
            if matches!(
                e.downcast_ref::<UcDriveError>(),
                Some(UcDriveError::PreviewUnavailable)
            ) && has_cookie()
                && (file.size_bytes == 0 || file.size_bytes <= max_bytes) =>
        {
            match try_download_authenticated(share, file, out_dir, max_bytes, timeout_secs, cancel)
                .await
            {
                Ok(dl) => Ok(dl),
                Err(AuthAttemptError::Fatal(fe)) => Err(fe),
                Err(AuthAttemptError::Fallback(reason)) => {
                    tracing::warn!(
                        reason,
                        "Unduhan penuh UC Drive gagal saat preview publik tidak tersedia"
                    );
                    Err(e)
                }
            }
        }
        Err(e) => Err(e),
    }
}

pub fn preview_note(lang: Lang, play_duration_secs: u64, truncated: bool) -> String {
    if !truncated {
        return String::new();
    }
    tf(
        lang,
        "ucdrive.preview_note",
        &[&play_duration_secs.to_string()],
    )
}

#[derive(Clone)]
struct CachedShareEntry {
    share: UcDriveShare,
    videos: Vec<UcDriveFile>,
    uid: u64,
    created: Instant,
}

fn share_cache() -> &'static Mutex<HashMap<String, CachedShareEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedShareEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn put_cached_share(share: UcDriveShare, videos: Vec<UcDriveFile>, uid: u64) -> String {
    let mut map = share_cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    map.retain(|_, v| now.duration_since(v.created) < CACHE_TTL);
    if map.len() >= MAX_CACHE_ENTRIES {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, v)| v.created)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }

    let seed = format!("{}:{uid}:{}", share.target.pwd_id, map.len());
    for salt in 0u32..1000 {
        let mut h = DefaultHasher::new();
        seed.hash(&mut h);
        salt.hash(&mut h);
        let id = format!("{:08x}", (h.finish() & 0xffff_ffff) as u32);
        if !map.contains_key(&id) {
            map.insert(
                id.clone(),
                CachedShareEntry {
                    share,
                    videos,
                    uid,
                    created: now,
                },
            );
            return id;
        }
    }
    let fallback = format!("{:08x}", now.elapsed().as_nanos() as u32);
    map.insert(
        fallback.clone(),
        CachedShareEntry {
            share,
            videos,
            uid,
            created: now,
        },
    );
    fallback
}

pub fn get_cached_share(cid: &str, uid: u64) -> Option<(UcDriveShare, Vec<UcDriveFile>)> {
    let mut map = share_cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    map.retain(|_, v| now.duration_since(v.created) < CACHE_TTL);
    let entry = map.get(cid)?;
    if entry.uid != uid {
        return None;
    }
    Some((entry.share.clone(), entry.videos.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSR_FOLDER_FIXTURE: &str = r#"<html><head><title>CHINDO MANDA - Pembagian UC Drive</title></head><body><script>window.__INITIAL_PROPS__={"initialData":{"shareDetail":{"is_owner":0,"share":{"title":"CHINDO MANDA","share_id":"c30cebf571fc4cc88f39b9ae37998977","pwd_id":"b0377b080e864","share_url":"https://uc-share.com/s/b0377b080e864","passcode":"","first_fid":"2da11aa688434f8d9648255a7562bfa7","status":1,"first_file":{"fid":"2da11aa688434f8d9648255a7562bfa7","dir":true}},"list":[{"fid":"2da11aa688434f8d9648255a7562bfa7","file_name":"CHINDO MANDA","file_type":0,"size":0,"format_type":"","share_fid_token":"669d406d9fbda3fee0de5e5724224003","dir":true}]},"stokenDetail":{"stoken":"57JeokYPFxCKjt7qDwm6IsIVIDxG2SOarpMSireNxak=","title":"CHINDO MANDA"},"urlShareInfo":{"pwd_id":"b0377b080e864"}}}</script></body></html>"#;

    const SSR_SINGLE_VIDEO_FIXTURE: &str = r#"<html><body><script>window.__INITIAL_PROPS__={"initialData":{"shareDetail":{"share":{"title":"Clip Demo","pwd_id":"abc1234567890","status":1},"list":[{"fid":"f001","file_name":"demo.mp4","file_type":1,"size":12612042,"duration":88,"format_type":"video/mp4","obj_category":"video","share_fid_token":"tok001","thumbnail":"https://thumb-ap.pds.yolicart.com/thumb.png","dir":false}]},"stokenDetail":{"stoken":"tok_single_123=","title":"Clip Demo"}}}</script></body></html>"#;

    const SSR_PASSCODE_FIXTURE: &str = r#"<html><body><script>window.__INITIAL_PROPS__={"initialData":{"status":400,"code":41008,"message":"need passcode"}}</script></body></html>"#;

    #[test]
    fn recognizes_ucdrive_hosts_and_parses_share_targets() {
        for (url, expected_base, expected_pwd) in [
            (
                "https://uc-share.com/s/b0377b080e864?la=id",
                INTL_API_BASE,
                "b0377b080e864",
            ),
            (
                "https://m.uc-share.com/s/b0377b080e864/",
                INTL_API_BASE,
                "b0377b080e864",
            ),
            (
                "https://drive.ucweb.com/s/b0377b080e864?la=en&pwd=xy12",
                INTL_API_BASE,
                "b0377b080e864",
            ),
            (
                "https://drive.uc.cn/s/AbCd1234EfGh",
                CN_API_BASE,
                "AbCd1234EfGh",
            ),
        ] {
            assert!(
                is_ucdrive_url(url),
                "harus dikenali sebagai UC Drive: {url}"
            );
            let target = parse_ucdrive_url(url).expect("target UC Drive harus valid");
            assert_eq!(target.api_base, expected_base);
            assert_eq!(target.pwd_id, expected_pwd);
        }

        let with_pwd =
            parse_ucdrive_url("https://drive.ucweb.com/s/b0377b080e864?pwd=ab34").unwrap();
        assert_eq!(with_pwd.passcode, "ab34");

        for not_uc in [
            "https://example.com/s/b0377b080e864",
            "https://evil-uc-share.com/s/b0377b080e864",
            "https://1024terabox.com/s/1AbCdEfGh",
            "http://127.0.0.1/s/b0377b080e864",
        ] {
            assert!(!is_ucdrive_url(not_uc), "bukan UC Drive: {not_uc}");
        }

        let bad_path = parse_ucdrive_url("https://uc-share.com/home").unwrap_err();
        assert_eq!(
            bad_path.downcast_ref::<UcDriveError>(),
            Some(&UcDriveError::InvalidSharePath)
        );
    }

    #[test]
    fn parses_ssr_folder_and_single_video_and_passcode_fixtures() {
        let target = parse_ucdrive_url("https://uc-share.com/s/b0377b080e864?la=id").unwrap();

        let folder_share = parse_ssr_initial_data(SSR_FOLDER_FIXTURE, &target).unwrap();
        assert_eq!(folder_share.title, "CHINDO MANDA");
        assert_eq!(
            folder_share.stoken,
            "57JeokYPFxCKjt7qDwm6IsIVIDxG2SOarpMSireNxak="
        );
        assert_eq!(folder_share.files.len(), 1);
        assert!(folder_share.files[0].is_dir);
        assert_eq!(
            folder_share.files[0].fid,
            "2da11aa688434f8d9648255a7562bfa7"
        );

        let single_share = parse_ssr_initial_data(SSR_SINGLE_VIDEO_FIXTURE, &target).unwrap();
        assert_eq!(single_share.title, "Clip Demo");
        assert_eq!(single_share.files.len(), 1);
        assert!(!single_share.files[0].is_dir);
        assert!(is_video_file(&single_share.files[0]));
        assert_eq!(single_share.files[0].size_bytes, 12_612_042);
        assert_eq!(single_share.files[0].duration_secs, 88);
        assert!(single_share.files[0].thumbnail_url.is_some());

        let passcode_err = parse_ssr_initial_data(SSR_PASSCODE_FIXTURE, &target).unwrap_err();
        assert_eq!(
            passcode_err.downcast_ref::<UcDriveError>(),
            Some(&UcDriveError::PasscodeRequired)
        );
    }

    #[test]
    fn selects_and_picks_video_files_from_mixed_folder() {
        let detail_json = json!({
            "status": 200,
            "code": 0,
            "data": {
                "list": [
                    {"fid": "d1", "file_name": "Subfolder", "file_type": 0, "dir": true, "size": 0},
                    {"fid": "p1", "file_name": "cover.jpg", "file_type": 1, "dir": false, "size": 120000, "format_type": "image/jpeg", "obj_category": "image"},
                    {"fid": "v1", "file_name": "big.mp4", "file_type": 1, "dir": false, "size": 83309468, "duration": 417, "format_type": "video/mp4", "obj_category": "video", "share_fid_token": "t1"},
                    {"fid": "v2", "file_name": "4.mp4", "file_type": 1, "dir": false, "size": 12612042, "duration": 88, "format_type": "video/mp4", "obj_category": "video", "share_fid_token": "t2"},
                    {"fid": "v3", "file_name": "clip.mkv", "file_type": 1, "dir": false, "size": 5000000, "duration": 40, "format_type": "", "obj_category": "", "share_fid_token": "t3"}
                ]
            }
        });

        let parsed = parse_folder_detail_response(&detail_json).unwrap();
        let videos = select_video_files(&parsed);
        assert_eq!(videos.len(), 3);
        assert_eq!(videos[0].filename, "big.mp4");
        assert_eq!(videos[1].filename, "4.mp4");
        assert_eq!(videos[2].filename, "clip.mkv");

        let max_50mb = 50 * 1024 * 1024;
        let picked = pick_default_video(&videos, max_50mb).unwrap();
        assert_eq!(picked.filename, "4.mp4");

        let picked_tiny_cap = pick_default_video(&videos, 1024).unwrap();
        assert_eq!(picked_tiny_cap.filename, "big.mp4");
    }

    #[test]
    fn parses_video_preview_and_detects_truncation_and_blocks_ssrf() {
        let raw_ok = json!({
            "code": 0,
            "data": {
                "play_info": {
                    "url": "https://pds-sg.oss-ap-southeast-1.aliyuncs.com/path/video.mp4?Expires=999",
                    "size": 12612042,
                    "duration": 88,
                    "resolution": "raw"
                }
            }
        });
        let play_raw = parse_video_preview_response(&raw_ok, 88).unwrap();
        assert!(!play_raw.is_preview_truncated);
        assert_eq!(play_raw.size_bytes, 12_612_042);

        let low_preview = json!({
            "code": 0,
            "data": {
                "play_info": {
                    "url": "https://pds-sg.oss-ap-southeast-1.aliyuncs.com/path/preview.mp4",
                    "size": 3424668,
                    "duration": 120,
                    "resolution": "low"
                }
            }
        });
        let play_low = parse_video_preview_response(&low_preview, 173).unwrap();
        assert!(play_low.is_preview_truncated);

        let ssrf_bad = json!({
            "code": 0,
            "data": {
                "play_info": {
                    "url": "http://127.0.0.1/internal.mp4",
                    "size": 1000,
                    "duration": 10,
                    "resolution": "raw"
                }
            }
        });
        assert!(parse_video_preview_response(&ssrf_bad, 10).is_err());
    }

    #[test]
    fn cache_isolates_entries_by_owner_uid() {
        let target = parse_ucdrive_url("https://uc-share.com/s/b0377b080e864").unwrap();
        let share = parse_ssr_initial_data(SSR_SINGLE_VIDEO_FIXTURE, &target).unwrap();
        let videos = select_video_files(&share.files);
        let cid = put_cached_share(share, videos, 1001);
        assert!(get_cached_share(&cid, 1001).is_some());
        assert!(get_cached_share(&cid, 2002).is_none());
    }

    #[test]
    fn parses_auth_save_task_and_download_fixtures() {
        let save_task = json!({
            "status": 200,
            "code": 0,
            "data": { "task_id": "tsk_998877", "finish": false }
        });
        assert_eq!(
            parse_save_response(&save_task),
            Ok(SaveOutcome::TaskId("tsk_998877".into()))
        );

        let save_instant = json!({
            "status": 200,
            "code": 0,
            "data": {
                "finish": true,
                "save_as": { "top_fids": ["fid_instant_01"] }
            }
        });
        assert_eq!(
            parse_save_response(&save_instant),
            Ok(SaveOutcome::SavedFid("fid_instant_01".into()))
        );

        let save_auth_err = json!({ "status": 401, "code": 31001, "message": "need login" });
        assert_eq!(parse_save_response(&save_auth_err), Err("auth_api_code"));

        let task_pending = json!({ "code": 0, "data": { "status": 0 } });
        assert_eq!(
            parse_task_response(&task_pending),
            Ok(TaskPollState::Pending)
        );

        let task_done_top_fids = json!({
            "code": 0,
            "data": {
                "status": 2,
                "save_as": { "top_fids": ["fid_copy_123"] }
            }
        });
        assert_eq!(
            parse_task_response(&task_done_top_fids),
            Ok(TaskPollState::Completed("fid_copy_123".into()))
        );

        let task_done_alt_field = json!({
            "code": 0,
            "data": {
                "status": 2,
                "save_as": { "save_as_top_fids": ["fid_copy_456"] }
            }
        });
        assert_eq!(
            parse_task_response(&task_done_alt_field),
            Ok(TaskPollState::Completed("fid_copy_456".into()))
        );

        let task_failed = json!({ "code": 0, "data": { "status": 3 } });
        assert_eq!(
            parse_task_response(&task_failed),
            Ok(TaskPollState::Failed(3))
        );

        let dl_ok = json!({
            "code": 0,
            "data": [{
                "fid": "fid_copy_123",
                "file_name": "full.mp4",
                "size": 24_000_000,
                "download_url": "https://dl-pc.uc.cn/file/full.mp4?auth=ok"
            }]
        });
        assert_eq!(
            parse_download_url_response(&dl_ok),
            Ok(AuthDownloadTarget {
                url: "https://dl-pc.uc.cn/file/full.mp4?auth=ok".into(),
                size_bytes: 24_000_000,
            })
        );

        let dl_ssrf = json!({
            "code": 0,
            "data": [{ "download_url": "http://127.0.0.1/secret.mp4", "size": 100 }]
        });
        assert_eq!(
            parse_download_url_response(&dl_ssrf),
            Err("download_forbidden_host")
        );
    }

    #[test]
    fn merges_set_cookie_and_rotates_puus() {
        let initial = "__pus=pus_orig_111; __puus=puus_old_222; kps=keep_333";
        let merged = merge_cookie_header(
            initial,
            &[
                "__puus=puus_new_999; Path=/; Domain=.ucweb.com; HttpOnly; Secure",
                "extra_tok=val_444; Max-Age=3600",
            ],
        );
        assert_eq!(
            merged,
            "__pus=pus_orig_111; __puus=puus_new_999; kps=keep_333; extra_tok=val_444"
        );

        let cleared = merge_cookie_header(&merged, &["extra_tok=; Max-Age=0; Path=/"]);
        assert_eq!(
            cleared,
            "__pus=pus_orig_111; __puus=puus_new_999; kps=keep_333"
        );
    }

    #[test]
    fn sends_cookie_only_to_uc_and_download_cdn_hosts() {
        let cdn = Some("pds-sg.oss-ap-southeast-1.aliyuncs.com");

        for allowed in [
            "https://m-intldrive.ucweb.com/1/clouddrive/file/download",
            "https://drive.ucweb.com/s/abc",
            "https://pc-api.uc.cn/1/clouddrive/task",
            "https://dl-pc.uc.cn/stream/video.mp4",
            "https://pds-sg.oss-ap-southeast-1.aliyuncs.com/path/video.mp4",
        ] {
            assert!(
                should_send_cookie_to_url(allowed, cdn),
                "harus izinkan cookie: {allowed}"
            );
        }

        for denied in [
            "http://m-intldrive.ucweb.com/1/clouddrive/task",
            "https://evil-ucweb.com/steal",
            "https://ucweb.com.attacker.tld/steal",
            "https://other-cdn.example.com/video.mp4",
            "https://uc-share.com/s/b0377b080e864",
            "https://127.0.0.1/internal",
        ] {
            assert!(
                !should_send_cookie_to_url(denied, cdn),
                "harus blokir cookie: {denied}"
            );
        }
        assert!(!is_cookie_allowed_host(
            "pds-sg.oss-ap-southeast-1.aliyuncs.com",
            None
        ));
    }

    #[tokio::test]
    async fn download_strategy_and_auth_fallback_pure_logic() {
        let long_file = UcDriveFile {
            fid: "f1".into(),
            share_fid_token: "tok".into(),
            filename: "long.mp4".into(),
            size_bytes: 20 * 1024 * 1024,
            duration_secs: 300,
            format_type: "video/mp4".into(),
            obj_category: "video".into(),
            thumbnail_url: None,
            is_dir: false,
        };
        let truncated_play = UcDrivePlayInfo {
            url: "https://pds-sg.oss-ap-southeast-1.aliyuncs.com/preview.mp4".into(),
            size_bytes: 3_400_000,
            duration_secs: 120,
            resolution: "low".into(),
            is_preview_truncated: true,
        };
        let raw_play = UcDrivePlayInfo {
            url: "https://pds-sg.oss-ap-southeast-1.aliyuncs.com/raw.mp4".into(),
            size_bytes: 10_000_000,
            duration_secs: 88,
            resolution: "raw".into(),
            is_preview_truncated: false,
        };
        let limit_50mb = 50 * 1024 * 1024;

        assert_eq!(
            decide_download_strategy(false, &truncated_play, &long_file, limit_50mb),
            AuthFallbackAction::UsePublicPreview
        );
        assert_eq!(
            decide_download_strategy(true, &raw_play, &long_file, limit_50mb),
            AuthFallbackAction::UsePublicPreview
        );
        assert_eq!(
            decide_download_strategy(true, &truncated_play, &long_file, limit_50mb),
            AuthFallbackAction::TryAuthThenFallbackPreview
        );
        assert_eq!(
            decide_download_strategy(true, &truncated_play, &long_file, 10 * 1024 * 1024),
            AuthFallbackAction::UsePublicPreview
        );

        let full_dl = UcDriveDownload {
            title: "long.mp4".into(),
            file_path: PathBuf::from("/tmp/long.mp4"),
            size: 20_000_000,
            duration_secs: 300,
            is_preview_truncated: false,
        };
        let preview_dl = UcDriveDownload {
            title: "long.mp4".into(),
            file_path: PathBuf::from("/tmp/preview.mp4"),
            size: 3_400_000,
            duration_secs: 120,
            is_preview_truncated: true,
        };

        let ok_full = run_with_auth_fallback(
            AuthFallbackAction::TryAuthThenFallbackPreview,
            || async { Ok(full_dl.clone()) },
            || async { panic!("public fallback must not run when auth succeeds") },
        )
        .await
        .unwrap();
        assert!(!ok_full.is_preview_truncated);
        assert_eq!(ok_full.duration_secs, 300);
        assert!(preview_note(
            Lang::Id,
            ok_full.duration_secs,
            ok_full.is_preview_truncated
        )
        .is_empty());

        let fell_back = run_with_auth_fallback(
            AuthFallbackAction::TryAuthThenFallbackPreview,
            || async { Err(AuthAttemptError::Fallback("auth_http_401_403")) },
            || async { Ok(preview_dl.clone()) },
        )
        .await
        .unwrap();
        assert!(fell_back.is_preview_truncated);
        assert_eq!(fell_back.duration_secs, 120);
        assert!(!preview_note(
            Lang::Id,
            fell_back.duration_secs,
            fell_back.is_preview_truncated
        )
        .is_empty());

        let cancelled = run_with_auth_fallback(
            AuthFallbackAction::TryAuthThenFallbackPreview,
            || async { Err(AuthAttemptError::Fatal(OmnigetError::Cancelled.into())) },
            || async { panic!("public fallback must not run on cancel") },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            cancelled.downcast_ref::<OmnigetError>(),
            Some(OmnigetError::Cancelled)
        ));
    }
}
