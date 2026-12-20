//! Error hygiene: setiap pesan error yang ditampilkan ke user melewati `safe_err`
//! sehingga token/API key, path file internal, dan pesan terlalu panjang tidak bocor.

use std::fmt::Display;
use std::sync::OnceLock;

const MAX_ERR_CHARS: usize = 300;

static SECRETS: OnceLock<Vec<String>> = OnceLock::new();

/// Daftarkan rahasia (token bot, API key) yang harus di-redact. Dipanggil sekali saat startup.
pub fn register_secrets(secrets: Vec<String>) {
    let cleaned: Vec<String> = secrets
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() >= 8)
        .collect();
    let _ = SECRETS.set(cleaned);
}

/// Redact pola token bot Telegram `bot<digit>:<chars>` yang muncul di URL error reqwest.
fn redact_bot_token_pattern(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("bot") {
        out.push_str(&rest[..pos + 3]);
        let after = &rest[pos + 3..];
        let digits = after.chars().take_while(char::is_ascii_digit).count();
        let tail = &after[digits..];
        if digits >= 5 && tail.starts_with(':') {
            let secret_len = tail[1..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .count();
            if secret_len >= 20 {
                out.push_str("[REDACTED]");
                rest = &tail[1 + secret_len..];
                continue;
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Redact pola kunci Tiiezhu API (`tz_live_...`, `tz_test_...`, atau `tz_<token>`).
fn redact_tz_api_keys(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("tz_") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 3..];
        let body_len = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .count();
        let body = &after[..body_len];
        let is_known_prefix = body.starts_with("live_") || body.starts_with("test_");
        let min_len = if is_known_prefix { 13 } else { 16 };
        if body_len >= min_len && body != "[REDACTED]" {
            out.push_str("tz_[REDACTED]");
            rest = &after[body_len..];
        } else {
            out.push_str("tz_");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Redact header autentikasi `Bearer <token>`, `Bot <token>`, dan `x-api-key: <token>`.
fn redact_auth_headers(input: &str) -> String {
    let mut s = input.to_string();
    for prefix in [
        "Bearer ",
        "bearer ",
        "BEARER ",
        "Bot ",
        "x-api-key: ",
        "X-Api-Key: ",
        "X-API-Key: ",
        "api_key=",
        "apikey=",
        "__pus=",
        "__puus=",
    ] {
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(pos) = rest.find(prefix) {
            out.push_str(&rest[..pos + prefix.len()]);
            let after = &rest[pos + prefix.len()..];
            // v70 audit: panjang token dalam BYTE (char_indices), bukan
            // jumlah char — token Unicode tidak lagi memotong di tengah char.
            let tok_len = after
                .char_indices()
                .take_while(|(_, c)| {
                    !c.is_whitespace() && !matches!(c, '"' | '\'' | ')' | ',' | ';' | '&')
                })
                .map(|(i, c)| i + c.len_utf8())
                .last()
                .unwrap_or(0);
            if tok_len >= 8 {
                out.push_str("[REDACTED]");
                rest = &after[tok_len..];
            } else {
                rest = after;
            }
        }
        out.push_str(rest);
        s = out;
    }
    s
}

/// Ganti path absolut multi-segmen (mis. `/tmp/omniget-downloads/job_1/x.mp4`) dengan `[path]`.
fn redact_paths(input: &str) -> String {
    let is_edge = |c: char| {
        matches!(
            c,
            '\'' | '"' | '(' | ')' | ',' | ';' | ':' | '`' | '[' | ']'
        )
    };
    input
        .split(' ')
        .map(|word| {
            let core = word.trim_matches(is_edge);
            let multi = core.starts_with('/') && core[1..].contains('/');
            if multi {
                word.replace(core, "[path]")
            } else {
                word.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Redact token anggota/admin Tiiezhu (`tzml_...`, `tzmbr_...`, `tzsess_...`),
/// parameter `login=...`, dan kode deep-link pendaftaran `reg_<KODE>` agar
/// tidak pernah bocor ke log/chat.
fn redact_member_tokens(input: &str) -> String {
    let mut s = input.to_string();
    for (prefix, min_len) in [
        ("tzml_", 16usize),
        ("tzmbr_", 16usize),
        ("tzsess_", 16usize),
    ] {
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(idx) = rest.find(prefix) {
            out.push_str(&rest[..idx]);
            let after = &rest[idx + prefix.len()..];
            let body_len = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .count();
            if body_len >= min_len && &after[..body_len] != "[REDACTED]" {
                out.push_str(prefix);
                out.push_str("[REDACTED]");
                rest = &after[body_len..];
            } else {
                out.push_str(prefix);
                rest = after;
            }
        }
        out.push_str(rest);
        s = out;
    }

    for (prefix, min_len) in [("login=", 8usize), ("reg_", 6usize)] {
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(idx) = rest.find(prefix) {
            let boundary_ok = idx == 0
                || !rest[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            out.push_str(&rest[..idx + prefix.len()]);
            let after = &rest[idx + prefix.len()..];
            if boundary_ok {
                let body_len = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .count();
                if body_len >= min_len && &after[..body_len] != "[REDACTED]" {
                    out.push_str("[REDACTED]");
                    rest = &after[body_len..];
                    continue;
                }
            }
            rest = after;
        }
        out.push_str(rest);
        s = out;
    }
    s
}

/// Redact header `Cookie:` / `Set-Cookie:` hingga akhir baris agar sesi tidak bocor.
fn redact_cookie_headers(input: &str) -> String {
    let mut s = input.to_string();
    for prefix in ["Cookie: ", "cookie: ", "Set-Cookie: ", "set-cookie: "] {
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(pos) = rest.find(prefix) {
            out.push_str(&rest[..pos + prefix.len()]);
            let after = &rest[pos + prefix.len()..];
            let end = after.find(['\r', '\n']).unwrap_or(after.len());
            if end > 0 {
                out.push_str("[REDACTED]");
                rest = &after[end..];
            } else {
                rest = after;
            }
        }
        out.push_str(rest);
        s = out;
    }
    s
}

/// Versi aman dari sebuah error untuk ditampilkan ke user.
pub fn sanitize(raw: &str) -> String {
    let mut s = raw.to_string();
    if let Some(secrets) = SECRETS.get() {
        for secret in secrets {
            s = s.replace(secret.as_str(), "[REDACTED]");
        }
    }
    s = redact_bot_token_pattern(&s);
    s = redact_tz_api_keys(&s);
    s = redact_member_tokens(&s);
    s = redact_auth_headers(&s);
    s = redact_cookie_headers(&s);
    s = redact_paths(&s);
    if s.chars().count() > MAX_ERR_CHARS {
        s = s.chars().take(MAX_ERR_CHARS).collect::<String>() + "…";
    }
    s
}

pub fn safe_err(e: &impl Display) -> String {
    sanitize(&e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_bot_token_in_url() {
        // Token palsu disusun saat runtime agar pola utuh tidak ada di source
        // (menghindari false positive secret scanner).
        let fake_secret = ["AAFake", "TokenFor", "Redaction", "TestOnly123"].concat();
        let fake_token = format!("123456789:{fake_secret}");
        let raw = format!(
            "error sending request for url (https://api.telegram.org/bot{fake_token}/sendMessage)"
        );
        let s = sanitize(&raw);
        assert!(!s.contains(&fake_secret), "{s}");
        assert!(s.contains("bot[REDACTED]"), "{s}");
    }

    #[test]
    fn redacts_tz_api_keys_and_bearer_headers() {
        let raw = "auth failed for tz_live_0123456789abcdef0123456789abcdef and tz_test_fedcba9876543210 header Bearer superSecretToken999";
        let s = sanitize(raw);
        assert!(!s.contains("0123456789abcdef"), "{s}");
        assert!(!s.contains("fedcba9876543210"), "{s}");
        assert!(!s.contains("superSecretToken999"), "{s}");
        assert!(s.contains("tz_[REDACTED]"), "{s}");
        assert!(s.contains("Bearer [REDACTED]"), "{s}");
    }

    #[test]
    fn redacts_internal_paths_but_keeps_commands() {
        let s = sanitize("gagal membaca /tmp/omniget-downloads/job_1_2/video.mp4: no such file");
        assert!(!s.contains("omniget-downloads"), "{s}");
        assert!(s.contains("[path]"), "{s}");
        assert_eq!(sanitize("Gunakan /play judul"), "Gunakan /play judul");
        assert_eq!(
            sanitize("coba https://example.com/a/b ya"),
            "coba https://example.com/a/b ya"
        );
    }

    #[test]
    fn truncates_long_errors() {
        let s = sanitize(&"x".repeat(1000));
        assert!(s.chars().count() <= MAX_ERR_CHARS + 1);
    }

    #[test]
    fn safe_err_accepts_any_display() {
        assert_eq!(safe_err(&"halo"), "halo");
    }

    #[test]
    fn redacts_member_tokens_and_register_codes() {
        let raw = "confirm failed for reg_Ab12Cd34 login_url=https://tiiezhu.my.id/member?login=tzml_0123456789abcdef0123456789abcdef0123456789abcdef session=tzmbr_fedcba9876543210fedcba9876543210";
        let s = sanitize(raw);
        assert!(!s.contains("Ab12Cd34"), "register code leaked: {s}");
        assert!(
            !s.contains("tzml_0123456789abcdef"),
            "login token leaked: {s}"
        );
        assert!(
            !s.contains("tzmbr_fedcba9876543210"),
            "session token leaked: {s}"
        );
        assert!(s.contains("[REDACTED]"), "{s}");
    }

    #[test]
    fn redacts_x_api_key_headers() {
        let raw = "upstream rejected header x-api-key: poof_secret_9876543210";
        let s = sanitize(raw);
        assert!(!s.contains("poof_secret_9876543210"), "{s}");
        assert!(s.contains("x-api-key: [REDACTED]"), "{s}");
    }

    #[test]
    fn redacts_unicode_bearer_without_panic() {
        let s = sanitize("gagal BEARER aéééééééééé dan ?api_key=rahasia123456&x=1");
        assert!(!s.contains("aééé"), "{s}");
        assert!(!s.contains("rahasia123456"), "{s}");
    }

    #[test]
    fn redacts_admin_session_tokens_tzsess() {
        let raw = "cookie tzsess_0123456789abcdef0123456789abcdef rejected";
        let s = sanitize(raw);
        assert!(!s.contains("0123456789abcdef"), "tzsess leaked: {s}");
        assert!(s.contains("tzsess_[REDACTED]"), "{s}");
    }

    #[test]
    fn redacts_uc_drive_cookies_and_headers() {
        let raw = "auth failed Cookie: __pus=pusSecretToken12345; __puus=puusSecretToken67890";
        let s = sanitize(raw);
        assert!(!s.contains("pusSecretToken12345"), "{s}");
        assert!(!s.contains("puusSecretToken67890"), "{s}");
        assert!(s.contains("Cookie: [REDACTED]"), "{s}");

        let rotated = "upstream rejected __puus=rotatedPuusToken99887766; path=/";
        let sr = sanitize(rotated);
        assert!(!sr.contains("rotatedPuusToken99887766"), "{sr}");
        assert!(sr.contains("__puus=[REDACTED]"), "{sr}");
    }
}
