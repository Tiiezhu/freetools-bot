//! Titik pemeriksaan terpusat untuk teks masukan user (pesan & caption).
//!
//! Dijalankan sekali di `on_message` sebelum handler apa pun, sehingga:
//! - setiap URL dari user (perintah, jawaban menu, tempelan link) lolos
//!   `ssrf::validate_public_url`;
//! - teks non-URL dibatasi `MAX_TEXT_LEN` karakter dan bebas karakter kontrol.

use crate::ssrf::{validate_public_url, MAX_USER_URL_LEN};

/// Batas panjang teks non-URL (query pencarian, username, teks canvas, dll.).
pub const MAX_TEXT_LEN: usize = 200;

/// Batas jumlah URL yang divalidasi per pesan (mencegah pesan berisi ratusan URL memicu DNS massal).
const MAX_URLS_PER_MESSAGE: usize = 5;

/// Hasil pemecahan pesan: URL kandidat dan jumlah karakter teks biasa.
#[derive(Debug, PartialEq, Eq)]
pub struct SplitText<'a> {
    pub urls: Vec<&'a str>,
    pub plain_chars: usize,
}

fn is_url_token(token: &str) -> bool {
    let b = token.as_bytes();
    (b.len() > 8 && b[..8].eq_ignore_ascii_case(b"https://"))
        || (b.len() > 7 && b[..7].eq_ignore_ascii_case(b"http://"))
}

/// Karakter kontrol yang ditolak. Spasi putih biasa (`\n`, `\r`, `\t`) diperbolehkan.
pub fn has_forbidden_control_chars(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

/// Pisahkan pesan menjadi URL dan teks biasa. Kata perintah awal (`/xyz`) tidak dihitung.
pub fn split_text(text: &str) -> SplitText<'_> {
    let mut urls = Vec::new();
    let mut plain_chars = 0usize;
    for (i, token) in text.split_whitespace().enumerate() {
        if i == 0 && token.starts_with('/') {
            continue;
        }
        if is_url_token(token) {
            urls.push(token);
        } else {
            plain_chars += token.chars().count() + 1;
        }
    }
    SplitText { urls, plain_chars }
}

/// Validasi sinkron (tanpa jaringan): karakter kontrol, panjang teks, panjang URL, jumlah URL.
pub fn check_text_shape(text: &str) -> Result<SplitText<'_>, String> {
    if has_forbidden_control_chars(text) {
        return Err(
            "⚠️ Pesan mengandung karakter tidak valid. Kirim ulang sebagai teks biasa ya.".into(),
        );
    }
    let split = split_text(text);
    if split.plain_chars > MAX_TEXT_LEN + 1 {
        return Err(format!(
            "⚠️ Teks terlalu panjang (maksimal {MAX_TEXT_LEN} karakter, tidak termasuk link). Silakan persingkat."
        ));
    }
    if split.urls.iter().any(|u| u.len() > MAX_USER_URL_LEN) {
        return Err(format!(
            "⚠️ Link terlalu panjang (maksimal {MAX_USER_URL_LEN} karakter). Gunakan link yang lebih pendek."
        ));
    }
    if split.urls.len() > MAX_URLS_PER_MESSAGE {
        return Err(format!(
            "⚠️ Terlalu banyak link dalam satu pesan (maksimal {MAX_URLS_PER_MESSAGE}). Kirim satu per satu ya."
        ));
    }
    Ok(split)
}

/// Pemeriksaan lengkap: bentuk teks + SSRF (resolusi DNS) untuk setiap URL.
/// `Err` berisi pesan ramah berbahasa Indonesia untuk dikirim ke user.
pub async fn check_user_message(text: &str) -> Result<(), String> {
    let split = check_text_shape(text)?;
    for url in split.urls {
        if let Err(e) = validate_public_url(url).await {
            return Err(format!("⚠️ {e}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_word_not_counted_and_urls_split() {
        let s = split_text("/dl https://example.com/a 720");
        assert_eq!(s.urls, vec!["https://example.com/a"]);
        assert_eq!(s.plain_chars, 4);
    }

    #[test]
    fn url_scheme_is_case_insensitive() {
        assert_eq!(split_text("HTTPS://Example.com/x").urls.len(), 1);
        assert_eq!(split_text("ftp://example.com").urls.len(), 0);
    }

    #[test]
    fn rejects_control_chars_but_allows_newline() {
        assert!(check_text_shape("halo\u{0}dunia").is_err());
        assert!(check_text_shape("halo\u{7}").is_err());
        assert!(check_text_shape("baris1\nbaris2\tok").is_ok());
    }

    #[test]
    fn rejects_overlong_plain_text_but_not_long_url() {
        let long = "a".repeat(MAX_TEXT_LEN + 50);
        assert!(check_text_shape(&format!("/play {long}")).is_err());
        let ok = "a".repeat(MAX_TEXT_LEN);
        assert!(check_text_shape(&format!("/play {ok}")).is_ok());
        let url = format!("https://example.com/{}", "a".repeat(1000));
        assert!(check_text_shape(&url).is_ok());
        let huge = format!("https://example.com/{}", "a".repeat(MAX_USER_URL_LEN));
        assert!(check_text_shape(&huge).is_err());
    }

    #[test]
    fn rejects_too_many_urls() {
        let many = "https://a.example.com ".repeat(MAX_URLS_PER_MESSAGE + 1);
        assert!(check_text_shape(&many).is_err());
    }

    #[tokio::test]
    async fn blocks_ssrf_targets_without_network() {
        for t in [
            "/info http://127.0.0.1/",
            "/ss http://localhost:8080/admin",
            "http://169.254.169.254/latest/meta-data/",
            "/dl http://[::1]/x",
            "/bypass http://10.0.0.5/a",
            "http://192.168.1.1/",
            "http://2130706433/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            let r = check_user_message(t).await;
            assert!(r.is_err(), "harus ditolak: {t}");
            let msg = r.unwrap_err();
            assert!(msg.starts_with("⚠️"), "{msg}");
        }
    }

    #[tokio::test]
    async fn plain_text_without_url_passes_without_network() {
        assert!(check_user_message("/play lagu enak").await.is_ok());
        assert!(check_user_message("/lirik faded").await.is_ok());
    }
}
