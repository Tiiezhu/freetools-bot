//! Penyimpanan tujuan kirim hasil unduhan per user (v42, no. 85).
//!
//! Satu user punya SATU tujuan (channel/grup yang ia kelola). Tujuan hanya
//! disimpan setelah bot terverifikasi sebagai admin di sana (cek
//! `getChatMember` di `tool_handlers::save_channel_dest`) — jadi hasil
//! unduhan user A tidak pernah terkirim ke tujuan user B. Disimpan di disk
//! (`data/channel.json`, di samping `social.json`) supaya selamat dari
//! restart bot terjadwal. Yang disimpan hanya ID chat + label tampilan
//! (judul/@username) + status aktif — TANPA token atau data member.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// Satu tujuan kirim milik user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelDest {
    /// ID chat tujuan (negatif: channel/grup; ID positif ditolak saat simpan).
    pub chat_id: i64,
    /// Label tampilan (judul channel/grup atau @username), dipotong saat simpan.
    pub label: String,
    /// Bila mati, hasil unduhan tidak diteruskan sampai dihidupkan lagi.
    pub enabled: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ChannelData {
    #[serde(default)]
    dests: HashMap<u64, ChannelDest>,
}

/// Penyimpanan tujuan channel. `path = None` berarti in-memory saja
/// (dipakai tes); di produksi selalu ada path.
pub struct ChannelStore {
    path: Option<PathBuf>,
    data: ChannelData,
}

impl ChannelStore {
    /// Hanya dipakai tes (produksi memakai `load` dengan path file).
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            data: ChannelData::default(),
        }
    }

    pub fn load(path: PathBuf) -> Self {
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<ChannelData>(&text) {
                Ok(data) => Self {
                    path: Some(path),
                    data,
                },
                Err(_) => {
                    // File rusak: amankan lalu mulai baru, jangan crash.
                    let backup = {
                        let mut p = path.clone().into_os_string();
                        p.push(format!(
                            ".corrupt-{}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0)
                        ));
                        PathBuf::from(p)
                    };
                    let _ = std::fs::rename(&path, &backup);
                    let store = Self {
                        path: Some(path),
                        data: ChannelData::default(),
                    };
                    let _ = store.save();
                    store
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let store = Self {
                    path: Some(path),
                    data: ChannelData::default(),
                };
                let _ = store.save();
                store
            }
            Err(_) => Self {
                path: Some(path),
                data: ChannelData::default(),
            },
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
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Simpan bila ada path; abaikan error (pemanggil tidak boleh crash karenanya).
    fn persist(&self) {
        let _ = self.save();
        if crate::db::enabled() {
            if let Ok(snap) = serde_json::to_value(&self.data) {
                crate::db::enqueue(crate::db::StoreKind::Channel, snap);
            }
        }
    }

    /// Snapshot JSON untuk impor awal dual-write (v75).
    pub fn snapshot_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.data).unwrap_or(serde_json::Value::Null)
    }

    /// Tujuan aktif user (hanya yang `enabled`).
    pub fn active(&self, uid: u64) -> Option<ChannelDest> {
        self.data.dests.get(&uid).filter(|d| d.enabled).cloned()
    }

    /// Tujuan user apa pun statusnya (untuk panel /saluran).
    pub fn get(&self, uid: u64) -> Option<ChannelDest> {
        self.data.dests.get(&uid).cloned()
    }

    /// Simpan/timpa tujuan user (sudah lolos verifikasi admin di pemanggil).
    pub fn set(&mut self, uid: u64, dest: ChannelDest) {
        self.data.dests.insert(uid, dest);
        self.persist();
    }

    /// Hidup/matikan tujuan. `None` bila user belum punya tujuan.
    pub fn set_enabled(&mut self, uid: u64, enabled: bool) -> Option<ChannelDest> {
        let dest = self.data.dests.get_mut(&uid)?;
        dest.enabled = enabled;
        let out = dest.clone();
        self.persist();
        Some(out)
    }

    /// Hapus tujuan user. Mengembalikan tujuan yang dihapus, bila ada.
    pub fn remove(&mut self, uid: u64) -> Option<ChannelDest> {
        let removed = self.data.dests.remove(&uid);
        if removed.is_some() {
            self.persist();
        }
        removed
    }

    /// Jumlah user yang punya tujuan (untuk log startup — tanpa isi).
    pub fn count(&self) -> usize {
        self.data.dests.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dest(chat_id: i64) -> ChannelDest {
        ChannelDest {
            chat_id,
            label: format!("ch{chat_id}"),
            enabled: true,
        }
    }

    #[test]
    fn set_get_active_toggle_remove_per_user() {
        let mut store = ChannelStore::in_memory();
        assert!(store.get(7).is_none());
        assert!(store.active(7).is_none());
        store.set(7, dest(-1001));
        assert_eq!(store.get(7).unwrap().chat_id, -1001);
        assert_eq!(store.active(7).unwrap().chat_id, -1001);
        // Toggle mati: get tetap ada, active hilang.
        assert!(!store.set_enabled(7, false).unwrap().enabled);
        assert!(store.get(7).is_some());
        assert!(store.active(7).is_none());
        assert!(store.set_enabled(7, true).unwrap().enabled);
        assert!(store.active(7).is_some());
        // User lain tidak terpengaruh; timpa tujuan mengganti yang lama.
        store.set(8, dest(-1002));
        assert_eq!(store.active(8).unwrap().chat_id, -1002);
        store.set(7, dest(-1009));
        assert_eq!(store.active(7).unwrap().chat_id, -1009);
        assert_eq!(store.active(8).unwrap().chat_id, -1002);
        // Hapus: user lain tetap ada; hapus yang tidak ada = None.
        assert_eq!(store.remove(7).unwrap().chat_id, -1009);
        assert!(store.get(7).is_none());
        assert!(store.remove(7).is_none());
        assert!(store.set_enabled(7, true).is_none());
        assert!(store.active(8).is_some());
    }

    #[test]
    fn save_load_roundtrip_preserves_dest() {
        let dir = std::env::temp_dir().join(format!(
            "channel-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("channel.json");
        {
            let mut store = ChannelStore::load(path.clone());
            store.set(7, dest(-1001));
            store.set(
                8,
                ChannelDest {
                    chat_id: -1002,
                    label: "mati".to_string(),
                    enabled: false,
                },
            );
        }
        let loaded = ChannelStore::load(path.clone());
        assert_eq!(loaded.active(7).unwrap().chat_id, -1001);
        assert!(loaded.active(8).is_none());
        assert_eq!(loaded.get(8).unwrap().label, "mati");
        assert_eq!(loaded.count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
