//! Identitas bot: pemeriksaan anti-clone, watermark "bot resmi", dan ID instance.

use crate::i18n::{t, tf, Lang};

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};

/// Normalisasi username: buang `@` di depan, lowercase, trim.
fn norm(raw: &str) -> String {
    raw.trim().trim_start_matches('@').to_ascii_lowercase()
}

/// Bandingkan username dari `getMe` dengan `EXPECTED_BOT_USERNAME`.
/// `expected = None` → pemeriksaan dilewati. Pesan error memakai kunci
/// i18n (ID default) supaya bisa diterjemahkan ke bahasa pengguna.
pub fn verify_username(expected: Option<&str>, actual: Option<&str>) -> Result<()> {
    verify_username_in(expected, actual, Lang::Id)
}

/// Seperti [`verify_username`], dengan bahasa pesan error yang dipilih
/// (v36: user EN mendapat alasan dalam bahasa Inggris).
pub fn verify_username_in(expected: Option<&str>, actual: Option<&str>, lang: Lang) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let Some(actual) = actual else {
        bail!(t(lang, "identity.verify_no_username").to_string());
    };
    if norm(expected) != norm(actual) {
        bail!(tf(
            lang,
            "identity.verify_mismatch",
            &[&norm(expected), &norm(actual)]
        ));
    }
    Ok(())
}

/// ID unik per proses (format UUID v4) untuk korelasi log. Bukan rahasia, bukan kunci keamanan.
pub fn generate_instance_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let pid = u64::from(std::process::id());
    // RandomState membawa kunci acak per-proses dari OS.
    let mut bytes = [0u8; 16];
    for (i, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(nanos);
        h.write_u64(pid);
        h.write_u64(i as u64);
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Footer watermark identitas resmi. Username diambil dari `getMe` saat runtime.
pub fn official_footer(username: Option<&str>, lang: Lang) -> String {
    match username {
        Some(u) => tf(lang, "identity.footer_official", &[u]),
        None => t(lang, "identity.footer_unofficial").to_string(),
    }
}

/// Teks hasil verifikasi identitas bot resmi.
pub fn verify_text(username: Option<&str>, lang: Lang) -> String {
    let who = username.map_or_else(
        || t(lang, "identity.verify_who_default").to_string(),
        |u| format!("@{u}"),
    );
    tf(lang, "identity.verify_text", &[&who])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_when_expected_empty() {
        assert!(verify_username(None, Some("apa_saja_bot")).is_ok());
        assert!(verify_username(None, None).is_ok());
    }

    #[test]
    fn match_is_case_insensitive_and_ignores_at() {
        assert!(verify_username(Some("@FreeToolsBot"), Some("freetoolsbot")).is_ok());
        assert!(verify_username(Some("freetoolsbot"), Some("FreeToolsBot")).is_ok());
    }

    #[test]
    fn mismatch_fails_with_clear_message() {
        let e = verify_username(Some("freetoolsbot"), Some("freet00lsbot"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("tidak cocok"), "{e}");
        assert!(e.contains("tiruan"), "{e}");
        assert!(verify_username(Some("freetoolsbot"), None).is_err());
    }

    #[test]
    fn instance_id_is_uuid_v4_shaped_and_unique() {
        let a = generate_instance_id();
        let b = generate_instance_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('4'));
        assert!(a.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
    }

    #[test]
    fn footer_and_verify_contain_username() {
        assert!(
            official_footer(Some("FreeToolsBot"), Lang::Id).contains("✅ Bot resmi: @FreeToolsBot")
        );
        assert!(official_footer(None, Lang::Id).contains("Verifikasi Bot"));
        assert!(verify_text(Some("FreeToolsBot"), Lang::Id).contains("@FreeToolsBot"));
        assert!(verify_text(None, Lang::Id).contains("OTP"));
        assert!(official_footer(Some("FreeToolsBot"), Lang::En)
            .contains("✅ Official bot: @FreeToolsBot"));
        assert!(verify_text(Some("FreeToolsBot"), Lang::En).contains("@FreeToolsBot"));
    }
}
