//! Mode maintenance (v32, no. 71): status tersimpan di disk
//! (`./data/maintenance.json`, tulis atomik seperti `social.json`)
//! supaya bertahan melewati restart server. File hilang/rusak =
//! maintenance mati (fail-open: bot tetap jalan).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Status maintenance: aktif + pesan owner yang ditampilkan ke pengguna.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Maintenance {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub message: String,
}

impl Maintenance {
    /// Maintenance mati.
    pub fn off() -> Self {
        Self::default()
    }

    /// Maintenance aktif dengan pesan owner.
    pub fn on(message: String) -> Self {
        Self {
            active: true,
            message,
        }
    }

    /// Pesan owner bila maintenance aktif, `None` bila mati.
    pub fn active_message(&self) -> Option<&str> {
        if self.active {
            Some(&self.message)
        } else {
            None
        }
    }

    /// Muat dari disk; file hilang/rusak → mati (bot tetap jalan).
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Simpan atomik (tulis tmp + rename). Tanpa path parent = tulis langsung.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = {
            let mut p = path.to_path_buf().into_os_string();
            p.push(format!(".tmp-{}", std::process::id()));
            PathBuf::from(p)
        };
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omniget_maint_test_{}_{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("maintenance.json")
    }

    #[test]
    fn save_load_roundtrip_keeps_active_and_message() {
        let path = temp_path("roundtrip");
        let m = Maintenance::on("Bot lagi diperbaiki.".into());
        m.save(&path).expect("save");
        let back = Maintenance::load(&path);
        assert_eq!(back, m);
        assert_eq!(back.active_message(), Some("Bot lagi diperbaiki."));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_or_corrupt_file_means_off() {
        let path = temp_path("missing");
        let _ = std::fs::remove_file(&path);
        assert_eq!(Maintenance::load(&path), Maintenance::off());
        assert_eq!(Maintenance::load(&path).active_message(), None);
        std::fs::write(&path, "{bukan json").expect("write");
        assert_eq!(Maintenance::load(&path), Maintenance::off());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn off_has_no_active_message() {
        assert_eq!(Maintenance::off().active_message(), None);
        assert!(!Maintenance::off().active);
    }
}
