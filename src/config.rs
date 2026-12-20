use std::collections::HashSet;
use std::path::PathBuf;
use std::{env, fmt};

use anyhow::{bail, Context, Result};

#[derive(Clone)]
pub struct Config {
    pub bot_token: String,
    pub expected_bot_username: Option<String>,
    pub allowed_user_ids: HashSet<u64>,
    pub public_mode: bool,
    pub omniget_bin: String,
    pub ytdlp_bin: String,
    pub ffmpeg_bin: String,
    pub upscaler_bin: String,
    pub upscaler_model_dir: PathBuf,
    pub download_dir: PathBuf,
    pub max_concurrent_jobs: usize,
    pub max_daily_jobs_per_user: u32,
    pub max_file_mb: u64,
    pub job_timeout_secs: u64,
    pub tiiezhu_api_url: Option<String>,
    pub tiiezhu_api_key: Option<String>,
    pub discord_bot_token: Option<String>,
    pub poof_api_key: Option<String>,
    pub scraperapi_to_key: Option<String>,
    /// Key SauceNAO (v36, /cekgambar). Kosong = pakai cadangan Yandex.
    pub saucenao_api_key: Option<String>,
    /// Key urlscan.io (v36, /cekaman): submit scan bila URL belum pernah dipindai.
    /// Kosong = hanya Search API tanpa key.
    pub urlscan_api_key: Option<String>,
    /// Key Google Safe Browsing v4 (v36, /cekaman): cadangan bila urlscan tidak menjawab.
    pub google_safe_browsing_api_key: Option<String>,
    /// Path file JSON penyimpanan sosial v29 (default `./data/social.json`).
    pub social_data_path: PathBuf,
    /// Username owner untuk tautan donasi (tanpa '@'); kosong = donasi diteruskan bot ke owner.
    pub owner_username: Option<String>,
    /// v75: connection string PostgreSQL Neon (pooled) untuk dual-write
    /// tahap 1. Kosong = JSON saja seperti sebelumnya. RAHASIA: tidak
    /// pernah ke log (Debug diredaksi).
    pub database_url: Option<String>,
    /// v75: flag tahap 2 (baca DB). Disiapkan tapi BELUM dipakai —
    /// tahap 1 selalu membaca JSON walau flag ini menyala.
    pub db_read_primary: bool,
    /// Cookie sesi web UC Drive (`__pus`/`__puus`) untuk unduh penuh video >120 dtk.
    pub uc_drive_cookie: Option<String>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let api_url_status = if self.tiiezhu_api_url.is_some() {
            "[REDACTED]"
        } else {
            "<not set>"
        };
        let key_status = if self.tiiezhu_api_key.is_some() {
            "[REDACTED]"
        } else {
            "<not set>"
        };
        let discord_status = if self.discord_bot_token.is_some() {
            "[REDACTED]"
        } else {
            "<not set>"
        };
        let poof_status = if self.poof_api_key.is_some() {
            "[REDACTED]"
        } else {
            "<not set>"
        };
        let scraperapi_status = if self.scraperapi_to_key.is_some() {
            "[REDACTED]"
        } else {
            "<not set>"
        };
        let saucenao_status = if self.saucenao_api_key.is_some() {
            "[REDACTED]"
        } else {
            "<not set>"
        };
        let urlscan_status = if self.urlscan_api_key.is_some() {
            "[REDACTED]"
        } else {
            "<not set>"
        };
        let gsb_status = if self.google_safe_browsing_api_key.is_some() {
            "[REDACTED]"
        } else {
            "<not set>"
        };
        f.debug_struct("Config")
            .field("bot_token", &"[REDACTED]")
            .field("expected_bot_username", &self.expected_bot_username)
            .field("allowed_user_ids", &self.allowed_user_ids)
            .field("public_mode", &self.public_mode)
            .field("omniget_bin", &self.omniget_bin)
            .field("ytdlp_bin", &self.ytdlp_bin)
            .field("ffmpeg_bin", &self.ffmpeg_bin)
            .field("upscaler_bin", &self.upscaler_bin)
            .field("upscaler_model_dir", &self.upscaler_model_dir)
            .field("download_dir", &self.download_dir)
            .field("max_concurrent_jobs", &self.max_concurrent_jobs)
            .field("max_daily_jobs_per_user", &self.max_daily_jobs_per_user)
            .field("max_file_mb", &self.max_file_mb)
            .field("job_timeout_secs", &self.job_timeout_secs)
            .field("tiiezhu_api_url", &api_url_status)
            .field("tiiezhu_api_key", &key_status)
            .field("discord_bot_token", &discord_status)
            .field("poof_api_key", &poof_status)
            .field("scraperapi_to_key", &scraperapi_status)
            .field("saucenao_api_key", &saucenao_status)
            .field("urlscan_api_key", &urlscan_status)
            .field("google_safe_browsing_api_key", &gsb_status)
            .field("social_data_path", &self.social_data_path)
            .field("owner_username", &self.owner_username)
            .field(
                "database_url",
                &if self.database_url.is_some() {
                    "[REDACTED]"
                } else {
                    "<not set>"
                },
            )
            .field("db_read_primary", &self.db_read_primary)
            .field(
                "uc_drive_cookie",
                &if self.uc_drive_cookie.is_some() {
                    "[REDACTED]"
                } else {
                    "<not set>"
                },
            )
            .finish()
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let bot_token = env::var("TELOXIDE_TOKEN")
            .context("TELOXIDE_TOKEN wajib diatur di environment atau .env")?
            .trim()
            .to_string();
        if bot_token.is_empty() {
            bail!("TELOXIDE_TOKEN tidak boleh kosong");
        }

        let expected_bot_username = match env_opt("EXPECTED_BOT_USERNAME") {
            Some(raw) => match normalize_bot_username(&raw) {
                Some(username) => Some(username),
                None => bail!(
                    "EXPECTED_BOT_USERNAME tidak valid: '{raw}' (gunakan 5-64 karakter a-z, 0-9, atau _, dengan awalan @ opsional)"
                ),
            },
            None => None,
        };

        let public_mode = parse_bool_flag(env_opt("PUBLIC_MODE").as_deref(), "PUBLIC_MODE")?;

        let raw_ids = env::var("ALLOWED_USER_IDS").context(
            "ALLOWED_USER_IDS wajib diatur (daftar user ID dipisahkan koma; mode publik = daftar admin)",
        )?;
        let mut allowed_user_ids = HashSet::new();
        for part in raw_ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let id = part
                .parse::<u64>()
                .with_context(|| format!("ALLOWED_USER_IDS tidak valid: '{part}'"))?;
            allowed_user_ids.insert(id);
        }
        validate_allowed_ids_for_mode(public_mode, &allowed_user_ids)?;

        let max_concurrent_jobs = parse_env("MAX_CONCURRENT_JOBS", 2usize)?;
        let max_daily_jobs_per_user = parse_env("MAX_DAILY_JOBS_PER_USER", 30u32)?;
        let max_file_mb = parse_env("MAX_FILE_MB", 50u64)?;
        let job_timeout_secs = parse_env("JOB_TIMEOUT_SECS", 1800u64)?;
        if max_concurrent_jobs == 0 || max_file_mb == 0 || job_timeout_secs < 10 {
            bail!(
                "MAX_CONCURRENT_JOBS >= 1, MAX_FILE_MB >= 1, JOB_TIMEOUT_SECS >= 10 wajib dipenuhi"
            );
        }

        let tiiezhu_api_url = match env_opt("TIIEZHU_API_URL") {
            Some(raw) => Some(normalize_tiiezhu_api_url(&raw)?),
            None => None,
        };
        let tiiezhu_api_key = env_opt("TIIEZHU_API_KEY");

        Ok(Self {
            bot_token,
            expected_bot_username,
            allowed_user_ids,
            public_mode,
            omniget_bin: env_opt("OMNIGET_BIN").unwrap_or_else(|| "omniget".into()),
            ytdlp_bin: env_opt("YTDLP_BIN").unwrap_or_else(|| "yt-dlp".into()),
            ffmpeg_bin: env_opt("FFMPEG_BIN").unwrap_or_else(|| "ffmpeg".into()),
            upscaler_bin: env_opt("UPSCALER_BIN").unwrap_or_else(|| "upscaler".into()),
            upscaler_model_dir: PathBuf::from(
                env_opt("UPSCALER_MODEL_DIR").unwrap_or_else(|| ".".into()),
            ),
            download_dir: PathBuf::from(
                env_opt("DOWNLOAD_DIR").unwrap_or_else(|| "./downloads".into()),
            ),
            max_concurrent_jobs,
            max_daily_jobs_per_user,
            max_file_mb,
            job_timeout_secs,
            tiiezhu_api_url,
            tiiezhu_api_key,
            discord_bot_token: env_opt("DISCORD_BOT_TOKEN"),
            poof_api_key: env_opt("POOF_API_KEY"),
            scraperapi_to_key: env_opt("SCRAPERAPI_TO_KEY"),
            saucenao_api_key: env_opt("SAUCENAO_API_KEY"),
            urlscan_api_key: env_opt("URLSCAN_API_KEY"),
            google_safe_browsing_api_key: env_opt("GOOGLE_SAFE_BROWSING_API_KEY"),
            social_data_path: PathBuf::from(
                env_opt("SOCIAL_DATA_PATH").unwrap_or_else(|| "./data/social.json".into()),
            ),
            owner_username: env_opt("OWNER_USERNAME")
                .map(|u| u.trim_start_matches('@').trim().to_string())
                .filter(|u| !u.is_empty()),
            database_url: env_opt("DATABASE_URL"),
            db_read_primary: parse_bool_flag(
                env_opt("DB_READ_PRIMARY").as_deref(),
                "DB_READ_PRIMARY",
            )?,
            uc_drive_cookie: env_opt("UC_DRIVE_COOKIE"),
        })
    }

    pub fn is_allowed(&self, user_id: u64) -> bool {
        self.public_mode || self.allowed_user_ids.contains(&user_id)
    }

    pub fn is_admin(&self, user_id: u64) -> bool {
        self.allowed_user_ids.contains(&user_id)
    }

    pub fn daily_job_limit(&self) -> Option<u32> {
        if self.max_daily_jobs_per_user == 0 {
            None
        } else {
            Some(self.max_daily_jobs_per_user)
        }
    }

    pub fn max_file_bytes(&self) -> u64 {
        self.max_file_mb.saturating_mul(1024 * 1024)
    }
}

pub fn normalize_tiiezhu_api_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("TIIEZHU_API_URL tidak boleh kosong");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("TIIEZHU_API_URL tidak boleh mengandung karakter kontrol");
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| anyhow::anyhow!("TIIEZHU_API_URL bukan URL http/https yang valid"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("TIIEZHU_API_URL harus menggunakan skema http:// atau https://");
    }
    if parsed.host_str().is_none() {
        bail!("TIIEZHU_API_URL harus memiliki host yang valid");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("TIIEZHU_API_URL tidak boleh menyertakan kredensial user:pass@");
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn normalize_bot_username(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let username = trimmed
        .strip_prefix('@')
        .unwrap_or(trimmed)
        .to_ascii_lowercase();

    if (5..=64).contains(&username.len())
        && username
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        Some(username)
    } else {
        None
    }
}

fn parse_bool_flag(raw: Option<&str>, key: &str) -> Result<bool> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(false),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            _ => bail!("Nilai {key} tidak valid: '{v}' (gunakan true atau false)"),
        },
    }
}

fn validate_allowed_ids_for_mode(public_mode: bool, ids: &HashSet<u64>) -> Result<()> {
    if ids.is_empty() {
        if public_mode {
            bail!("PUBLIC_MODE=true mewajibkan minimal 1 ID admin di ALLOWED_USER_IDS");
        }
        tracing::warn!("ALLOWED_USER_IDS kosong: semua pengguna akan ditolak");
    }
    Ok(())
}

fn env_opt(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_env<T: std::str::FromStr>(key: &str, default: T) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match env_opt(key) {
        Some(v) => v
            .parse()
            .with_context(|| format!("Nilai {key} tidak valid: '{v}'")),
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn sample_config() -> Config {
        Config {
            bot_token: "test-bot-token-secret".into(),
            expected_bot_username: Some("freetoolsbot".into()),
            allowed_user_ids: HashSet::from([123456789]),
            public_mode: false,
            omniget_bin: "omniget".into(),
            ytdlp_bin: "yt-dlp".into(),
            ffmpeg_bin: "ffmpeg".into(),
            upscaler_bin: "upscaler".into(),
            upscaler_model_dir: PathBuf::from("."),
            download_dir: PathBuf::from("./downloads"),
            max_concurrent_jobs: 2,
            max_daily_jobs_per_user: 30,
            max_file_mb: 50,
            job_timeout_secs: 1800,
            tiiezhu_api_url: Some("http://127.0.0.1:8080".into()),
            tiiezhu_api_key: Some("tz_live_testkey0123456789abcdef".into()),
            discord_bot_token: Some("test-discord-bot-token-secret".into()),
            poof_api_key: Some("test-poof-secret-key-123456".into()),
            scraperapi_to_key: None,
            saucenao_api_key: None,
            urlscan_api_key: None,
            google_safe_browsing_api_key: None,
            social_data_path: PathBuf::from("./data/social.json"),
            owner_username: None,
            database_url: None,
            db_read_primary: false,
            uc_drive_cookie: None,
        }
    }

    #[test]
    fn test_config_debug_redacts_secrets_and_shows_new_fields() {
        let config = sample_config();
        let debug = format!("{config:?}");

        assert!(debug.contains("bot_token: \"[REDACTED]\""));
        assert!(debug.contains("tiiezhu_api_url: \"[REDACTED]\""));
        assert!(debug.contains("tiiezhu_api_key: \"[REDACTED]\""));
        assert!(debug.contains("discord_bot_token: \"[REDACTED]\""));
        assert!(debug.contains("poof_api_key: \"[REDACTED]\""));
        assert!(!debug.contains("test-bot-token-secret"));
        assert!(!debug.contains("127.0.0.1:8080"));
        assert!(!debug.contains("tz_live_testkey0123456789abcdef"));
        assert!(!debug.contains("test-discord-bot-token-secret"));
        assert!(!debug.contains("test-poof-secret-key-123456"));
        assert!(debug.contains("expected_bot_username: Some(\"freetoolsbot\")"));
        assert!(debug.contains("max_daily_jobs_per_user: 30"));
    }

    #[test]
    fn test_from_env_reads_poof_api_key_and_debug_redacts() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let keys = [
            "TELOXIDE_TOKEN",
            "ALLOWED_USER_IDS",
            "POOF_API_KEY",
            "SCRAPERAPI_TO_KEY",
        ];
        let saved: Vec<_> = keys.iter().map(|k| (*k, env::var(k).ok())).collect();

        env::set_var("TELOXIDE_TOKEN", "123456:test_token_for_poof_env_check");
        env::set_var("ALLOWED_USER_IDS", "42");
        env::set_var("POOF_API_KEY", "  poof_live_supersecret987654  ");
        env::set_var("SCRAPERAPI_TO_KEY", "  scraperapi_to_testsecret123456  ");

        let cfg = Config::from_env().expect("Config::from_env must succeed");
        assert_eq!(
            cfg.poof_api_key.as_deref(),
            Some("poof_live_supersecret987654")
        );
        assert_eq!(
            cfg.scraperapi_to_key.as_deref(),
            Some("scraperapi_to_testsecret123456")
        );
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("poof_api_key: \"[REDACTED]\""), "{dbg}");
        assert!(!dbg.contains("poof_live_supersecret987654"), "{dbg}");
        assert!(dbg.contains("scraperapi_to_key: \"[REDACTED]\""), "{dbg}");
        assert!(!dbg.contains("scraperapi_to_testsecret123456"), "{dbg}");

        env::remove_var("POOF_API_KEY");
        env::remove_var("SCRAPERAPI_TO_KEY");
        let cfg_empty = Config::from_env().expect("Config::from_env without POOF_API_KEY");
        assert_eq!(cfg_empty.poof_api_key, None);
        assert_eq!(cfg_empty.scraperapi_to_key, None);
        let dbg_empty = format!("{cfg_empty:?}");
        assert!(
            dbg_empty.contains("poof_api_key: \"<not set>\""),
            "{dbg_empty}"
        );
        assert!(
            dbg_empty.contains("scraperapi_to_key: \"<not set>\""),
            "{dbg_empty}"
        );

        for (k, val) in saved {
            match val {
                Some(v) => env::set_var(k, v),
                None => env::remove_var(k),
            }
        }
    }

    #[test]
    fn test_normalize_tiiezhu_api_url() {
        assert_eq!(
            normalize_tiiezhu_api_url("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_tiiezhu_api_url("  https://api.example.com/base/  ").unwrap(),
            "https://api.example.com/base"
        );
        assert!(normalize_tiiezhu_api_url("").is_err());
        assert!(normalize_tiiezhu_api_url("ftp://127.0.0.1:8080").is_err());
        assert!(normalize_tiiezhu_api_url("http://user:pass@127.0.0.1:8080").is_err());
        assert!(normalize_tiiezhu_api_url("http://127.0.0.1:8080/\nbad").is_err());
        assert!(normalize_tiiezhu_api_url("http://127.0.0.1:8080/\u{0}bad").is_err());
    }

    #[test]
    fn test_normalize_bot_username() {
        assert_eq!(
            normalize_bot_username("@FreeToolsBot"),
            Some("freetoolsbot".into())
        );
        assert_eq!(
            normalize_bot_username("  FreeTools_Bot  "),
            Some("freetools_bot".into())
        );
        assert_eq!(normalize_bot_username(""), None);
        assert_eq!(normalize_bot_username("   "), None);
        assert_eq!(normalize_bot_username("@ab"), None);
        assert_eq!(normalize_bot_username("@"), None);
        assert_eq!(normalize_bot_username("@@FreeToolsBot"), None);
        assert_eq!(normalize_bot_username("free-tools-bot"), None);
        assert_eq!(normalize_bot_username("fréétoolsbot"), None);
        assert_eq!(normalize_bot_username("abc12"), Some("abc12".into()));
        assert_eq!(
            normalize_bot_username(&"a".repeat(64)),
            Some("a".repeat(64))
        );
        assert_eq!(normalize_bot_username(&"a".repeat(65)), None);
    }

    #[test]
    fn test_daily_job_limit() {
        let mut config = sample_config();
        assert_eq!(config.daily_job_limit(), Some(30));

        config.max_daily_jobs_per_user = 0;
        assert_eq!(config.daily_job_limit(), None);
    }

    #[test]
    fn test_private_mode_allowlist_and_admin() {
        let cfg = sample_config();
        assert!(cfg.is_allowed(123456789));
        assert!(!cfg.is_allowed(999));
        assert!(cfg.is_admin(123456789));
        assert!(!cfg.is_admin(999));
    }

    #[test]
    fn test_public_mode_allows_everyone_and_tracks_admins() {
        let cfg = Config {
            public_mode: true,
            ..sample_config()
        };
        assert!(cfg.is_allowed(123456789));
        assert!(cfg.is_allowed(999));
        assert!(cfg.is_admin(123456789));
        assert!(!cfg.is_admin(999));
    }

    #[test]
    fn test_parse_bool_flag_variants() {
        assert!(!parse_bool_flag(None, "PUBLIC_MODE").unwrap());
        assert!(parse_bool_flag(Some("true"), "PUBLIC_MODE").unwrap());
        assert!(parse_bool_flag(Some("TRUE"), "PUBLIC_MODE").unwrap());
        assert!(parse_bool_flag(Some("1"), "PUBLIC_MODE").unwrap());
        assert!(parse_bool_flag(Some("yes"), "PUBLIC_MODE").unwrap());
        assert!(!parse_bool_flag(Some("false"), "PUBLIC_MODE").unwrap());
        assert!(!parse_bool_flag(Some("0"), "PUBLIC_MODE").unwrap());
        assert!(!parse_bool_flag(Some("no"), "PUBLIC_MODE").unwrap());
        assert!(parse_bool_flag(Some("maybe"), "PUBLIC_MODE").is_err());
    }

    #[test]
    fn test_validate_allowed_ids_for_mode() {
        let empty: HashSet<u64> = HashSet::new();
        let one: HashSet<u64> = HashSet::from([42]);
        // Private mode with empty allowlist is permitted (warns & denies all).
        assert!(validate_allowed_ids_for_mode(false, &empty).is_ok());
        // Public mode requires at least 1 admin ID.
        assert!(validate_allowed_ids_for_mode(true, &empty).is_err());
        assert!(validate_allowed_ids_for_mode(true, &one).is_ok());
    }

    #[test]
    fn test_from_env_reads_upscaler_config_defaults_and_overrides() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let keys = [
            "TELOXIDE_TOKEN",
            "ALLOWED_USER_IDS",
            "UPSCALER_BIN",
            "UPSCALER_MODEL_DIR",
        ];
        let saved: Vec<_> = keys.iter().map(|k| (*k, env::var(k).ok())).collect();

        env::set_var("TELOXIDE_TOKEN", "123456:test_token_upscaler_env");
        env::set_var("ALLOWED_USER_IDS", "42");
        env::remove_var("UPSCALER_BIN");
        env::remove_var("UPSCALER_MODEL_DIR");

        let cfg_def = Config::from_env().expect("Config::from_env defaults");
        assert_eq!(cfg_def.upscaler_bin, "upscaler");
        assert_eq!(cfg_def.upscaler_model_dir, PathBuf::from("."));

        env::set_var("UPSCALER_BIN", "  /opt/bin/upscaler  ");
        env::set_var("UPSCALER_MODEL_DIR", "  /opt/models  ");
        let cfg_ovr = Config::from_env().expect("Config::from_env overrides");
        assert_eq!(cfg_ovr.upscaler_bin, "/opt/bin/upscaler");
        assert_eq!(cfg_ovr.upscaler_model_dir, PathBuf::from("/opt/models"));

        for (k, val) in saved {
            match val {
                Some(v) => env::set_var(k, v),
                None => env::remove_var(k),
            }
        }
    }

    #[test]
    fn test_from_env_uc_drive_cookie_empty_and_redacted() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let keys = ["TELOXIDE_TOKEN", "ALLOWED_USER_IDS", "UC_DRIVE_COOKIE"];
        let saved: Vec<_> = keys.iter().map(|k| (*k, env::var(k).ok())).collect();

        env::set_var("TELOXIDE_TOKEN", "123456:test_token_ucdrive_env");
        env::set_var("ALLOWED_USER_IDS", "42");
        env::set_var("UC_DRIVE_COOKIE", "   ");

        let cfg_empty = Config::from_env().expect("Config::from_env with blank UC_DRIVE_COOKIE");
        assert_eq!(cfg_empty.uc_drive_cookie, None);
        let dbg_empty = format!("{cfg_empty:?}");
        assert!(
            dbg_empty.contains("uc_drive_cookie: \"<not set>\""),
            "{dbg_empty}"
        );

        env::set_var(
            "UC_DRIVE_COOKIE",
            "  __pus=pus_secret_val_123456; __puus=puus_secret_val_987654  ",
        );
        let cfg_set = Config::from_env().expect("Config::from_env with UC_DRIVE_COOKIE");
        assert_eq!(
            cfg_set.uc_drive_cookie.as_deref(),
            Some("__pus=pus_secret_val_123456; __puus=puus_secret_val_987654")
        );
        let dbg_set = format!("{cfg_set:?}");
        assert!(
            dbg_set.contains("uc_drive_cookie: \"[REDACTED]\""),
            "{dbg_set}"
        );
        assert!(!dbg_set.contains("pus_secret_val_123456"), "{dbg_set}");
        assert!(!dbg_set.contains("puus_secret_val_987654"), "{dbg_set}");

        for (k, val) in saved {
            match val {
                Some(v) => env::set_var(k, v),
                None => env::remove_var(k),
            }
        }
    }
}
