//! Penyimpanan mailbox temp mail per user (v41).
//!
//! `mailbox_token` disimpan di disk (`data/tempmail.json`, di samping
//! `social.json`) supaya selamat dari restart bot terjadwal (tiap 15 menit)
//! — mailbox yang dibuat user tetap bisa dicek inbox-nya setelah restart.
//! Token TIDAK PERNAH ditampilkan ke user, dikirim lewat chat, atau ditulis
//! ke log: yang tampil hanya alamat + masa berlaku. Entri kedaluwarsa
//! (TTL 3 hari, mengikuti API v1.32.0) dibuang saat dibaca.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Batas mailbox aktif per user di bot (API membatasi 10 per key layanan
/// yang dipakai bersama semua user — bot membatasi per user jauh di bawahnya).
pub const TEMPMAIL_MAX_PER_USER: usize = 3;

/// Domain temp mail yang didukung API (urutan tampil di pemilih domain).
pub const TEMPMAIL_DEFAULT_DOMAIN: &str = "temp.tiiezhu.my.id";
pub const TEMPMAIL_ALT_DOMAIN: &str = "tiiezhu.web.id";
pub const TEMPMAIL_DOMAINS: [&str; 2] = [TEMPMAIL_DEFAULT_DOMAIN, TEMPMAIL_ALT_DOMAIN];

/// Validasi pola alamat restore: 16 hex huruf kecil + salah satu domain resmi.
pub fn is_valid_tempmail_restore_address(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some((local, domain)) = trimmed.split_once('@') else {
        return false;
    };
    local.len() == 16
        && local
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && TEMPMAIL_DOMAINS.contains(&domain)
}

/// TTL mailbox mengikuti API (3 hari / 72 jam).
const TEMPMAIL_TTL_SECS: u64 = 72 * 3600;

/// Satu mailbox milik user. `token` adalah rahasia (lihat header modul).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TempMailbox {
    /// Id pendek acak untuk callback Telegram (bukan alamat — alamat bisa
    /// panjang dan berubah; id stabil walau mailbox lain dihapus).
    pub id: String,
    pub address: String,
    pub expires_at_wib: String,
    pub token: String,
    pub created_unix: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TempMailData {
    #[serde(default)]
    mailboxes: HashMap<u64, Vec<TempMailbox>>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Penyimpanan mailbox temp mail. `path = None` berarti in-memory saja
/// (dipakai tes); di produksi selalu ada path.
pub struct TempMailStore {
    path: Option<PathBuf>,
    data: TempMailData,
}

impl TempMailStore {
    /// Hanya dipakai tes (produksi memakai `load` dengan path file).
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            data: TempMailData::default(),
        }
    }

    pub fn load(path: PathBuf) -> Self {
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<TempMailData>(&text) {
                Ok(mut data) => {
                    // v70 audit: buang token kedaluwarsa semua user saat load.
                    let now = now_unix();
                    for list in data.mailboxes.values_mut() {
                        list.retain(|m| m.created_unix.saturating_add(TEMPMAIL_TTL_SECS) > now);
                    }
                    data.mailboxes.retain(|_, l| !l.is_empty());
                    Self {
                        path: Some(path),
                        data,
                    }
                }
                Err(_) => {
                    // File rusak: amankan lalu mulai baru, jangan crash.
                    let backup = {
                        let mut p = path.clone().into_os_string();
                        p.push(format!(".corrupt-{}", now_unix()));
                        PathBuf::from(p)
                    };
                    let _ = std::fs::rename(&path, &backup);
                    let store = Self {
                        path: Some(path),
                        data: TempMailData::default(),
                    };
                    let _ = store.save();
                    store
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let store = Self {
                    path: Some(path),
                    data: TempMailData::default(),
                };
                let _ = store.save();
                store
            }
            Err(e) => {
                // v70 audit: error baca selain NotFound = readonly, jangan
                // menimpa file asli dengan data kosong.
                tracing::error!(error = %e, "gagal membaca tempmail.json — mode readonly");
                Self {
                    path: None,
                    data: TempMailData::default(),
                }
            }
        }
    }

    /// Simpan atomik (tulis tmp + rename). Tanpa path (in-memory) = no-op.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let text = serde_json::to_string_pretty(&self.data).map_err(std::io::Error::other)?;
        let tmp = {
            let mut p = path.clone().into_os_string();
            p.push(format!(".tmp-{}", std::process::id()));
            PathBuf::from(p)
        };
        std::fs::write(&tmp, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Simpan bila ada path; abaikan error (pemanggil tidak boleh crash karenanya).
    fn persist(&self) {
        if let Err(e) = self.save() {
            tracing::error!(error = %e, "GAGAL menyimpan tempmail.json");
        }
        if crate::db::enabled() {
            if let Ok(snap) = serde_json::to_value(&self.data) {
                crate::db::enqueue(crate::db::StoreKind::TempMail, snap);
            }
        }
    }

    /// Snapshot JSON untuk impor awal dual-write (v75). Berisi token
    /// rahasia — hanya untuk DB, tidak pernah ke log.
    pub fn snapshot_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.data).unwrap_or(serde_json::Value::Null)
    }

    fn prune_uid(&mut self, uid: u64) {
        let now = now_unix();
        if let Some(list) = self.data.mailboxes.get_mut(&uid) {
            list.retain(|m| m.created_unix.saturating_add(TEMPMAIL_TTL_SECS) > now);
        }
        if self.data.mailboxes.get(&uid).is_some_and(|l| l.is_empty()) {
            self.data.mailboxes.remove(&uid);
        }
    }

    /// Daftar mailbox aktif user (kedaluwarsa sudah dibuang), urutan dibuat.
    pub fn list(&mut self, uid: u64) -> Vec<TempMailbox> {
        self.prune_uid(uid);
        self.data.mailboxes.get(&uid).cloned().unwrap_or_default()
    }

    /// Ambil satu mailbox berdasarkan id pendek.
    pub fn get(&mut self, uid: u64, id: &str) -> Option<TempMailbox> {
        self.list(uid).into_iter().find(|m| m.id == id)
    }

    /// Tambah mailbox. Gagal bila user sudah di batas
    /// ([`TEMPMAIL_MAX_PER_USER`]). Bila alamat yang sama sudah ada (mis.
    /// entri basi lokal saat dipulihkan), entri lama diganti token barunya.
    pub fn add(&mut self, uid: u64, mailbox: TempMailbox) -> Result<(), TempMailStoreError> {
        self.prune_uid(uid);
        let list = self.data.mailboxes.entry(uid).or_default();
        list.retain(|m| !m.address.eq_ignore_ascii_case(&mailbox.address));
        if list.len() >= TEMPMAIL_MAX_PER_USER {
            return Err(TempMailStoreError::LimitReached);
        }
        list.push(mailbox);
        self.persist();
        Ok(())
    }

    /// Hapus mailbox dari penyimpanan (dipakai setelah DELETE ke API berhasil
    /// atau saat API menjawab 404 — mailbox sudah tidak ada di server).
    /// Mengembalikan mailbox yang dihapus, bila ada.
    pub fn remove(&mut self, uid: u64, id: &str) -> Option<TempMailbox> {
        self.prune_uid(uid);
        let list = self.data.mailboxes.get_mut(&uid)?;
        let pos = list.iter().position(|m| m.id == id)?;
        let removed = list.remove(pos);
        if list.is_empty() {
            self.data.mailboxes.remove(&uid);
        }
        self.persist();
        Some(removed)
    }

    /// Jumlah mailbox aktif user (untuk tes/log — tanpa alamat/token).
    pub fn count(&mut self, uid: u64) -> usize {
        self.list(uid).len()
    }
}

/// Gagal menambah mailbox karena batas per user tercapai.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempMailStoreError {
    LimitReached,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mailbox(id: &str, created_unix: u64) -> TempMailbox {
        TempMailbox {
            id: id.to_string(),
            address: format!("{id}@temp.tiiezhu.my.id"),
            expires_at_wib: "2026-12-09T19:00:00+07:00".to_string(),
            token: format!("tm_secret_{id}"),
            created_unix,
        }
    }

    #[test]
    fn add_up_to_limit_then_rejects() {
        let mut store = TempMailStore::in_memory();
        let now = now_unix();
        for i in 0..TEMPMAIL_MAX_PER_USER {
            assert!(store.add(7, mailbox(&format!("m{i}"), now)).is_ok());
        }
        assert_eq!(
            store.add(7, mailbox("m9", now)),
            Err(TempMailStoreError::LimitReached)
        );
        // User lain tidak terpengaruh batas user ini.
        assert!(store.add(8, mailbox("m0", now)).is_ok());
        assert_eq!(store.count(7), TEMPMAIL_MAX_PER_USER);
    }

    #[test]
    fn expired_entries_are_pruned_on_read() {
        let mut store = TempMailStore::in_memory();
        let now = now_unix();
        assert_eq!(TEMPMAIL_TTL_SECS, 72 * 3600);
        // 48 jam lalu masih aktif (TTL 3 hari = 72 jam).
        let forty_eight_hours_ago = now.saturating_sub(48 * 3600);
        // 73 jam lalu sudah kedaluwarsa.
        let seventy_three_hours_ago = now.saturating_sub(73 * 3600);
        assert!(store
            .add(7, mailbox("old", seventy_three_hours_ago))
            .is_ok());
        assert!(store.add(7, mailbox("day2", forty_eight_hours_ago)).is_ok());
        assert!(store.add(7, mailbox("new", now)).is_ok());
        let list = store.list(7);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "day2");
        assert_eq!(list[1].id, "new");
        assert!(store.get(7, "old").is_none());
    }

    #[test]
    fn remove_by_id_and_missing_is_none() {
        let mut store = TempMailStore::in_memory();
        let now = now_unix();
        assert!(store.add(7, mailbox("a", now)).is_ok());
        assert!(store.add(7, mailbox("b", now)).is_ok());
        assert!(store.remove(7, "zz").is_none());
        let removed = store.remove(7, "a").expect("harus ada");
        assert_eq!(removed.address, "a@temp.tiiezhu.my.id");
        assert_eq!(store.count(7), 1);
        // Token tetap tersimpan utuh di store (bukan urusan format pesan).
        assert_eq!(store.get(7, "b").unwrap().token, "tm_secret_b");
    }

    #[test]
    fn save_load_roundtrip_preserves_mailboxes() {
        let dir = std::env::temp_dir().join(format!(
            "tempmail-test-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("tempmail.json");
        let now = now_unix();
        {
            let mut store = TempMailStore::load(path.clone());
            assert!(store.add(7, mailbox("x", now)).is_ok());
            assert!(store.add(7, mailbox("y", now)).is_ok());
        }
        let mut loaded = TempMailStore::load(path.clone());
        assert_eq!(loaded.count(7), 2);
        assert_eq!(loaded.get(7, "x").unwrap().token, "tm_secret_x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_replaces_existing_address_with_new_token_without_duplicate() {
        let mut store = TempMailStore::in_memory();
        let now = now_unix();
        let mut old = mailbox("old_id", now);
        old.address = "0011223344556677@temp.tiiezhu.my.id".to_string();
        old.token = "tm_old_token".to_string();
        assert!(store.add(7, old).is_ok());

        let mut restored = mailbox("new_id", now);
        restored.address = "0011223344556677@temp.tiiezhu.my.id".to_string();
        restored.token = "tm_restored_token".to_string();
        assert!(store.add(7, restored).is_ok());

        assert_eq!(store.count(7), 1);
        assert!(store.get(7, "old_id").is_none());
        let saved = store.get(7, "new_id").expect("mailbox pulihan harus ada");
        assert_eq!(saved.token, "tm_restored_token");
        assert!(store.remove(7, "new_id").is_some());
        assert_eq!(store.count(7), 0);
    }

    #[test]
    fn restore_address_validation_accepts_both_domains_and_rejects_invalid() {
        for ok in [
            "a1b2c3d4e5f6a7b8@temp.tiiezhu.my.id",
            "0011223344556677@tiiezhu.web.id",
            "  0123456789abcdef@tiiezhu.web.id  ",
        ] {
            assert!(
                is_valid_tempmail_restore_address(ok),
                "seharusnya valid: {ok}"
            );
        }
        for bad in [
            "",
            "   ",
            "a1b2c3d4e5f6a7b8",
            "A1B2C3D4E5F6A7B8@temp.tiiezhu.my.id",
            "a1b2c3d4e5f6a7b8@TEMP.TIIEZHU.MY.ID",
            "a1b2c3d4e5f6a7b8@example.com",
            "a1b2c3d4e5f6a7b8@sub.tiiezhu.web.id",
            "a1b2c3d4e5f6a7b@tiiezhu.web.id",
            "a1b2c3d4e5f6a7b89@tiiezhu.web.id",
            "g1b2c3d4e5f6a7b8@tiiezhu.web.id",
            "a1b2c3d4e5f6a7b8@a@tiiezhu.web.id",
            "a1b2 c3d4e5f6a7b8@tiiezhu.web.id",
        ] {
            assert!(
                !is_valid_tempmail_restore_address(bad),
                "seharusnya ditolak: {bad}"
            );
        }
    }
}
