//! Sesi anggota Tiiezhu API (v31, kontrak v1.24 no. 23).
//!
//! Member bot (punya akun di API) memakai token sesi `tzmbr_` 30 hari untuk
//! semua endpoint anggota. Guest (bukan Member) tetap memakai `social.json`
//! lokal dan TIDAK pernah menyentuh endpoint ini.
//!
//! Token sesi disimpan di memori saja (cache `AppState::member_sessions`),
//! tidak pernah ditulis ke disk, log, atau chat.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::omniget::CancellationToken;
use crate::tiiezhu::TiiezhuClientError;
use crate::AppState;

/// Sesi anggota yang di-cache di memori.
#[derive(Debug, Clone)]
pub(crate) struct CachedSession {
    pub token: String,
    /// Unix detik kapan cache dianggap kedaluwarsa (30 hari − margin 1 jam
    /// dari waktu penerbitan; 401 dari server tetap membatalkan lebih awal).
    pub expires_unix: u64,
}

/// Masa berlaku sesi anggota: 30 hari (kontrak v1.24).
pub(crate) const MEMBER_SESSION_TTL_SECS: u64 = 30 * 24 * 3600;
/// Margin keamanan sebelum kedaluwarsa.
const MEMBER_SESSION_MARGIN_SECS: u64 = 3600;

/// Klasifikasi error endpoint anggota → pesan user yang tepat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MemberErrorKind {
    /// Bukan Member (belum daftar) — arahkan ke /daftar.
    NotMember,
    /// Member di-blacklist di API.
    Blacklisted,
    /// Sesi kedaluwarsa/tidak valid — coba terbitkan ulang.
    SessionExpired,
    /// Key lama (pre-v1.24) tidak bisa dilihat — arahkan rotate.
    KeyNotRevealable,
    /// Rate limit reveal (5x/jam).
    RevealRateLimited,
    /// Bonus harian sudah diklaim hari ini.
    BonusAlreadyClaimed,
    /// Kuota tidak cukup (kirim/minta/approve).
    InsufficientQuota,
    /// Sudah ada permintaan pending ke target yang sama.
    RequestAlreadyPending,
    /// Kode redeem gagal (pesan aman untuk user).
    RedeemFailed(String),
    /// API tidak bisa dihubungi / gangguan / rate limit sesi.
    ApiUnavailable,
    /// Lainnya (pesan aman dari server).
    Other(String),
}

pub(crate) fn classify_member_error(err: &anyhow::Error) -> MemberErrorKind {
    let Some(e) = err.downcast_ref::<TiiezhuClientError>() else {
        return MemberErrorKind::ApiUnavailable;
    };
    let code = e.code.as_deref().unwrap_or("");
    match code {
        "member_not_found" => MemberErrorKind::NotMember,
        "member_blacklisted" => MemberErrorKind::Blacklisted,
        "key_not_revealable" => MemberErrorKind::KeyNotRevealable,
        "reveal_rate_limited" => MemberErrorKind::RevealRateLimited,
        "daily_bonus_already_claimed" => MemberErrorKind::BonusAlreadyClaimed,
        "insufficient_quota" => MemberErrorKind::InsufficientQuota,
        "friend_quota_request_pending" | "quota_request_pending" => {
            MemberErrorKind::RequestAlreadyPending
        }
        "redeem_invalid" | "redeem_code_not_found" => {
            MemberErrorKind::RedeemFailed("Kode redeem tidak ditemukan.".into())
        }
        "redeem_disabled" => {
            MemberErrorKind::RedeemFailed("Kode redeem ini sudah dinonaktifkan.".into())
        }
        "redeem_expired" => {
            MemberErrorKind::RedeemFailed("Kode redeem ini sudah kedaluwarsa.".into())
        }
        "redeem_max_reached" => {
            MemberErrorKind::RedeemFailed("Kode redeem ini sudah mencapai batas penerima.".into())
        }
        "redeem_already_claimed" => {
            MemberErrorKind::RedeemFailed("Kamu sudah menukar kode ini.".into())
        }
        "redeem_abuse" => MemberErrorKind::RedeemFailed(
            "Terlalu banyak percobaan gagal. Akunmu dibatasi sementara.".into(),
        ),
        _ => match e.status {
            401 => MemberErrorKind::SessionExpired,
            429 | 502 | 503 | 504 => MemberErrorKind::ApiUnavailable,
            _ => MemberErrorKind::Other(e.message.clone()),
        },
    }
}

/// Ambil token sesi anggota untuk `uid` (dari cache bila masih berlaku,
/// kalau tidak terbitkan baru via `POST /v1/bot/members/{id}/session`).
/// Token TIDAK pernah di-log — jangan masukkan ke pesan error.
pub(crate) async fn ensure_member_session(
    state: &Arc<AppState>,
    uid: u64,
    cancel: &CancellationToken,
) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(cached) = state
        .member_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&uid)
        .filter(|c| c.expires_unix > now)
    {
        return Ok(cached.token.clone());
    }
    let session = state
        .tiiezhu
        .issue_member_session(uid as i64, cancel)
        .await?;
    let token = session.token.clone();
    state
        .member_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            uid,
            CachedSession {
                token: token.clone(),
                expires_unix: now + MEMBER_SESSION_TTL_SECS - MEMBER_SESSION_MARGIN_SECS,
            },
        );
    Ok(token)
}

/// Hapus sesi anggota dari cache (dipanggil saat server menjawab 401 —
/// sesi dicabut/diblokir — agar percobaan berikutnya menerbitkan sesi baru).
pub(crate) fn forget_member_session(state: &Arc<AppState>, uid: u64) {
    state
        .member_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&uid);
}

/// Ambil token sesi anggota dari cache SAJA, tanpa menerbitkan sesi baru
/// (v37 no. 165). Dipakai alur logout/revoke-all: bila tidak ada sesi
/// cache, tidak ada yang bisa dicabut dari sisi bot — dan yang terpenting,
/// alur ini TIDAK boleh memanggil `with_member_session`, karena retry-401
/// di sana akan menerbitkan sesi baru diam-diam tepat setelah token dicabut.
pub(crate) fn cached_member_token(state: &Arc<AppState>, uid: u64) -> Option<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    state
        .member_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&uid)
        .filter(|c| c.expires_unix > now)
        .map(|c| c.token.clone())
}

/// Jalankan panggilan anggota; bila server menjawab 401 (sesi tidak valid),
/// buang cache lalu coba SEKALI lagi dengan sesi baru. Bila gagal lagi,
/// kembalikan error terakhir. Closure menerima token sesi dan salinan
/// `CancellationToken` miliknya (agar future bisa memiliki keduanya).
pub(crate) async fn with_member_session<T, F, Fut>(
    state: &Arc<AppState>,
    uid: u64,
    cancel: &CancellationToken,
    f: F,
) -> Result<T>
where
    F: Fn(String, CancellationToken) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let token = ensure_member_session(state, uid, cancel).await?;
    match f(token, cancel.clone()).await {
        Ok(v) => Ok(v),
        Err(e) if matches!(classify_member_error(&e), MemberErrorKind::SessionExpired) => {
            forget_member_session(state, uid);
            let token = ensure_member_session(state, uid, cancel).await?;
            f(token, cancel.clone()).await
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiiezhu::TiiezhuClientError;

    fn err(status: u16, code: &str) -> anyhow::Error {
        TiiezhuClientError {
            status,
            code: Some(code.to_string()),
            message: format!("{code} (pesan server)"),
        }
        .into()
    }

    #[test]
    fn classify_member_errors() {
        assert_eq!(
            classify_member_error(&err(404, "member_not_found")),
            MemberErrorKind::NotMember
        );
        assert_eq!(
            classify_member_error(&err(403, "member_blacklisted")),
            MemberErrorKind::Blacklisted
        );
        assert_eq!(
            classify_member_error(&err(401, "invalid_member_session")),
            MemberErrorKind::SessionExpired
        );
        assert_eq!(
            classify_member_error(&err(410, "key_not_revealable")),
            MemberErrorKind::KeyNotRevealable
        );
        assert_eq!(
            classify_member_error(&err(429, "reveal_rate_limited")),
            MemberErrorKind::RevealRateLimited
        );
        assert_eq!(
            classify_member_error(&err(400, "daily_bonus_already_claimed")),
            MemberErrorKind::BonusAlreadyClaimed
        );
        assert_eq!(
            classify_member_error(&err(400, "insufficient_quota")),
            MemberErrorKind::InsufficientQuota
        );
        assert_eq!(
            classify_member_error(&err(400, "friend_quota_request_pending")),
            MemberErrorKind::RequestAlreadyPending
        );
        assert_eq!(
            classify_member_error(&err(400, "redeem_expired")),
            MemberErrorKind::RedeemFailed("Kode redeem ini sudah kedaluwarsa.".into())
        );
        assert_eq!(
            classify_member_error(&err(404, "redeem_code_not_found")),
            MemberErrorKind::RedeemFailed("Kode redeem tidak ditemukan.".into())
        );
        assert_eq!(
            classify_member_error(&err(429, "bot_session_rate_limited")),
            MemberErrorKind::ApiUnavailable
        );
        assert_eq!(
            classify_member_error(&anyhow::anyhow!("timeout jaringan")),
            MemberErrorKind::ApiUnavailable
        );
        assert!(matches!(
            classify_member_error(&err(422, "validation_error")),
            MemberErrorKind::Other(_)
        ));
    }
}
