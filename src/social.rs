//! Penyimpanan lokal & logika sosial Free Tools v29:
//! registri pengguna, saldo kuota hadiah (teman/hadiah), permintaan kuota,
//! redeem code + anti-alt, laporan bug, dan blacklist.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::i18n::{t, tf, Lang};

/// 8 byte acak kriptografis dari OS (`/dev/urandom`); fallback ke
/// `RandomState` (juga di-seed OS) bila berkas tidak bisa dibaca.
pub fn crypto_random_bytes() -> [u8; 8] {
    // JANGAN std::fs::read("/dev/urandom"): /dev/urandom tidak pernah EOF,
    // read() akan mengalokasikan tanpa batas sampai OOM. Baca tepat 8 byte.
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let mut out = [0u8; 8];
        if f.read_exact(&mut out).is_ok() {
            return out;
        }
    }
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h = RandomState::new().build_hasher();
    h.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
    );
    h.write_u64(std::process::id() as u64);
    h.finish().to_le_bytes()
}

/// Hash SHA-256 (hex) dari kode redeem yang dinormalisasi. Yang disimpan
/// di `social.json` hanya hash ini — kode plaintext tidak pernah tersimpan.
pub fn redeem_code_hash(normalized_code: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(normalized_code.as_bytes());
    let out = hasher.finalize();
    out.iter().map(|b| format!("{b:02x}")).collect()
}

pub const MAX_TRANSFER_AMOUNT: u32 = 500;
pub const MAX_REDEEM_CODE_AMOUNT: u32 = 1000;
pub const MAX_REQUEST_REASON_CHARS: usize = 300;
pub const MAX_BUG_FEATURE_CHARS: usize = 100;
pub const MAX_BUG_RESULT_CHARS: usize = 1000;
pub const MAX_REQUESTS_PER_DAY: u32 = 3;
pub const REQUEST_COOLDOWN_SECS: u64 = 600;
pub const MAX_REPORTS_PER_DAY: u32 = 5;
pub const REPORT_COOLDOWN_SECS: u64 = 60;
pub const MAX_REDEEM_SUCCESS_PER_DAY: u32 = 3;
pub const MAX_REDEEM_FAIL_PER_DAY: u32 = 5;
pub const AUTO_BLACKLIST_FAIL_24H: usize = 10;
pub const ANTI_ALT_MIN_AGE_SECS: u64 = 86_400;
pub const ANTI_ALT_BURST_WINDOW_SECS: u64 = 3_600;
pub const ANTI_ALT_BURST_MIN_ACCOUNTS: usize = 3;

const WIB_OFFSET_SECS: u64 = 7 * 3600;
const SECS_PER_DAY: u64 = 86_400;
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayCount {
    pub day: u64,
    pub count: u32,
}

fn default_lang_code() -> String {
    "id".to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: u64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
    pub first_seen: u64,
    pub last_seen: u64,
    #[serde(default)]
    pub is_member: bool,
    #[serde(default)]
    pub completed_jobs: u32,
    #[serde(default)]
    pub gift_friend: u32,
    #[serde(default)]
    pub gift_owner: u32,
    #[serde(default)]
    pub redeemed_codes: Vec<String>,
    #[serde(default)]
    pub failed_redeem_today: DayCount,
    #[serde(default)]
    pub success_redeem_today: DayCount,
    #[serde(default)]
    pub failed_redeem_24h: Vec<u64>,
    #[serde(default)]
    pub requests_today: DayCount,
    #[serde(default)]
    pub last_request_at: u64,
    #[serde(default)]
    pub reports_today: DayCount,
    #[serde(default)]
    pub last_report_at: u64,
    #[serde(default)]
    pub blacklisted: bool,
    #[serde(default)]
    pub blacklist_reason: Option<String>,
    /// Preferensi bahasa antarmuka: "id" (default) / "en".
    /// Field hilang di social.json v29 = "id" (migrasi aman).
    #[serde(default = "default_lang_code")]
    pub lang: String,
    /// Apakah user sudah pernah memilih bahasa (v31: pemilih bahasa pertama
    /// kali setelah /start). Field hilang = false (pengguna lama langsung
    /// masuk intro seperti biasa — tidak dipaksa memilih ulang).
    #[serde(default)]
    pub lang_set: bool,
    /// Apakah user sudah menyelesaikan/melewati onboarding (v32).
    /// Field hilang = false (file lama tetap terbaca).
    #[serde(default)]
    pub onboarded: bool,
    /// Mode hemat kuota (v36, /hemat): ON → /info & /dl otomatis 360p.
    #[serde(default)]
    pub hemat: bool,
    /// Waktu pengajuan cabut blokir terakhir (v36, /ajukan), detik UNIX.
    /// Maks 1 pengajuan/hari (hari WIB). Field hilang = 0 (belum pernah).
    #[serde(default)]
    pub last_appeal_at: u64,
}

/// Satu penilaian pengguna (v36, /rate). Statistik agregat (/ratingstats)
/// hanya memakai `stars` — tanpa nama/identitas penilai.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rating {
    pub uid: u64,
    pub stars: u8,
    #[serde(default)]
    pub note: String,
    pub ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemCode {
    /// Hash SHA-256 (hex) dari kode yang dinormalisasi — BUKAN kode plaintext.
    /// Sejak v36 kode plaintext tidak pernah disimpan di `social.json`.
    pub code: String,
    /// Petunjuk tampilan untuk owner (4 karakter awal + panjang), mis. "FT-A…" —
    /// cukup untuk mengenali kode tanpa menyimpan kode utuh.
    #[serde(default)]
    pub code_hint: String,
    pub amount: u32,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub max_recipients: Option<u32>,
    #[serde(default)]
    pub redeemed_by: Vec<u64>,
    #[serde(default)]
    pub redeem_events: Vec<(u64, u64)>,
    pub created_by: u64,
    pub created_at: u64,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestTarget {
    Owner,
    Friend(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestStatus {
    Pending,
    Approved,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaRequest {
    pub id: u64,
    pub from_id: u64,
    pub to: RequestTarget,
    pub reason: String,
    pub status: RequestStatus,
    pub created_at: u64,
    #[serde(default)]
    pub resolved_by: Option<u64>,
    #[serde(default)]
    pub granted_amount: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReportStatus {
    Baru,
    Diproses,
    Selesai,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BugReport {
    pub id: u64,
    pub reporter_id: u64,
    pub feature: String,
    pub result: String,
    pub created_at: u64,
    pub status: ReportStatus,
}

fn default_next_id() -> u64 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocialData {
    #[serde(default)]
    pub users: HashMap<u64, UserRecord>,
    #[serde(default)]
    pub codes: HashMap<String, RedeemCode>,
    #[serde(default)]
    pub requests: Vec<QuotaRequest>,
    #[serde(default)]
    pub reports: Vec<BugReport>,
    #[serde(default = "default_next_id")]
    pub next_request_id: u64,
    #[serde(default = "default_next_id")]
    pub next_report_id: u64,
    /// Penilaian pengguna (v36, /rate). Dibatasi 5.000 entri terbaru.
    #[serde(default)]
    pub ratings: Vec<Rating>,
}

impl Default for SocialData {
    fn default() -> Self {
        Self {
            users: HashMap::new(),
            codes: HashMap::new(),
            requests: Vec::new(),
            reports: Vec::new(),
            next_request_id: 1,
            next_report_id: 1,
            ratings: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GiftSource {
    Friend,
    Owner,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoBlacklistAlert {
    pub blacklisted_ids: Vec<u64>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemOutcome {
    Success {
        code: String,
        amount: u32,
        new_gift_owner: u32,
        alert: Option<AutoBlacklistAlert>,
    },
    Failed {
        message: String,
        alert: Option<AutoBlacklistAlert>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveRequestError {
    NotFound,
    Unauthorized,
    AlreadyResolved,
    InsufficientBalance { have: u32, need: u32 },
    InvalidAmount,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRequest {
    pub request: QuotaRequest,
    pub recipient_new_gift_friend: u32,
    pub recipient_new_gift_owner: u32,
}

pub struct SocialStore {
    path: Option<PathBuf>,
    data: SocialData,
}

pub fn wib_day(unix_secs: u64) -> u64 {
    unix_secs.saturating_add(WIB_OFFSET_SECS) / SECS_PER_DAY
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Format "YYYY-MM-DD HH:MM WIB" dari unix detik (algoritma civil-from-days).
pub fn format_wib_timestamp(unix_secs: u64) -> String {
    let days = unix_secs.saturating_add(WIB_OFFSET_SECS) / SECS_PER_DAY;
    let secs_of_day = unix_secs.saturating_add(WIB_OFFSET_SECS) % SECS_PER_DAY;
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02} WIB")
}

/// Bersihkan teks user: buang karakter kontrol & bidi (U+202A–U+202E, U+2066–U+2069,
/// U+200E/U+200F), rapikan spasi, potong ke `max_chars` karakter.
pub fn sanitize_plain_text(raw: &str, max_chars: usize, single_line: bool) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_control() {
            if single_line && (c == '\n' || c == '\r' || c == '\t') {
                cleaned.push(' ');
            }
            // Karakter kontrol lain dibuang (termasuk \0).
            continue;
        }
        match c {
            '\u{202A}' | '\u{202B}' | '\u{202C}' | '\u{202D}' | '\u{202E}' | '\u{2066}'
            | '\u{2067}' | '\u{2068}' | '\u{2069}' | '\u{200E}' | '\u{200F}' => continue,
            _ => cleaned.push(c),
        }
    }
    let collapsed = if single_line {
        cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        cleaned
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let trimmed = collapsed.trim();
    if trimmed.chars().count() > max_chars {
        trimmed.chars().take(max_chars).collect()
    } else {
        trimmed.to_string()
    }
}

pub fn normalize_redeem_code(raw: &str) -> String {
    raw.to_uppercase()
        .replace(' ', "")
        .trim_matches('-')
        .to_string()
}

pub fn validate_custom_redeem_code(raw: &str, lang: Lang) -> Result<String, String> {
    let code = normalize_redeem_code(raw);
    if code.chars().count() < 4 || code.chars().count() > 24 {
        return Err(t(lang, "err.code_len").to_string());
    }
    if !code
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(t(lang, "err.code_chars").to_string());
    }
    Ok(code)
}

/// Petunjuk log yang aman: 4 karakter awal + panjang (bukan kode utuh).
pub fn code_log_hint(raw: &str) -> (String, usize) {
    let code = normalize_redeem_code(raw);
    let len = code.chars().count();
    let prefix: String = code.chars().take(4).collect();
    (prefix, len)
}

/// v36: pindahkan entri kode redeem berkunci plaintext ke kunci hash
/// SHA-256. Entri yang kuncinya sudah 64 hex (hash) dibiarkan; entri lama
/// mendapat `code` = hash + `code_hint` dari kode aslinya.
fn migrate_redeem_codes(data: &mut SocialData) {
    let legacy: Vec<String> = data
        .codes
        .keys()
        .filter(|k| !(k.len() == 64 && k.chars().all(|c| c.is_ascii_hexdigit())))
        .cloned()
        .collect();
    for old_key in legacy {
        if let Some(mut rec) = data.codes.remove(&old_key) {
            let (prefix, len) = code_log_hint(&old_key);
            rec.code_hint = format!("{prefix}…({len})");
            let hash = redeem_code_hash(&normalize_redeem_code(&old_key));
            rec.code = hash.clone();
            data.codes.insert(hash, rec);
        }
    }
    // `redeemed_codes` per user juga berisi kode plaintext lama → ganti hash.
    for user in data.users.values_mut() {
        let mut hashed: Vec<String> = Vec::with_capacity(user.redeemed_codes.len());
        for c in user.redeemed_codes.drain(..) {
            let norm = normalize_redeem_code(&c);
            if norm.len() == 64 && norm.chars().all(|c| c.is_ascii_hexdigit()) {
                hashed.push(norm);
            } else {
                hashed.push(redeem_code_hash(&norm));
            }
        }
        user.redeemed_codes = hashed;
    }
}

impl SocialStore {
    #[allow(dead_code)]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            data: SocialData::default(),
        }
    }

    pub fn load(path: PathBuf) -> Self {
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<SocialData>(&text) {
                Ok(mut data) => {
                    // v36: migrasi kode redeem lama (kunci = plaintext) ke
                    // kunci = hash SHA-256. Kode lama yang belum dipakai
                    // tetap bisa ditukar (verifikasi sekali, lalu hash).
                    migrate_redeem_codes(&mut data);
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
                        data: SocialData::default(),
                    };
                    let _ = store.save();
                    store
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let store = Self {
                    path: Some(path),
                    data: SocialData::default(),
                };
                let _ = store.save();
                store
            }
            Err(e) => {
                // v70 audit: error baca selain NotFound = readonly, jangan
                // menimpa file asli dengan data kosong.
                tracing::error!(error = %e, "gagal membaca social.json — mode readonly");
                Self {
                    path: None,
                    data: SocialData::default(),
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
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
        if let Err(e) = self.save() {
            tracing::error!(error = %e, "GAGAL menyimpan social.json");
        }
        if crate::db::enabled() {
            if let Ok(snap) = serde_json::to_value(&self.data) {
                crate::db::enqueue(crate::db::StoreKind::Social, snap);
            }
        }
    }

    /// Snapshot JSON untuk impor awal dual-write (v75).
    pub fn snapshot_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.data).unwrap_or(serde_json::Value::Null)
    }

    pub fn touch_user(
        &mut self,
        uid: u64,
        username: Option<&str>,
        first_name: Option<&str>,
        now: u64,
    ) {
        let entry = self.data.users.entry(uid).or_insert_with(|| UserRecord {
            id: uid,
            first_seen: now,
            ..Default::default()
        });
        // first_seen tercatat sekali (saat pertama dikenal); last_seen selalu baru.
        entry.last_seen = now;
        if let Some(name) = username {
            let clean = name.trim_start_matches('@').trim();
            if !clean.is_empty() {
                entry.username = Some(clean.to_string());
            }
        }
        if let Some(name) = first_name {
            let clean = name.trim();
            if !clean.is_empty() {
                entry.first_name = Some(clean.to_string());
            }
        }
        // TIDAK persist di sini: touch dipanggil tiap pesan; simpan hanya saat
        // mutasi bermakna (redeem/transfer/request/dll) agar tidak menulis file
        // di setiap pesan masuk. Data tetap tersimpan saat proses mati normal
        // lewat persist() di mutasi lain; last_seen boleh tertinggal sedikit.
    }

    #[allow(dead_code)]
    pub fn user(&self, uid: u64) -> Option<&UserRecord> {
        self.data.users.get(&uid)
    }

    pub fn is_blacklisted(&self, uid: u64) -> bool {
        self.data.users.get(&uid).is_some_and(|u| u.blacklisted)
    }

    pub fn is_member(&self, uid: u64) -> bool {
        self.data.users.get(&uid).is_some_and(|u| u.is_member)
    }

    /// Bahasa antarmuka user (default Indonesia bila belum diatur).
    pub fn get_lang(&self, uid: u64) -> Lang {
        self.data
            .users
            .get(&uid)
            .map_or(Lang::Id, |u| Lang::from_code(&u.lang))
    }

    /// Apakah user sudah pernah memilih bahasa (v31).
    pub fn has_lang(&self, uid: u64) -> bool {
        self.data.users.get(&uid).is_some_and(|u| u.lang_set)
    }

    /// Simpan preferensi bahasa user (persist ke social.json).
    pub fn set_lang(&mut self, uid: u64, lang: Lang, now: u64) {
        let entry = self.data.users.entry(uid).or_insert_with(|| UserRecord {
            id: uid,
            first_seen: now,
            ..Default::default()
        });
        entry.lang = lang.code().to_string();
        entry.lang_set = true;
        entry.last_seen = now;
        self.persist();
    }

    /// Apakah user sudah menyelesaikan/melewati onboarding (v32).
    pub fn is_onboarded(&self, uid: u64) -> bool {
        self.data.users.get(&uid).is_some_and(|u| u.onboarded)
    }

    /// Tandai onboarding selesai/dilewati (persist ke social.json).
    pub fn set_onboarded(&mut self, uid: u64, now: u64) {
        let entry = self.data.users.entry(uid).or_insert_with(|| UserRecord {
            id: uid,
            first_seen: now,
            ..Default::default()
        });
        entry.onboarded = true;
        entry.last_seen = now;
        self.persist();
    }

    /// Mode hemat kuota (v36, /hemat): true = /info & /dl otomatis 360p.
    pub fn is_hemat(&self, uid: u64) -> bool {
        self.data.users.get(&uid).is_some_and(|u| u.hemat)
    }

    /// Ubah mode hemat; kembalikan status baru (persist ke social.json).
    pub fn set_hemat(&mut self, uid: u64, on: bool, now: u64) -> bool {
        let entry = self.data.users.entry(uid).or_insert_with(|| UserRecord {
            id: uid,
            first_seen: now,
            ..Default::default()
        });
        entry.hemat = on;
        entry.last_seen = now;
        self.persist();
        on
    }

    /// Simpan penilaian (v36, /rate). Penilaian lama user yang sama
    /// diganti (satu suara per user); catatan dipotong 200 karakter.
    /// Daftar dibatasi 5.000 entri terbaru.
    pub fn add_rating(&mut self, uid: u64, stars: u8, note: &str, now: u64) {
        let stars = stars.clamp(1, 5);
        let note: String = note.chars().take(200).collect();
        if let Some(r) = self.data.ratings.iter_mut().find(|r| r.uid == uid) {
            r.stars = stars;
            r.note = note;
            r.ts = now;
        } else {
            self.data.ratings.push(Rating {
                uid,
                stars,
                note,
                ts: now,
            });
        }
        if self.data.ratings.len() > 5000 {
            let excess = self.data.ratings.len() - 5000;
            self.data.ratings.drain(..excess);
        }
        self.persist();
    }

    /// Agregat penilaian (v36, /ratingstats owner): (jumlah penilai, rata-rata).
    pub fn rating_stats(&self) -> (usize, f64) {
        let n = self.data.ratings.len();
        if n == 0 {
            return (0, 0.0);
        }
        let sum: u32 = self.data.ratings.iter().map(|r| u32::from(r.stars)).sum();
        (n, f64::from(sum) / n as f64)
    }

    /// Boleh mengajukan cabut blokir (v36, /ajukan)? Maks 1/hari WIB.
    pub fn can_appeal(&self, uid: u64, now: u64) -> bool {
        match self.data.users.get(&uid) {
            Some(u) if u.last_appeal_at > 0 => wib_day(u.last_appeal_at) != wib_day(now),
            _ => true,
        }
    }

    /// Catat pengajuan cabut blokir (persist ke social.json).
    pub fn record_appeal(&mut self, uid: u64, now: u64) {
        let entry = self.data.users.entry(uid).or_insert_with(|| UserRecord {
            id: uid,
            first_seen: now,
            ..Default::default()
        });
        entry.last_appeal_at = now;
        entry.last_seen = now;
        self.persist();
    }

    pub fn set_member(&mut self, uid: u64, now: u64) {
        let entry = self.data.users.entry(uid).or_insert_with(|| UserRecord {
            id: uid,
            first_seen: now,
            ..Default::default()
        });
        entry.is_member = true;
        entry.last_seen = now;
        self.persist();
    }

    pub fn record_completed_job(&mut self, uid: u64, now: u64) {
        let entry = self.data.users.entry(uid).or_insert_with(|| UserRecord {
            id: uid,
            first_seen: now,
            ..Default::default()
        });
        entry.completed_jobs = entry.completed_jobs.saturating_add(1);
        entry.last_seen = now;
        self.persist();
    }

    pub fn gift_balances(&self, uid: u64) -> (u32, u32) {
        self.data
            .users
            .get(&uid)
            .map_or((0, 0), |u| (u.gift_friend, u.gift_owner))
    }

    pub fn total_gift(&self, uid: u64) -> u32 {
        let (f, o) = self.gift_balances(uid);
        f.saturating_add(o)
    }

    /// Ambil 1 kuota hadiah dari saldo TERKECIL yang > 0 (seri: Friend dulu).
    pub fn consume_one_gift(&mut self, uid: u64) -> Option<GiftSource> {
        let src = self.consume_one_gift_inner(uid)?;
        self.persist();
        Some(src)
    }

    /// Kembalikan 1 kuota hadiah ke bucket asalnya (refund bila tugas batal
    /// setelah kuota terpakai, mis. kena cooldown).
    pub fn refund_gift(&mut self, uid: u64, src: GiftSource, now: u64) {
        if let Some(u) = self.data.users.get_mut(&uid) {
            match src {
                GiftSource::Friend => {
                    u.gift_friend = u.gift_friend.saturating_add(1);
                }
                GiftSource::Owner => {
                    u.gift_owner = u.gift_owner.saturating_add(1);
                }
            }
            u.last_seen = now;
        }
        self.persist();
    }

    /// Versi tanpa simpan (untuk loop transfer — simpan sekali di akhir).
    fn consume_one_gift_inner(&mut self, uid: u64) -> Option<GiftSource> {
        let u = self.data.users.get_mut(&uid)?;
        let (f, o) = (u.gift_friend, u.gift_owner);
        if f == 0 && o == 0 {
            return None;
        }
        if f > 0 && (o == 0 || f <= o) {
            u.gift_friend -= 1;
            Some(GiftSource::Friend)
        } else {
            u.gift_owner -= 1;
            Some(GiftSource::Owner)
        }
    }

    /// Cari user dari "@nama", "nama", atau ID numerik (case-insensitive).
    pub fn find_user(&self, query: &str) -> Option<&UserRecord> {
        let q = query.trim().trim_start_matches('@').trim();
        if q.is_empty() {
            return None;
        }
        if let Ok(id) = q.parse::<u64>() {
            return self.data.users.get(&id);
        }
        let lower = q.to_lowercase();
        self.data.users.values().find(|u| {
            u.username
                .as_deref()
                .is_some_and(|n| n.to_lowercase() == lower)
        })
    }

    /// Label ramah untuk ditampilkan: "Nama (@username)" / "@username" / "ID 123".
    pub fn format_user_label(&self, uid: u64) -> String {
        match self.data.users.get(&uid) {
            Some(u) => match (&u.first_name, &u.username) {
                (Some(name), Some(username)) => format!("{name} (@{username})"),
                (None, Some(username)) => format!("@{username}"),
                (Some(name), None) => name.clone(),
                (None, None) => format!("ID {uid}"),
            },
            None => format!("ID {uid}"),
        }
    }

    /// Pindah saldo hadiah antar user. Ambil dari saldo terkecil dulu (boleh
    /// gabung kedua saldo). Penerima masuk ke `gift_friend`. Kembalikan
    /// (sisa total pengirim, total hadiah penerima).
    pub fn transfer_gift_from_user(
        &mut self,
        from_uid: u64,
        to_uid: u64,
        amount: u32,
        now: u64,
        lang: Lang,
    ) -> Result<(u32, u32), String> {
        if from_uid == to_uid {
            return Err(t(lang, "err.self_transfer").to_string());
        }
        if amount == 0 || amount > MAX_TRANSFER_AMOUNT {
            return Err(tf(
                lang,
                "err.amount_range",
                &[&MAX_TRANSFER_AMOUNT.to_string()],
            ));
        }
        let have = self.total_gift(from_uid);
        if have < amount {
            return Err(tf(
                lang,
                "err.gift_insufficient",
                &[&have.to_string(), &amount.to_string()],
            ));
        }
        if !self.data.users.contains_key(&to_uid) {
            return Err(t(lang, "err.recipient_not_user").to_string());
        }
        let mut left = amount;
        while left > 0 {
            match self.consume_one_gift_inner(from_uid) {
                Some(_) => left -= 1,
                None => break,
            }
        }
        let recv = self.data.users.get_mut(&to_uid).expect("penerima ada");
        recv.gift_friend = recv.gift_friend.saturating_add(amount);
        recv.last_seen = now;
        let sender_rem = self.total_gift(from_uid);
        let recv_total = self.total_gift(to_uid);
        self.persist();
        Ok((sender_rem, recv_total))
    }

    /// Owner memberi kuota (kantong tak terbatas) → `gift_owner` penerima.
    /// Kembalikan saldo `gift_owner` baru penerima.
    pub fn grant_from_owner(
        &mut self,
        to_uid: u64,
        amount: u32,
        now: u64,
        lang: Lang,
    ) -> Result<u32, String> {
        if amount == 0 || amount > MAX_REDEEM_CODE_AMOUNT {
            return Err(tf(
                lang,
                "err.amount_range",
                &[&MAX_REDEEM_CODE_AMOUNT.to_string()],
            ));
        }
        let entry = self.data.users.entry(to_uid).or_insert_with(|| UserRecord {
            id: to_uid,
            first_seen: now,
            ..Default::default()
        });
        entry.gift_owner = entry.gift_owner.saturating_add(amount);
        entry.last_seen = now;
        let total = entry.gift_owner;
        self.persist();
        Ok(total)
    }

    /// Kode acak `FT-XXXX-XXXX` yang belum dipakai (cek ke store).
    pub fn generate_unique_code(&self, now: u64) -> String {
        // RNG kriptografis dari OS (bukan DefaultHasher yang bisa ditebak).
        for _ in 0..100 {
            let mut x = u64::from_le_bytes(crypto_random_bytes());
            let mut code = String::with_capacity(12);
            code.push_str("FT-");
            for i in 0..8 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                code.push(CODE_ALPHABET[(x % CODE_ALPHABET.len() as u64) as usize] as char);
                if i == 3 {
                    code.push('-');
                }
            }
            if !self.data.codes.contains_key(&redeem_code_hash(&code)) {
                return code;
            }
        }
        // Praktis tidak mungkin: fallback deterministik dari waktu.
        format!("FT-{:08X}", now % 0xFFFF_FFFF)
    }

    /// Buat kode redeem baru. Yang DISIMPAN hanya hash SHA-256 (kunci map
    /// dan `rec.code`); kode plaintext dikembalikan sekali lewat tuple ke-2
    /// supaya owner bisa membagikannya — jangan simpan di tempat lain.
    #[allow(clippy::too_many_arguments)] // 7 param data + lang (wajib i18n)
    pub fn create_redeem_code(
        &mut self,
        raw_code: &str,
        amount: u32,
        expires_at: Option<u64>,
        max_recipients: Option<u32>,
        created_by: u64,
        now: u64,
        lang: Lang,
    ) -> Result<(RedeemCode, String), String> {
        if amount == 0 || amount > MAX_REDEEM_CODE_AMOUNT {
            return Err(tf(
                lang,
                "err.amount_range",
                &[&MAX_REDEEM_CODE_AMOUNT.to_string()],
            ));
        }
        let code = validate_custom_redeem_code(raw_code, lang)?;
        let hash = redeem_code_hash(&code);
        if self.data.codes.contains_key(&hash) {
            return Err(t(lang, "err.code_exists").to_string());
        }
        let (prefix, len) = code_log_hint(&code);
        let rec = RedeemCode {
            code: hash.clone(),
            code_hint: format!("{prefix}…({len})"),
            amount,
            expires_at,
            max_recipients,
            redeemed_by: Vec::new(),
            redeem_events: Vec::new(),
            created_by,
            created_at: now,
            revoked: false,
        };
        self.data.codes.insert(hash, rec.clone());
        self.persist();
        Ok((rec, code))
    }

    /// Cabut kode redeem. `code` boleh hash penuh atau 16 hex awal hash
    /// (token pendek di tombol callback, maks 64 byte) — dicocokkan prefix.
    pub fn revoke_redeem_code(&mut self, code: &str) -> bool {
        let norm = normalize_redeem_code(code);
        // 1. Key plaintext lama (pra-migrasi hash): kuncinya memang
        //    kode ternormalisasi (UPPERCASE).
        if let Some(rec) = self.data.codes.get_mut(&norm) {
            rec.revoked = true;
            self.persist();
            return true;
        }
        // 2. Hash penuh / prefix hex: key hash SHA-256 disimpan dalam
        //    lowercase — JANGAN bandingkan dengan `norm` yang sudah
        //    di-UPPERCASE oleh normalize_redeem_code (bug v36: prefix
        //    hash tidak pernah cocok sehingga revoke selalu gagal).
        let lower = norm.to_ascii_lowercase();
        if let Some(rec) = self.data.codes.get_mut(&lower) {
            rec.revoked = true;
            self.persist();
            return true;
        }
        if lower.len() >= 8 && lower.chars().all(|c| c.is_ascii_hexdigit()) {
            let matches: Vec<String> = self
                .data
                .codes
                .keys()
                .filter(|k| k.starts_with(&lower))
                .cloned()
                .collect();
            if matches.len() == 1 {
                if let Some(rec) = self.data.codes.get_mut(&matches[0]) {
                    rec.revoked = true;
                    self.persist();
                    return true;
                }
            }
        }
        false
    }

    /// Kode aktif (tidak dicabut, belum kedaluwarsa), terbaru dulu.
    pub fn list_active_codes(&self, now: u64, limit: usize) -> Vec<&RedeemCode> {
        let mut list: Vec<&RedeemCode> = self
            .data
            .codes
            .values()
            .filter(|c| !c.revoked && c.expires_at.is_none_or(|e| e > now))
            .collect();
        list.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        list.truncate(limit);
        list
    }

    /// Catat satu percobaan redeem GAGAL (kode tidak ditemukan/dicabut):
    /// tambah penghitung harian + daftar 24 jam; >=10 gagal/24 jam →
    /// blacklist otomatis + alert.
    fn record_invalid_redeem(&mut self, uid: u64, now: u64, message: &str) -> RedeemOutcome {
        let today = wib_day(now);
        let mut alert = None;
        if let Some(user) = self.data.users.get_mut(&uid) {
            if user.failed_redeem_today.day != today {
                user.failed_redeem_today.day = today;
                user.failed_redeem_today.count = 0;
            }
            user.failed_redeem_today.count = user.failed_redeem_today.count.saturating_add(1);
            user.failed_redeem_24h
                .retain(|t| now.saturating_sub(*t) < SECS_PER_DAY);
            user.failed_redeem_24h.push(now);
            if user.failed_redeem_24h.len() >= AUTO_BLACKLIST_FAIL_24H && !user.blacklisted {
                user.blacklisted = true;
                user.blacklist_reason =
                    Some("Terlalu banyak percobaan redeem gagal (anti-spam otomatis).".to_string());
                alert = Some(AutoBlacklistAlert {
                    blacklisted_ids: vec![uid],
                    reason: "≥10 percobaan redeem gagal dalam 24 jam.".to_string(),
                });
            }
        }
        self.persist();
        RedeemOutcome::Failed {
            message: message.to_string(),
            alert,
        }
    }

    pub fn redeem_code(
        &mut self,
        uid: u64,
        raw_code: &str,
        is_admin: bool,
        now: u64,
        lang: Lang,
    ) -> RedeemOutcome {
        let code = normalize_redeem_code(raw_code);
        // Pastikan user tercatat (baru dikenal = fresh untuk gate anti-alt).
        let entry = self.data.users.entry(uid).or_insert_with(|| UserRecord {
            id: uid,
            first_seen: now,
            ..Default::default()
        });
        entry.last_seen = now;
        if entry.blacklisted {
            return RedeemOutcome::Failed {
                message: t(lang, "err.redeem_blocked").to_string(),
                alert: None,
            };
        }
        // Batas percobaan gagal harian (dicek sebelum lookup agar tidak bocor).
        let today = wib_day(now);
        if entry.failed_redeem_today.day == today
            && entry.failed_redeem_today.count >= MAX_REDEEM_FAIL_PER_DAY
        {
            return RedeemOutcome::Failed {
                message: t(lang, "err.redeem_fail_limit").to_string(),
                alert: None,
            };
        }
        let snapshot = (entry.first_seen, entry.completed_jobs);

        // v36: lookup pakai hash SHA-256. Bila tidak ketemu, coba kunci
        // plaintext lama (migrasi sekali jalan): cocok → pindah ke hash.
        let hash = redeem_code_hash(&code);
        let rec_opt = if let Some(rec) = self.data.codes.get(&hash).cloned() {
            Some(rec)
        } else if let Some(mut rec) = self.data.codes.remove(&code) {
            let (prefix, len) = code_log_hint(&code);
            rec.code_hint = format!("{prefix}…({len})");
            rec.code = hash.clone();
            self.data.codes.insert(hash.clone(), rec.clone());
            Some(rec)
        } else {
            None
        };
        let Some(rec) = rec_opt else {
            return self.record_invalid_redeem(uid, now, t(lang, "err.redeem_invalid"));
        };
        if rec.revoked {
            return self.record_invalid_redeem(uid, now, t(lang, "err.redeem_invalid"));
        }
        if let Some(exp) = rec.expires_at {
            if exp <= now {
                return RedeemOutcome::Failed {
                    message: t(lang, "err.redeem_expired").to_string(),
                    alert: None,
                };
            }
        }
        if rec.redeemed_by.contains(&uid) {
            return RedeemOutcome::Failed {
                message: t(lang, "err.redeem_used").to_string(),
                alert: None,
            };
        }
        if let Some(max) = rec.max_recipients {
            if rec.redeemed_by.len() as u32 >= max {
                return RedeemOutcome::Failed {
                    message: t(lang, "err.redeem_recipients_full").to_string(),
                    alert: None,
                };
            }
        }
        // Gate anti-alt: akun < 24 jam DAN belum pernah menyelesaikan job.
        let (first_seen, completed_jobs) = snapshot;
        if !is_admin
            && now.saturating_sub(first_seen) < ANTI_ALT_MIN_AGE_SECS
            && completed_jobs == 0
        {
            return RedeemOutcome::Failed {
                message: t(lang, "err.redeem_new_account").to_string(),
                alert: None,
            };
        }
        // Batas redeem sukses/hari.
        let user = self.data.users.get_mut(&uid).expect("user tercatat");
        if user.success_redeem_today.day != today {
            user.success_redeem_today.day = today;
            user.success_redeem_today.count = 0;
        }
        if user.success_redeem_today.count >= MAX_REDEEM_SUCCESS_PER_DAY {
            return RedeemOutcome::Failed {
                message: t(lang, "err.redeem_daily_limit").to_string(),
                alert: None,
            };
        }

        // Grant: tambah gift_owner + catat (yang dicatat = hash, bukan kode).
        let amount = rec.amount;
        let user = self.data.users.get_mut(&uid).expect("user tercatat");
        user.gift_owner = user.gift_owner.saturating_add(amount);
        user.redeemed_codes.push(hash.clone());
        user.success_redeem_today.count = user.success_redeem_today.count.saturating_add(1);
        let new_gift_owner = user.gift_owner;
        let stored = self.data.codes.get_mut(&hash).expect("kode ada");
        stored.redeemed_by.push(uid);
        stored.redeem_events.push((uid, now));

        // Deteksi burst: >=3 akun baru (<24 jam) redeem kode YANG SAMA dalam 1 jam.
        let mut alert = None;
        let recent: Vec<u64> = stored
            .redeem_events
            .iter()
            .filter(|(_, t)| now.saturating_sub(*t) < ANTI_ALT_BURST_WINDOW_SECS)
            .map(|(u, _)| *u)
            .collect();
        let mut fresh: Vec<u64> = Vec::new();
        for cand in recent {
            if let Some(u) = self.data.users.get(&cand) {
                if now.saturating_sub(u.first_seen) < ANTI_ALT_MIN_AGE_SECS
                    && !fresh.contains(&cand)
                {
                    fresh.push(cand);
                }
            }
        }
        if fresh.len() >= ANTI_ALT_BURST_MIN_ACCOUNTS {
            for target in &fresh {
                if let Some(u) = self.data.users.get_mut(target) {
                    u.blacklisted = true;
                    u.blacklist_reason =
                        Some("Pola redeem serentak akun baru (anti-alt otomatis).".to_string());
                }
            }
            alert = Some(AutoBlacklistAlert {
                blacklisted_ids: fresh,
                reason: "≥3 akun baru redeem kode yang sama dalam 1 jam.".to_string(),
            });
        }
        self.persist();
        RedeemOutcome::Success {
            code,
            amount,
            new_gift_owner,
            alert,
        }
    }

    pub fn create_quota_request(
        &mut self,
        from_uid: u64,
        to: RequestTarget,
        reason: &str,
        now: u64,
        lang: Lang,
    ) -> Result<QuotaRequest, String> {
        if let RequestTarget::Friend(fid) = to {
            if fid == from_uid {
                return Err(t(lang, "err.request_self").to_string());
            }
            if !self.data.users.contains_key(&fid) {
                return Err(t(lang, "err.request_friend_not_user").to_string());
            }
        }
        let clean = sanitize_plain_text(reason, MAX_REQUEST_REASON_CHARS, true);
        if clean.is_empty() {
            return Err(t(lang, "err.request_reason_empty").to_string());
        }
        let entry = self
            .data
            .users
            .entry(from_uid)
            .or_insert_with(|| UserRecord {
                id: from_uid,
                first_seen: now,
                ..Default::default()
            });
        entry.last_seen = now;
        if entry.last_request_at != 0
            && now.saturating_sub(entry.last_request_at) < REQUEST_COOLDOWN_SECS
        {
            return Err(t(lang, "err.request_cooldown").to_string());
        }
        let today = wib_day(now);
        if entry.requests_today.day != today {
            entry.requests_today.day = today;
            entry.requests_today.count = 0;
        }
        if entry.requests_today.count >= MAX_REQUESTS_PER_DAY {
            return Err(t(lang, "err.request_daily_limit").to_string());
        }
        entry.requests_today.count = entry.requests_today.count.saturating_add(1);
        entry.last_request_at = now;
        let req = QuotaRequest {
            id: self.data.next_request_id,
            from_id: from_uid,
            to,
            reason: clean,
            status: RequestStatus::Pending,
            created_at: now,
            resolved_by: None,
            granted_amount: None,
        };
        self.data.next_request_id = self.data.next_request_id.saturating_add(1);
        self.data.requests.push(req.clone());
        self.persist();
        Ok(req)
    }

    /// Otorisasi: target Owner → hanya admin; target Friend(fid) → hanya fid.
    fn request_actor_allowed(req: &QuotaRequest, actor_uid: u64, actor_is_admin: bool) -> bool {
        match req.to {
            RequestTarget::Owner => actor_is_admin,
            RequestTarget::Friend(fid) => actor_uid == fid,
        }
    }

    pub fn approve_quota_request(
        &mut self,
        req_id: u64,
        actor_uid: u64,
        actor_is_admin: bool,
        amount: u32,
        now: u64,
    ) -> Result<ResolvedRequest, ResolveRequestError> {
        let idx = self
            .data
            .requests
            .iter()
            .position(|r| r.id == req_id)
            .ok_or(ResolveRequestError::NotFound)?;
        let req = self.data.requests[idx].clone();
        if req.status != RequestStatus::Pending {
            return Err(ResolveRequestError::AlreadyResolved);
        }
        if !Self::request_actor_allowed(&req, actor_uid, actor_is_admin) {
            return Err(ResolveRequestError::Unauthorized);
        }
        if amount == 0 || amount > MAX_TRANSFER_AMOUNT {
            return Err(ResolveRequestError::InvalidAmount);
        }
        match req.to {
            RequestTarget::Owner => {
                // Owner memberi dari kantong tak terbatas → gift_owner penerima.
                let entry = self
                    .data
                    .users
                    .entry(req.from_id)
                    .or_insert_with(|| UserRecord {
                        id: req.from_id,
                        first_seen: now,
                        ..Default::default()
                    });
                entry.gift_owner = entry.gift_owner.saturating_add(amount);
                entry.last_seen = now;
                let (nf, no) = (entry.gift_friend, entry.gift_owner);
                let stored = &mut self.data.requests[idx];
                stored.status = RequestStatus::Approved;
                stored.resolved_by = Some(actor_uid);
                stored.granted_amount = Some(amount);
                let out = ResolvedRequest {
                    request: stored.clone(),
                    recipient_new_gift_friend: nf,
                    recipient_new_gift_owner: no,
                };
                self.persist();
                Ok(out)
            }
            RequestTarget::Friend(_) => {
                let have = self.total_gift(actor_uid);
                if have < amount {
                    return Err(ResolveRequestError::InsufficientBalance { have, need: amount });
                }
                // Debit penekan (terkecil dulu), kredit gift_friend peminta.
                let mut left = amount;
                while left > 0 {
                    match self.consume_one_gift_inner(actor_uid) {
                        Some(_) => left -= 1,
                        None => break,
                    }
                }
                let entry = self
                    .data
                    .users
                    .entry(req.from_id)
                    .or_insert_with(|| UserRecord {
                        id: req.from_id,
                        first_seen: now,
                        ..Default::default()
                    });
                entry.gift_friend = entry.gift_friend.saturating_add(amount);
                entry.last_seen = now;
                let (nf, no) = (entry.gift_friend, entry.gift_owner);
                let stored = &mut self.data.requests[idx];
                stored.status = RequestStatus::Approved;
                stored.resolved_by = Some(actor_uid);
                stored.granted_amount = Some(amount);
                let out = ResolvedRequest {
                    request: stored.clone(),
                    recipient_new_gift_friend: nf,
                    recipient_new_gift_owner: no,
                };
                self.persist();
                Ok(out)
            }
        }
    }

    pub fn deny_quota_request(
        &mut self,
        req_id: u64,
        actor_uid: u64,
        actor_is_admin: bool,
    ) -> Result<QuotaRequest, ResolveRequestError> {
        let idx = self
            .data
            .requests
            .iter()
            .position(|r| r.id == req_id)
            .ok_or(ResolveRequestError::NotFound)?;
        let req = self.data.requests[idx].clone();
        if req.status != RequestStatus::Pending {
            return Err(ResolveRequestError::AlreadyResolved);
        }
        if !Self::request_actor_allowed(&req, actor_uid, actor_is_admin) {
            return Err(ResolveRequestError::Unauthorized);
        }
        let stored = &mut self.data.requests[idx];
        stored.status = RequestStatus::Denied;
        stored.resolved_by = Some(actor_uid);
        let out = stored.clone();
        self.persist();
        Ok(out)
    }

    pub fn create_bug_report(
        &mut self,
        reporter_uid: u64,
        feature: &str,
        result: &str,
        now: u64,
        lang: Lang,
    ) -> Result<BugReport, String> {
        let clean_feature = sanitize_plain_text(feature, MAX_BUG_FEATURE_CHARS, true);
        if clean_feature.is_empty() {
            return Err(t(lang, "err.report_feature_empty").to_string());
        }
        let clean_result = sanitize_plain_text(result, MAX_BUG_RESULT_CHARS, false);
        if clean_result.is_empty() {
            return Err(t(lang, "err.report_result_empty").to_string());
        }
        let entry = self
            .data
            .users
            .entry(reporter_uid)
            .or_insert_with(|| UserRecord {
                id: reporter_uid,
                first_seen: now,
                ..Default::default()
            });
        entry.last_seen = now;
        if entry.last_report_at != 0
            && now.saturating_sub(entry.last_report_at) < REPORT_COOLDOWN_SECS
        {
            return Err(t(lang, "err.report_cooldown").to_string());
        }
        let today = wib_day(now);
        if entry.reports_today.day != today {
            entry.reports_today.day = today;
            entry.reports_today.count = 0;
        }
        if entry.reports_today.count >= MAX_REPORTS_PER_DAY {
            return Err(t(lang, "err.report_daily_limit").to_string());
        }
        entry.reports_today.count = entry.reports_today.count.saturating_add(1);
        entry.last_report_at = now;
        let rep = BugReport {
            id: self.data.next_report_id,
            reporter_id: reporter_uid,
            feature: clean_feature,
            result: clean_result,
            created_at: now,
            status: ReportStatus::Baru,
        };
        self.data.next_report_id = self.data.next_report_id.saturating_add(1);
        self.data.reports.push(rep.clone());
        self.persist();
        Ok(rep)
    }

    /// Laporan terbaru dulu.
    pub fn list_bug_reports(&self, limit: usize) -> Vec<&BugReport> {
        let mut list: Vec<&BugReport> = self.data.reports.iter().collect();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        list.truncate(limit);
        list
    }

    pub fn update_bug_report_status(
        &mut self,
        report_id: u64,
        status: ReportStatus,
    ) -> Option<BugReport> {
        let found = self.data.reports.iter_mut().find(|r| r.id == report_id)?;
        found.status = status;
        let out = found.clone();
        self.persist();
        Some(out)
    }

    pub fn set_blacklisted(
        &mut self,
        target_uid: u64,
        blacklisted: bool,
        reason: Option<String>,
        target_is_admin: bool,
        now: u64,
        lang: Lang,
    ) -> Result<(), String> {
        if target_is_admin {
            return Err(t(lang, "err.admin_blacklist").to_string());
        }
        let Some(u) = self.data.users.get_mut(&target_uid) else {
            return Err(t(lang, "err.user_not_registered").to_string());
        };
        u.blacklisted = blacklisted;
        u.blacklist_reason = if blacklisted {
            reason.filter(|r| !r.trim().is_empty())
        } else {
            None
        };
        u.last_seen = now;
        self.persist();
        Ok(())
    }

    pub fn list_blacklisted(&self, limit: usize) -> Vec<&UserRecord> {
        let mut list: Vec<&UserRecord> =
            self.data.users.values().filter(|u| u.blacklisted).collect();
        list.sort_by_key(|u| u.id);
        list.truncate(limit);
        list
    }

    pub fn summary_counts(&self) -> (usize, usize, usize) {
        let total_users = self.data.users.len();
        let new_reports = self
            .data
            .reports
            .iter()
            .filter(|r| r.status == ReportStatus::Baru)
            .count();
        let blacklisted = self.data.users.values().filter(|u| u.blacklisted).count();
        (total_users, new_reports, blacklisted)
    }

    /// Jumlah user terdaftar (untuk log startup).
    pub fn user_count(&self) -> usize {
        self.data.users.len()
    }

    /// Jumlah permintaan kuota yang melibatkan user (peminta/penerima).
    pub fn user_request_count(&self, uid: u64) -> usize {
        self.data
            .requests
            .iter()
            .filter(|r| r.from_id == uid || matches!(r.to, RequestTarget::Friend(t) if t == uid))
            .count()
    }

    /// Jumlah laporan bug dari user.
    pub fn user_report_count(&self, uid: u64) -> usize {
        self.data
            .reports
            .iter()
            .filter(|r| r.reporter_id == uid)
            .count()
    }

    /// Hapus seluruh data lokal milik user (v31 no. 51 /deletedata).
    /// Menolak bila user di-blacklist (blacklist harus bertahan) atau
    /// tidak ada datanya. Menghapus juga permintaan kuota yang melibatkan
    /// user (sebagai peminta maupun penerima) dan laporan bug darinya.
    /// Kode redeem (aset owner) tidak ikut dihapus.
    pub fn delete_user(&mut self, uid: u64) -> bool {
        if self.is_blacklisted(uid) {
            return false;
        }
        if self.data.users.remove(&uid).is_none() {
            return false;
        }
        self.data
            .requests
            .retain(|r| r.from_id != uid && !matches!(r.to, RequestTarget::Friend(t) if t == uid));
        self.data.reports.retain(|r| r.reporter_id != uid);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omniget_social_test_{}_{}_{}",
            name,
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("social.json")
    }

    #[test]
    fn store_load_save_atomic_and_corrupt_recovery() {
        let path = temp_store_path("atomic");
        let dir = path.parent().unwrap().to_path_buf();

        // File hilang → mulai baru
        let mut store = SocialStore::load(path.clone());
        store.touch_user(101, Some("alice"), Some("Alice"), 1_700_000_000);
        store.set_member(101, 1_700_000_010);
        store
            .grant_from_owner(101, 7, 1_700_000_020, Lang::Id)
            .unwrap();
        assert!(path.exists());

        // Muat ulang → data persisten
        let loaded = SocialStore::load(path.clone());
        assert!(loaded.is_member(101));
        assert_eq!(loaded.gift_balances(101), (0, 7));

        // File rusak → dipindah ke *.corrupt-<ts>, mulai baru tanpa crash
        std::fs::write(&path, "{rusak bukan json").unwrap();
        let recovered = SocialStore::load(path.clone());
        assert_eq!(recovered.user(101), None);
        let has_corrupt_backup = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("social.json.corrupt-")
            });
        assert!(has_corrupt_backup, "file rusak harus dipindahkan ke backup");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_registry_touch_and_lookup_by_id_or_username() {
        let mut store = SocialStore::in_memory();
        store.touch_user(555, Some("Budi_Dev"), Some("Budi"), 1000);
        store.touch_user(555, Some("Budi_Baru"), Some("Budi"), 2000);

        let u = store.user(555).unwrap();
        assert_eq!(u.first_seen, 1000);
        assert_eq!(u.last_seen, 2000);
        assert_eq!(u.username.as_deref(), Some("Budi_Baru"));

        assert_eq!(store.find_user("@budi_baru").map(|u| u.id), Some(555));
        assert_eq!(store.find_user("BUDI_BARU").map(|u| u.id), Some(555));
        assert_eq!(store.find_user("555").map(|u| u.id), Some(555));
        assert!(store.find_user("@tidak_ada").is_none());
        assert!(store.find_user("99999").is_none());
    }

    #[test]
    fn lang_preference_defaults_to_unset_then_set() {
        let mut store = SocialStore::in_memory();
        // Pengguna baru (touch saja) belum memilih bahasa.
        store.touch_user(777, Some("baru"), None, 1000);
        assert_eq!(store.get_lang(777), Lang::Id);
        assert!(!store.has_lang(777));
        assert!(!store.has_lang(888));
        // Memilih bahasa menandai lang_set + tersimpan.
        store.set_lang(777, Lang::En, 1001);
        assert_eq!(store.get_lang(777), Lang::En);
        assert!(store.has_lang(777));
    }

    #[test]
    fn quota_waterfall_smallest_gift_first_and_tie_prefers_friend() {
        let mut store = SocialStore::in_memory();
        store.touch_user(10, Some("u10"), None, 1000);

        // Awal 0/0 → None
        assert_eq!(store.consume_one_gift(10), None);

        // Set gift_friend = 2, gift_owner = 3 → ambil gift_friend dulu (terkecil)
        store.data.users.get_mut(&10).unwrap().gift_friend = 2;
        store.data.users.get_mut(&10).unwrap().gift_owner = 3;
        assert_eq!(store.consume_one_gift(10), Some(GiftSource::Friend));
        assert_eq!(store.gift_balances(10), (1, 3));

        // Sekarang friend=1, owner=3 → masih friend
        assert_eq!(store.consume_one_gift(10), Some(GiftSource::Friend));
        assert_eq!(store.gift_balances(10), (0, 3));

        // Friend=0, owner=3 → ambil owner
        assert_eq!(store.consume_one_gift(10), Some(GiftSource::Owner));
        assert_eq!(store.gift_balances(10), (0, 2));

        // Jika sama (friend=2, owner=2) → friend dulu
        store.data.users.get_mut(&10).unwrap().gift_friend = 2;
        assert_eq!(store.consume_one_gift(10), Some(GiftSource::Friend));
        assert_eq!(store.gift_balances(10), (1, 2));

        // Jika owner lebih kecil (friend=4, owner=1) → owner dulu
        store.data.users.get_mut(&10).unwrap().gift_friend = 4;
        store.data.users.get_mut(&10).unwrap().gift_owner = 1;
        assert_eq!(store.consume_one_gift(10), Some(GiftSource::Owner));
        assert_eq!(store.gift_balances(10), (4, 0));
    }

    #[test]
    fn transfer_gift_between_users_and_owner_grant() {
        let mut store = SocialStore::in_memory();
        store.touch_user(1, Some("pengirim"), None, 1000);
        store.touch_user(2, Some("penerima"), None, 1000);
        store.grant_from_owner(1, 10, 1000, Lang::Id).unwrap();
        assert_eq!(store.gift_balances(1), (0, 10));

        // Kirim ke diri sendiri ditolak
        assert!(store
            .transfer_gift_from_user(1, 1, 2, 1010, Lang::Id)
            .is_err());
        // Jumlah 0 atau >500 ditolak
        assert!(store
            .transfer_gift_from_user(1, 2, 0, 1010, Lang::Id)
            .is_err());
        assert!(store
            .transfer_gift_from_user(1, 2, 501, 1010, Lang::Id)
            .is_err());
        // Saldo kurang ditolak
        assert!(store
            .transfer_gift_from_user(1, 2, 11, 1010, Lang::Id)
            .is_err());

        // Transfer sukses: saldo pengirim berkurang, penerima masuk gift_friend
        let (sender_rem, recv_total) = store
            .transfer_gift_from_user(1, 2, 4, 1020, Lang::Id)
            .unwrap();
        assert_eq!(sender_rem, 6);
        assert_eq!(recv_total, 4);
        assert_eq!(store.gift_balances(1), (0, 6));
        assert_eq!(store.gift_balances(2), (4, 0));
    }

    #[test]
    fn normalize_validate_and_generate_redeem_codes() {
        assert_eq!(normalize_redeem_code("  -ft-ab12-cd34-  "), "FT-AB12-CD34");
        assert_eq!(normalize_redeem_code(" ft ab 99 "), "FTAB99");
        assert!(validate_custom_redeem_code("BONUS-2026", Lang::Id).is_ok());
        assert!(validate_custom_redeem_code("ab", Lang::Id).is_err());
        assert!(validate_custom_redeem_code("BAD_CODE!", Lang::Id).is_err());
        assert!(validate_custom_redeem_code(&"A".repeat(25), Lang::Id).is_err());

        let store = SocialStore::in_memory();
        let code = store.generate_unique_code(1_700_000_000);
        assert!(code.starts_with("FT-"));
        assert_eq!(code.len(), 12);
        for bad in ['0', 'O', '1', 'I'] {
            assert!(
                !code.contains(bad),
                "kode acak tidak boleh memuat {bad}: {code}"
            );
        }
    }

    #[test]
    fn redeem_code_valid_expired_limit_duplicate_and_revoked() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        let t_old = t0 + ANTI_ALT_MIN_AGE_SECS + 10;

        store.touch_user(10, Some("u10"), None, t0);
        store.touch_user(20, Some("u20"), None, t0);

        store
            .create_redeem_code(
                "FT-TEST-2222",
                15,
                Some(t_old + 3600),
                Some(1),
                1,
                t0,
                Lang::Id,
            )
            .unwrap();

        // Sukses user 10
        match store.redeem_code(10, " ft-test-2222 ", false, t_old, Lang::Id) {
            RedeemOutcome::Success {
                amount,
                new_gift_owner,
                ..
            } => {
                assert_eq!(amount, 15);
                assert_eq!(new_gift_owner, 15);
            }
            other => panic!("harus sukses: {other:?}"),
        }

        // User 10 duplikat → gagal
        assert!(matches!(
            store.redeem_code(10, "FT-TEST-2222", false, t_old + 5, Lang::Id),
            RedeemOutcome::Failed { .. }
        ));

        // User 20 kena max_recipients = 1 → gagal
        assert!(matches!(
            store.redeem_code(20, "FT-TEST-2222", false, t_old + 10, Lang::Id),
            RedeemOutcome::Failed { .. }
        ));

        // Kode kedaluwarsa
        store
            .create_redeem_code("FT-EXPD-2222", 5, Some(t_old - 1), None, 1, t0, Lang::Id)
            .unwrap();
        match store.redeem_code(20, "FT-EXPD-2222", false, t_old + 20, Lang::Id) {
            RedeemOutcome::Failed { message, .. } => {
                assert!(
                    message.to_ascii_lowercase().contains("kedaluwarsa"),
                    "{message}"
                );
            }
            other => panic!("harus kedaluwarsa: {other:?}"),
        }

        // Kode dicabut (via hash: kode disimpan sebagai SHA-256, jadi
        // revoke memakai hash penuh, bukan plaintext).
        store
            .create_redeem_code("FT-REVK-2222", 5, None, None, 1, t0, Lang::Id)
            .unwrap();
        assert!(store.revoke_redeem_code(&redeem_code_hash("FT-REVK-2222")));
        assert!(matches!(
            store.redeem_code(20, "FT-REVK-2222", false, t_old + 30, Lang::Id),
            RedeemOutcome::Failed { .. }
        ));
    }

    #[test]
    fn redeem_anti_alt_24h_or_completed_job_and_limits_and_auto_blacklist() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        store
            .create_redeem_code("FT-GIFT-3333", 5, None, None, 1, t0, Lang::Id)
            .unwrap();

        // Akun baru <24 jam dan 0 job → ditolak
        store.touch_user(50, Some("baru"), None, t0);
        assert!(matches!(
            store.redeem_code(50, "FT-GIFT-3333", false, t0 + 100, Lang::Id),
            RedeemOutcome::Failed { .. }
        ));

        // Setelah menyelesaikan 1 job → boleh redeem
        store.record_completed_job(50, t0 + 110);
        assert!(matches!(
            store.redeem_code(50, "FT-GIFT-3333", false, t0 + 120, Lang::Id),
            RedeemOutcome::Success { amount: 5, .. }
        ));

        // Batas maks 5 gagal/hari & auto-blacklist >=10 gagal/24 jam (lintas hari WIB)
        store.touch_user(60, Some("bruteforcer"), None, t0 - 100_000);
        // 5 gagal di akhir hari 1 (23:55 WIB)
        let day1_end = 1_700_000_000u64 - (1_700_000_000u64 + WIB_OFFSET_SECS) % SECS_PER_DAY
            + SECS_PER_DAY
            - 300;
        for i in 0..5 {
            assert!(matches!(
                store.redeem_code(60, "SALAH-1111", false, day1_end + i, Lang::Id),
                RedeemOutcome::Failed { alert: None, .. }
            ));
        }
        // Percobaan ke-6 di hari yang sama kena limit harian (5/hari)
        assert!(matches!(
            store.redeem_code(60, "SALAH-1111", false, day1_end + 10, Lang::Id),
            RedeemOutcome::Failed { .. }
        ));

        // Hari berikutnya (masih dalam 24 jam): 5 gagal lagi → total >=10 dalam 24 jam → auto-blacklist!
        let day2_start = day1_end + 400;
        let mut triggered_alert = None;
        for i in 0..5 {
            if let RedeemOutcome::Failed { alert: Some(a), .. } =
                store.redeem_code(60, "SALAH-2222", false, day2_start + i, Lang::Id)
            {
                triggered_alert = Some(a);
            }
        }
        assert!(
            triggered_alert.is_some(),
            "harus memicu auto-blacklist pada >=10 gagal/24j"
        );
        assert!(store.is_blacklisted(60));
    }

    #[test]
    fn redeem_anti_alt_fresh_account_burst_triggers_auto_blacklist() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        store
            .create_redeem_code("FT-RING-4444", 10, None, None, 1, t0, Lang::Id)
            .unwrap();

        let mut last_alert = None;
        for uid in [201u64, 202, 203] {
            store.touch_user(uid, Some(&format!("alt{uid}")), None, t0 + 10);
            store.record_completed_job(uid, t0 + 20);
            if let RedeemOutcome::Success { alert, .. } =
                store.redeem_code(uid, "FT-RING-4444", false, t0 + 30 + uid, Lang::Id)
            {
                last_alert = alert;
            }
        }
        let alert = last_alert.expect("3 akun baru <24j redeem dalam 1 jam harus auto-blacklist");
        assert!(alert.blacklisted_ids.contains(&201));
        assert!(alert.blacklisted_ids.contains(&202));
        assert!(alert.blacklisted_ids.contains(&203));
        assert!(store.is_blacklisted(201));
        assert!(store.is_blacklisted(202));
        assert!(store.is_blacklisted(203));
    }

    #[test]
    fn quota_request_limits_auth_and_idempotency() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        store.touch_user(10, Some("peminta"), None, t0);
        store.touch_user(20, Some("teman"), None, t0);
        store.grant_from_owner(20, 6, t0, Lang::Id).unwrap();

        // Minta ke diri sendiri ditolak
        assert!(store
            .create_quota_request(10, RequestTarget::Friend(10), "butuh", t0, Lang::Id)
            .is_err());

        // Buat permintaan ke teman
        let req = store
            .create_quota_request(
                10,
                RequestTarget::Friend(20),
                "butuh buat tugas",
                t0,
                Lang::Id,
            )
            .unwrap();
        assert_eq!(req.status, RequestStatus::Pending);

        // Cooldown 10 menit berlaku
        assert!(store
            .create_quota_request(10, RequestTarget::Owner, "lagi", t0 + 100, Lang::Id)
            .is_err());

        // Penekan salah ditolak
        assert_eq!(
            store.approve_quota_request(req.id, 99, false, 5, t0 + 10),
            Err(ResolveRequestError::Unauthorized)
        );

        // Teman saldo 6, coba kirim 10 → saldo kurang, status tetap Pending!
        assert_eq!(
            store.approve_quota_request(req.id, 20, false, 10, t0 + 10),
            Err(ResolveRequestError::InsufficientBalance { have: 6, need: 10 })
        );

        // Teman kirim 5 → sukses!
        let ok = store
            .approve_quota_request(req.id, 20, false, 5, t0 + 20)
            .unwrap();
        assert_eq!(ok.request.status, RequestStatus::Approved);
        assert_eq!(store.gift_balances(20), (0, 1));
        assert_eq!(store.gift_balances(10), (5, 0));

        // Tekan ganda → idempotent AlreadyResolved, tidak grant ganda!
        assert_eq!(
            store.approve_quota_request(req.id, 20, false, 5, t0 + 25),
            Err(ResolveRequestError::AlreadyResolved)
        );
        assert_eq!(store.gift_balances(10), (5, 0));
    }

    #[test]
    fn bug_report_and_blacklist_and_sanitize() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        store.touch_user(10, Some("pelapor"), None, t0);

        let r1 = store
            .create_bug_report(10, "/hd", "Foto jadi hitam", t0, Lang::Id)
            .unwrap();
        assert_eq!(r1.status, ReportStatus::Baru);
        // Cooldown 60 detik
        assert!(store
            .create_bug_report(10, "/dl", "error", t0 + 10, Lang::Id)
            .is_err());

        let updated = store
            .update_bug_report_status(r1.id, ReportStatus::Diproses)
            .unwrap();
        assert_eq!(updated.status, ReportStatus::Diproses);

        // Admin tidak bisa di-blacklist
        assert!(store
            .set_blacklisted(1, true, Some("tes".into()), true, t0, Lang::Id)
            .is_err());
        // Non-admin bisa di-blacklist dan dihapus
        store
            .set_blacklisted(10, true, Some("spam".into()), false, t0, Lang::Id)
            .unwrap();
        assert!(store.is_blacklisted(10));
        store
            .set_blacklisted(10, false, None, false, t0 + 5, Lang::Id)
            .unwrap();
        assert!(!store.is_blacklisted(10));

        // Sanitasi membuang kontrol & bidi RLO
        let cleaned = sanitize_plain_text("halo\u{202E}\u{0}dunia\nbaris2", 50, true);
        assert_eq!(cleaned, "halodunia baris2");
    }

    #[test]
    fn lang_defaults_to_id_and_persists_per_user() {
        let mut store = SocialStore::in_memory();
        assert_eq!(store.get_lang(42), Lang::Id);
        store.touch_user(42, Some("u42"), None, 1000);
        assert_eq!(store.get_lang(42), Lang::Id);
        store.set_lang(42, Lang::En, 1010);
        assert_eq!(store.get_lang(42), Lang::En);
        // User lain tetap default.
        assert_eq!(store.get_lang(43), Lang::Id);

        // Field lang tersimpan & dimuat ulang.
        let path = temp_store_path("lang");
        let mut file_store = SocialStore::load(path.clone());
        file_store.touch_user(7, Some("u7"), None, 1000);
        file_store.set_lang(7, Lang::En, 1010);
        let reloaded = SocialStore::load(path.clone());
        assert_eq!(reloaded.get_lang(7), Lang::En);

        // File lama (v29) tanpa field lang → Id (migrasi aman).
        std::fs::write(
            &path,
            r#"{"users":{"9":{"id":9,"first_seen":1000,"last_seen":1000}},"codes":{},"requests":[],"reports":[],"next_request_id":1,"next_report_id":1}"#,
        )
        .unwrap();
        let legacy = SocialStore::load(path.clone());
        assert_eq!(legacy.get_lang(9), Lang::Id);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn redeem_error_messages_follow_language() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        store.touch_user(10, Some("u10"), None, t0);
        // Kode tidak ada → pesan Inggris bila lang=En.
        match store.redeem_code(10, "SALAH-0000", false, t0 + 100, Lang::En) {
            RedeemOutcome::Failed { message, .. } => {
                assert!(message.contains("Invalid code"), "{message}");
            }
            other => panic!("harus gagal: {other:?}"),
        }
        // Bahasa Indonesia tetap sama seperti v29.
        match store.redeem_code(10, "SALAH-0000", false, t0 + 101, Lang::Id) {
            RedeemOutcome::Failed { message, .. } => {
                assert!(message.contains("tidak valid"), "{message}");
            }
            other => panic!("harus gagal: {other:?}"),
        }
    }

    #[test]
    fn delete_user_removes_record_requests_reports_but_not_blacklist() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        store.touch_user(10, Some("u10"), None, t0);
        store.touch_user(11, Some("u11"), None, t0);
        // Permintaan 10→11, 11→10, dan laporan bug dari 10.
        let _ = store.create_quota_request(10, RequestTarget::Friend(11), "tolong", t0, Lang::Id);
        let _ = store.create_quota_request(11, RequestTarget::Friend(10), "balas", t0, Lang::Id);
        let _ = store.create_bug_report(10, "fitur", "hasil", t0, Lang::Id);
        assert_eq!(store.user_count(), 2);
        assert!(store.delete_user(10));
        assert!(store.user(10).is_none());
        assert!(store.user(11).is_some());
        // Kedua permintaan yang melibatkan 10 hilang; laporan 10 hilang.
        assert!(store.data.requests.is_empty());
        assert!(store.data.reports.is_empty());
        // User tanpa data → false.
        assert!(!store.delete_user(10));
        // Blacklist bertahan: user ter-blacklist tidak bisa menghapus diri.
        let _ = store.set_blacklisted(11, true, Some("uji".to_string()), false, t0, Lang::Id);
        assert!(!store.delete_user(11));
        assert!(store.user(11).is_some());
        assert!(store.is_blacklisted(11));
    }

    #[test]
    fn onboarded_flag_defaults_false_persists_and_old_files_still_load() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        assert!(!store.is_onboarded(7));
        store.set_onboarded(7, t0);
        assert!(store.is_onboarded(7));
        // File lama tanpa field onboarded tetap terbaca (default false).
        let path = temp_store_path("onboarded_compat");
        std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
        std::fs::write(
            &path,
            r#"{"users":{"9":{"id":9,"first_seen":1700000000,"last_seen":1700000000,"lang":"en","lang_set":true}}}"#,
        )
        .expect("write");
        let loaded = SocialStore::load(path.clone());
        assert!(!loaded.is_onboarded(9));
        assert_eq!(loaded.get_lang(9), Lang::En);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hemat_toggle_persists_per_user() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        assert!(!store.is_hemat(7));
        assert!(store.set_hemat(7, true, t0));
        assert!(store.is_hemat(7));
        assert!(!store.is_hemat(8));
        assert!(!store.set_hemat(7, false, t0));
        assert!(!store.is_hemat(7));
    }

    #[test]
    fn rating_one_vote_per_user_and_stats_average() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        assert_eq!(store.rating_stats(), (0, 0.0));
        store.add_rating(7, 5, "bagus", t0);
        store.add_rating(8, 3, "", t0);
        assert_eq!(store.rating_stats(), (2, 4.0));
        // Suara ulang mengganti, bukan menambah.
        store.add_rating(7, 4, "lumayan", t0);
        assert_eq!(store.rating_stats(), (2, 3.5));
    }

    #[test]
    fn appeal_limited_to_one_per_wib_day() {
        let mut store = SocialStore::in_memory();
        let day0 = 1_769_000_000u64; // siang WIB
        assert!(store.can_appeal(7, day0));
        store.record_appeal(7, day0);
        assert!(!store.can_appeal(7, day0 + 3600));
        assert!(store.can_appeal(7, day0 + 86_400));
    }

    #[test]
    fn redeem_code_stored_as_sha256_hash_and_legacy_plaintext_migrates() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        let (rec, plain) = store
            .create_redeem_code("FT-TEST-1234", 10, None, None, 1, t0, Lang::Id)
            .expect("buat kode");
        assert_eq!(plain, "FT-TEST-1234");
        // Yang tersimpan = hash, bukan plaintext.
        assert_eq!(rec.code, redeem_code_hash("FT-TEST-1234"));
        assert_ne!(rec.code, "FT-TEST-1234");
        assert!(!store.data.codes.contains_key("FT-TEST-1234"));
        assert!(store
            .data
            .codes
            .contains_key(&redeem_code_hash("FT-TEST-1234")));
        // Verifikasi pakai hash jalan; plaintext tidak lagi jadi kunci.
        let out = store.redeem_code(7, "FT-TEST-1234", true, t0 + 100_000, Lang::Id);
        assert!(matches!(out, RedeemOutcome::Success { .. }));
        // File lama berkunci plaintext: load migrasi ke hash, tetap bisa ditukar.
        let path = temp_store_path("redeem_legacy");
        std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
        std::fs::write(
            &path,
            r#"{"users":{},"codes":{"FT-OLD-9999":{"code":"FT-OLD-9999","amount":5,"redeemed_by":[],"redeem_events":[],"created_by":1,"created_at":1700000000,"revoked":false}},"requests":[],"reports":[],"next_request_id":1,"next_report_id":1}"#,
        )
        .expect("write");
        let mut loaded = SocialStore::load(path.clone());
        assert!(!loaded.data.codes.contains_key("FT-OLD-9999"));
        assert!(loaded
            .data
            .codes
            .contains_key(&redeem_code_hash("FT-OLD-9999")));
        let out = loaded.redeem_code(9, "FT-OLD-9999", true, t0 + 100_000, Lang::Id);
        assert!(matches!(out, RedeemOutcome::Success { .. }));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn revoke_by_hash_prefix_works_and_wrong_code_fails() {
        let mut store = SocialStore::in_memory();
        let t0 = 1_700_000_000u64;
        let (rec, _) = store
            .create_redeem_code("FT-REVOKE-1", 5, None, None, 1, t0, Lang::Id)
            .expect("buat kode");
        assert!(store.revoke_redeem_code(&rec.code[..16]));
        assert!(!store.revoke_redeem_code("deadbeefdeadbeef"));
    }
}
