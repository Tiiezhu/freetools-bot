mod canvas;
mod channel;
mod config;
mod db;
mod errsafe;
mod generic_video;
mod guard;
mod i18n;
mod identity;
mod maintenance;
mod member;
mod member_ui;
mod omniget;
mod queue;
mod social;
mod social_ui;
mod ssrf;
mod stream;
mod tempmail;
mod tiiezhu;
mod tiiezhu_v14;
mod tool_handlers;
mod tools;
mod ucdrive;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use reqwest::Client;
use teloxide::dispatching::UpdateFilterExt;
use teloxide::payloads::{
    AnswerCallbackQuerySetters, EditMessageTextSetters, SendAudioSetters, SendDocumentSetters,
    SendMessageSetters, SendPhotoSetters, SendVideoSetters,
};
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, FileId, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, InputMedia,
    InputMediaPhoto, MessageId, Recipient,
};
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::i18n::{lang_saved_key, t, tf, Lang};
use crate::omniget::{CancellationToken, DownloadProgress, MediaInfo, OmnigetError};
use crate::tiiezhu::{
    CanvasKind, GamePlatform, PlaylistInfo, PublicInfoResponse, SearchResult, SocialPlatform,
    TeraboxInfo, TiiezhuApiClient,
};
use crate::tool_handlers::ImageToolKind;
use crate::tools::AmPresetCatalogItem;

/// v70 audit: lock yang teracuni panic tidak mematikan bot selamanya.
pub(crate) fn lock_or_recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const PENDING_TTL: Duration = Duration::from_secs(1800);
const AWAIT_TTL: Duration = Duration::from_secs(600);
/// TTL email tersimpan /amgen untuk alur tempel link verifikasi (v34).
const AMGEN_PENDING_TTL: Duration = Duration::from_secs(900);
const PRESET_CATALOG_TTL: Duration = Duration::from_secs(300);
const MAX_PENDING_ENTRIES: usize = 1000;
const MAX_CACHE_ENTRIES: usize = 200;
const PUBLIC_MAX_ACTIVE_JOBS_PER_USER: usize = 1;
const JOB_COOLDOWN: Duration = Duration::from_secs(10);
const FLOOD_WINDOW: Duration = Duration::from_secs(3);
const FLOOD_LIMIT: usize = 5;
/// Total pesan (perintah apa pun) per user per jendela — anti-flood v36.
/// Perintah identik saja tidak cukup: spam dengan perintah berganti-ganti
/// juga harus diblokir sementara.
const TOTAL_FLOOD_WINDOW: Duration = Duration::from_secs(10);
const TOTAL_FLOOD_LIMIT: usize = 20;
const MAX_GUARD_USERS: usize = 4096;
pub(crate) const TELEGRAM_PHOTO_MAX_BYTES: u64 = 10 * 1024 * 1024;
const BOT_NAME: &str = "Free Tools";
const BOT_VERSION: &str = "v78";
/// Daftar perintah kanonis yang hidup di `on_message` (tanpa alias /fb /x
/// /sc /drive /amfind /applemusic). SATU sumber kebenaran: dipakai /botinfo
/// (total fitur dihitung, bukan hardcode) dan dikunci tes kanonis terhadap
/// /help + docs/BOTFATHER.md.
pub(crate) const CANONICAL_COMMANDS: &[&str] = &[
    "start",
    "menu",
    "daftar",
    "help",
    "info",
    "dl",
    "foto",
    "capcut",
    "mediafire",
    "spotify",
    "apple",
    "play",
    "cari",
    "playlist",
    "removebg",
    "hd",
    "sticker",
    "lirik",
    "sfx",
    "ss",
    "pin",
    "qr",
    "bypass",
    "ampreset",
    "findpreset",
    // v34: AM Generator (member & owner).
    "amgen",
    "amverif",
    "stalkgame",
    "ff",
    "ml",
    "roblox",
    // v44: Genshin Impact + Honkai: Star Rail (API v1.30 no. 184/185).
    "genshin",
    "hsr",
    "stalk",
    "stalkdiscord",
    "igstory",
    "canvas",
    "brat",
    "bratvid",
    "iqc",
    "terabox",
    "facebook",
    "twitter",
    "soundcloud",
    "gdrive",
    "stream",
    "upload",
    "status",
    "cancel",
    "minta",
    "redeem",
    "lapor",
    "language",
    "privacy",
    // v31: tool media + data saya.
    "compress",
    "potong",
    "hdvideo",
    "mydata",
    "deletedata",
    // v32: konversi gambar + maintenance.
    "convert",
    "maintenance",
    // v36: 17 perintah baru (tombol menu 16; /ratingstats owner tanpa tombol).
    "tomp3",
    "voicefx",
    "cleanexif",
    "lagu",
    "findcreator",
    "topdf",
    "cekgambar",
    "cekaman",
    "ping",
    "hemat",
    "share",
    "rate",
    "ratingstats",
    "update",
    "reset",
    "cekblokir",
    "ajukan",
    // v37: keluar dari sesi Member.
    "keluar",
    // v41: info bot + temp mail.
    "botinfo",
    "tempmail",
    // v42: kirim hasil ke channel/grup sendiri (no. 85).
    "saluran",
    // v45: 6 perintah baru (API v1.31; 4 endpoint lain memperpanjang /dl, /sticker, /removebg, /hd).
    "cekaislop",
    "google",
    "obflua",
    "timpateks",
    "welcome",
    "audiosticker",
    // v47: cari username / nama grup / nama channel dari ID numerik Telegram (Bot API getChat).
    "cekid",
    "tools",
    "email",
];

/// Perintah yang HANYA boleh dipakai di chat pribadi (v42, no. 73 — mode
/// grup): Panel Anggota, key/sesi, temp mail, dan perintah owner. Bila
/// dipanggil di grup, ditolak sopan dengan arahan ke chat pribadi (tanpa
/// membocorkan info member/key). Perintah unduh & perkakas publik TIDAK ada
/// di sini — semua anggota grup boleh memakainya.
const PRIVATE_ONLY_COMMANDS: &[&str] = &[
    "/daftar",      // pendaftaran anggota (kode + dashboard)
    "/keluar",      // keluar dari sesi Member
    "/amgen",       // magic link member (email + tautan)
    "/amverif",     // verifikasi magic link member
    "/mydata",      // data pribadi user
    "/deletedata",  // hapus data pribadi user
    "/redeem",      // kode redeem (bocor bila diketik di grup)
    "/maintenance", // perintah owner
    "/ratingstats", // statistik rating (owner)
    "/tempmail",    // alamat mailbox + OTP (bocor bila dibuka di grup)
    "/saluran",     // pengaturan tujuan channel milik user
    "/status",      // v70 audit: diagnostik owner tidak tampil di grup
    "/email",
];
const WIB_OFFSET_SECS: u64 = 7 * 3600;
const SECS_PER_DAY: u64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FloodVerdict {
    Allow,
    BlockAndNotify,
    BlockSilent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobGuardBlock {
    ActiveJobLimit,
    Cooldown { remaining_secs: u64 },
    DailyQuota { limit: u32 },
}

struct FloodEntry {
    signature: String,
    hits: VecDeque<Instant>,
    notified_until: Option<Instant>,
    /// Semua pesan user (perintah apa pun) dalam TOTAL_FLOOD_WINDOW.
    all_hits: VecDeque<Instant>,
    /// Notifikasi blokir-total dikirim sekali per jendela.
    total_notified_until: Option<Instant>,
}

#[derive(Default)]
struct UserRateGuard {
    last_job_start: HashMap<u64, Instant>,
    flood: HashMap<u64, FloodEntry>,
    /// Counter job harian per user: (nomor hari WIB, jumlah job). In-memory, hilang saat restart.
    daily: HashMap<u64, (u64, u32)>,
}

/// Nomor hari kalender WIB (UTC+7) dari timestamp UNIX; berganti tepat tengah malam WIB.
fn wib_day(unix_secs: u64) -> u64 {
    unix_secs.saturating_add(WIB_OFFSET_SECS) / SECS_PER_DAY
}

fn current_wib_day() -> u64 {
    wib_day(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
}

impl UserRateGuard {
    /// Cek kuota harian tanpa menambah hitungan. `limit = None` berarti tanpa batas.
    fn check_daily_quota(
        &mut self,
        uid: u64,
        limit: Option<u32>,
        day: u64,
    ) -> std::result::Result<(), JobGuardBlock> {
        let Some(limit) = limit else {
            return Ok(());
        };
        if self.daily.len() >= MAX_GUARD_USERS && !self.daily.contains_key(&uid) {
            self.daily.retain(|_, (d, _)| *d == day);
            if self.daily.len() >= MAX_GUARD_USERS {
                self.daily.clear();
            }
        }
        match self.daily.get(&uid) {
            Some(&(d, count)) if d == day && count >= limit => {
                Err(JobGuardBlock::DailyQuota { limit })
            }
            _ => Ok(()),
        }
    }

    fn record_daily_job(&mut self, uid: u64, day: u64) {
        let entry = self.daily.entry(uid).or_insert((day, 0));
        if entry.0 != day {
            *entry = (day, 0);
        }
        entry.1 = entry.1.saturating_add(1);
    }

    fn daily_used(&self, uid: u64, day: u64) -> u32 {
        match self.daily.get(&uid) {
            Some(&(d, count)) if d == day => count,
            _ => 0,
        }
    }

    fn check_flood(&mut self, uid: u64, signature: &str, now: Instant) -> FloodVerdict {
        if self.flood.len() >= MAX_GUARD_USERS && !self.flood.contains_key(&uid) {
            self.flood.retain(|_, e| {
                e.hits
                    .back()
                    .is_some_and(|t| now.saturating_duration_since(*t) < FLOOD_WINDOW)
                    || e.all_hits
                        .back()
                        .is_some_and(|t| now.saturating_duration_since(*t) < TOTAL_FLOOD_WINDOW)
            });
            if self.flood.len() >= MAX_GUARD_USERS {
                self.flood.clear();
            }
        }
        let norm = signature.trim();
        if norm.is_empty() {
            return FloodVerdict::Allow;
        }
        let entry = self.flood.entry(uid).or_insert_with(|| FloodEntry {
            signature: norm.to_string(),
            hits: VecDeque::with_capacity(FLOOD_LIMIT + 1),
            notified_until: None,
            all_hits: VecDeque::with_capacity(TOTAL_FLOOD_LIMIT + 1),
            total_notified_until: None,
        });
        if entry.signature != norm {
            entry.signature = norm.to_string();
            entry.hits.clear();
            entry.notified_until = None;
        }
        // Perintah identik (aturan lama): jendela 3 detik, maks 5.
        while let Some(&front) = entry.hits.front() {
            if now.saturating_duration_since(front) >= FLOOD_WINDOW {
                entry.hits.pop_front();
            } else {
                break;
            }
        }
        if entry.hits.is_empty() {
            entry.notified_until = None;
        }
        entry.hits.push_back(now);
        // Total pesan apa pun (v36): jendela 10 detik, maks 20. Tidak
        // direset saat perintah berganti — itulah inti perbaikannya.
        while let Some(&front) = entry.all_hits.front() {
            if now.saturating_duration_since(front) >= TOTAL_FLOOD_WINDOW {
                entry.all_hits.pop_front();
            } else {
                break;
            }
        }
        if entry.all_hits.is_empty() {
            entry.total_notified_until = None;
        }
        entry.all_hits.push_back(now);
        if entry.hits.len() >= FLOOD_LIMIT {
            let already_notified = entry.notified_until.is_some_and(|until| now < until);
            if already_notified {
                FloodVerdict::BlockSilent
            } else {
                entry.notified_until = Some(now + FLOOD_WINDOW);
                FloodVerdict::BlockAndNotify
            }
        } else if entry.all_hits.len() > TOTAL_FLOOD_LIMIT {
            let already_notified = entry.total_notified_until.is_some_and(|until| now < until);
            if already_notified {
                FloodVerdict::BlockSilent
            } else {
                entry.total_notified_until = Some(now + TOTAL_FLOOD_WINDOW);
                FloodVerdict::BlockAndNotify
            }
        } else {
            FloodVerdict::Allow
        }
    }

    fn check_and_mark_job_start(
        &mut self,
        uid: u64,
        active_jobs_for_user: usize,
        public_mode: bool,
        now: Instant,
    ) -> std::result::Result<(), JobGuardBlock> {
        if !public_mode {
            return Ok(());
        }
        if active_jobs_for_user >= PUBLIC_MAX_ACTIVE_JOBS_PER_USER {
            return Err(JobGuardBlock::ActiveJobLimit);
        }
        if self.last_job_start.len() >= MAX_GUARD_USERS && !self.last_job_start.contains_key(&uid) {
            self.last_job_start
                .retain(|_, t| now.saturating_duration_since(*t) < JOB_COOLDOWN);
            if self.last_job_start.len() >= MAX_GUARD_USERS {
                self.last_job_start.clear();
            }
        }
        if let Some(&last) = self.last_job_start.get(&uid) {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < JOB_COOLDOWN {
                let rem = JOB_COOLDOWN.saturating_sub(elapsed);
                let remaining_secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
                return Err(JobGuardBlock::Cooldown {
                    remaining_secs: remaining_secs.max(1),
                });
            }
        }
        self.last_job_start.insert(uid, now);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AwaitMode {
    Download,
    Info,
    Audio,
    Thumbnail,
    File,
    Photo,
    CapCut,
    MediaFire,
    Spotify,
    AppleMusic,
    Play,
    Cari,
    Playlist,
    RemoveBg,
    Hd(Option<u8>),
    Sticker,
    Lirik,
    Sfx,
    Screenshot,
    Pin,
    Qr,
    Bypass,
    AmPreset,
    /// v35: AM Generator — email Alight Motion, lalu tautan verifikasi
    /// Firebase (alur start_amgen/start_amverif yang sudah ada).
    AmGen,
    FindPreset,
    StalkGame(GamePlatform),
    StalkSocial(SocialPlatform),
    IgStory,
    Cekid,
    Canvas(CanvasKind),
    Terabox,
    Facebook,
    Twitter,
    SoundCloud,
    GDrive,
    Upload,
    Stream,
    // --- v36: mode baru ---
    /// Video/file → MP3.
    Tomp3,
    /// Ubah pitch/kecepatan rekaman suara.
    VoiceFx,
    /// Foto → kirim ulang tanpa EXIF.
    CleanExif,
    /// Paket lagu lengkap (MP3 + cover + lirik).
    Lagu,
    /// Cari preset AM dari kreator.
    FindCreator,
    /// Foto/teks → PDF.
    Topdf,
    /// Cari sumber gambar (reverse image search).
    CekGambar,
    /// Cek keamanan link.
    CekAman,
    // --- v45: 6 alat baru (API v1.31) ---
    CekAiSlop,
    GoogleSearch,
    ObfLua,
    UtilTools,
    TimpaTeks,
    Welcome,
    AudioSticker,
    /// Alasan pengajuan buka blokir (/ajukan).
    AjukanReason,
    /// v61: alamat mailbox temp mail lama untuk dipulihkan (`POST /v1/tempmail/restore`).
    TempMailRestore,
    /// Pendapat opsional setelah memilih bintang /rate (v43): bintang
    /// yang dipilih ikut tersimpan di varian ini.
    RateNote(u8),
    // --- v29: alur sosial (kuota hadiah / minta / kirim / redeem / lapor / owner) ---
    /// Teks balasan berisi @username atau ID target untuk "minta ke teman".
    MintaFriendTarget,
    /// Teks balasan berisi alasan permintaan kuota ke owner.
    MintaReasonOwner,
    /// Teks balasan berisi alasan permintaan kuota ke teman (ID tujuan).
    MintaReasonFriend(u64),
    /// Teks balasan berisi @username atau ID penerima kirim kuota (dari saldo hadiah).
    KirimTarget,
    /// Teks balasan berisi jumlah kuota yang dikirim ke tujuan.
    KirimAmount(u64),
    /// Teks balasan berisi @username atau ID penerima kirim kuota oleh owner (tanpa batas).
    OwnerSendTarget,
    /// Teks balasan berisi jumlah kuota yang dikirim owner ke tujuan.
    OwnerSendAmount(u64),
    /// Teks balasan berisi nama fitur yang rusak.
    LaporFeature,
    /// Teks balasan berisi hasil/kejadian dari fitur rusak
    /// (nama fitur tersimpan di `AppState::social_drafts`).
    LaporResult,
    /// Teks balasan berisi kode redeem kustom owner.
    OwnerCodeCustom,
    /// Teks balasan berisi @username atau ID target blacklist.
    OwnerBlacklistTarget,
    /// Teks balasan berisi kode redeem (untuk /redeem tanpa argumen).
    RedeemCode,
    // --- v31: alur panel Anggota (API) ---
    /// Target kirim kuota API (@username atau ID Telegram).
    MemberSendTarget,
    /// Jumlah kuota API yang dikirim ke target.
    MemberSendAmount(String),
    /// Target minta kuota API (@username atau ID Telegram).
    MemberRequestTarget,
    /// Jumlah kuota API yang diminta dari target.
    MemberRequestAmount(String),
    /// Catatan permintaan kuota API (target, jumlah).
    MemberRequestNote(String, u32),
    /// Kode redeem API (TIIEZHU-...).
    MemberRedeemCode,
    /// Nama fitur untuk laporan bug API.
    MemberBugFeature,
    /// Hasil/kejadian laporan bug API (nama fitur).
    MemberBugResult(String),
    /// Keterangan laporan bug API (nama fitur, hasil).
    MemberBugDesc(String, String),
    // --- v37: alur minta kuota per key (no. 164) ---
    /// Jumlah kuota yang diminta untuk satu key (id key, nama key).
    MemberKeyQuotaAmount(String, String),
    /// Jenis jatah: "30" (harian 30 hari) atau "-" (total) (id, nama, jumlah).
    MemberKeyQuotaDuration(String, String, u32),
    /// Catatan permintaan kuota key (id, nama, jumlah, durasi).
    MemberKeyQuotaNote(String, String, u32, Option<u32>),
    MemberEmailAddress,
    // Holds normalized email only; OTP code is never stored or logged.
    MemberEmailOtp(String),
    // --- v42: atur tujuan /saluran (no. 85) ---
    /// Menunggu forward pesan dari channel/grup tujuan, atau @username/ID-nya.
    SaluranForward,
}

#[derive(Clone, Copy)]
enum MusicSource {
    Spotify,
    AppleMusic,
}

type PresetSearchCacheEntry = (String, Vec<AmPresetCatalogItem>);
type PresetCatalogCache = (Vec<AmPresetCatalogItem>, Vec<&'static str>, Instant);

/// Rekaman suara tertunda /voicefx: (file_id, ukuran, nama file, ext,
/// uid pemilik, waktu dibuat).
type VoiceFxPending = (FileId, Option<u64>, String, String, u64, Instant);
/// Foto tertunda pilihan /hd v70: (file_id, ukuran, ext, uid pemilik, waktu).
type HdPending = (FileId, Option<u64>, String, u64, Instant);

pub(crate) struct AppState {
    pub(crate) config: Config,
    pub(crate) http: Client,
    pub(crate) tiiezhu: TiiezhuApiClient,
    /// URL tertunda untuk callback (/info; v36: + uid pemilik).
    pending: Mutex<HashMap<String, (String, u64, Instant)>>,
    search_cache: Mutex<HashMap<String, (Vec<SearchResult>, Instant)>>,
    playlist_cache: Mutex<HashMap<String, (PlaylistInfo, Instant)>>,
    preset_search_cache: Mutex<HashMap<String, (PresetSearchCacheEntry, Instant)>>,
    preset_catalog_cache: Mutex<Option<PresetCatalogCache>>,
    terabox_stream_cache: Mutex<HashMap<String, (TeraboxInfo, Instant)>>,
    awaiting: Mutex<HashMap<u64, (AwaitMode, Instant)>>,
    rate_guard: Mutex<UserRateGuard>,
    pub(crate) semaphore: Arc<Semaphore>,
    next_id: AtomicU64,
    jobs: Mutex<HashMap<u64, Vec<ActiveJob>>>,
    /// Username bot dari `getMe` saat startup (untuk watermark identitas resmi).
    pub(crate) bot_username: Option<String>,
    /// ID numerik bot dari `getMe` saat startup (v41, /botinfo). `None`
    /// bila getMe gagal — kartu /botinfo tidak mengklaim ID yang tidak diketahui.
    pub(crate) bot_id: Option<u64>,
    /// Penyimpanan sosial v29 (registri, saldo hadiah, redeem, request, laporan, blacklist).
    pub(crate) social: std::sync::Mutex<social::SocialStore>,
    /// Mailbox temp mail per user (v41): alamat + token disimpan di disk
    /// (data/tempmail.json) supaya selamat dari restart terjadwal. Token
    /// TIDAK PERNAH ditampilkan ke user atau ditulis ke log.
    pub(crate) tempmail: std::sync::Mutex<tempmail::TempMailStore>,
    /// Tujuan kirim hasil unduhan per user (v42, no. 85): SATU channel/grup
    /// per user, disimpan di disk (data/channel.json). Hanya ID + label +
    /// status aktif — tanpa token/data member.
    pub(crate) channel: std::sync::Mutex<channel::ChannelStore>,
    /// Draf alur sosial multi-langkah per user (saat ini: nama fitur laporan bug
    /// yang menunggu hasil/kejadian). Bukan data persisten.
    pub(crate) social_drafts: Mutex<HashMap<u64, String>>,
    /// Cache sesi anggota API (v31, token `tzmbr_` 30 hari) — memori saja,
    /// tidak pernah ditulis ke disk/log/chat.
    pub(crate) member_sessions: Mutex<HashMap<u64, member::CachedSession>>,
    /// Tugas unduhan gagal (v32, no. 61): id pendek → parameter tugas,
    /// TTL ~1 jam, dihapus setelah dipakai. Tombol "Coba lagi" hanya
    /// membawa id ini (callback Telegram maks. 64 byte, URL tidak muat).
    failed_dl: Mutex<HashMap<String, (FailedJob, u64, Instant)>>,
    /// Email tersimpan /amgen per user (v34): dipakai alur tempel link
    /// verifikasi Firebase (pesan biasa) & `/amverif <tautan>`, TTL 15 menit.
    /// Peek saja, jangan consume; `/amgen` baru menimpa entri lama.
    amgen_pending: Mutex<HashMap<u64, (String, Instant)>>,
    /// Status mode maintenance (v32, no. 71) + path file di disk.
    pub(crate) maintenance: Mutex<maintenance::Maintenance>,
    pub(crate) maintenance_path: PathBuf,
    /// Waktu startup proses (v36, /ping uptime).
    pub(crate) started_at: Instant,
    /// Laporan error ke owner (v36, no. 130): "tool:jenis" → waktu
    /// laporan terakhir; throttle maks 1 laporan per jenis per jam.
    error_reports: Mutex<HashMap<String, Instant>>,
    /// Rekaman suara tertunda untuk /voicefx tanpa argumen (v36):
    /// id pendek → (file_id, ukuran, nama file, ext, uid pemilik, waktu).
    voicefx_pending: Mutex<HashMap<String, VoiceFxPending>>,
    hd_pending: Mutex<HashMap<String, HdPending>>,
}

/// Parameter tugas unduhan yang gagal — cukup untuk mengulang tugas yang
/// sama persis (URL + parameter). Retry dihitung sebagai tugas baru.
#[derive(Debug, Clone)]
pub(crate) enum FailedJob {
    /// Gagal mengambil info media (`/info` / tempel link).
    Info { url: String },
    /// Gagal mengunduh (`/dl` / pilih resolusi / tempel link).
    Dl { url: String, req: DlReq },
}

/// TTL tugas gagal yang tersimpan untuk tombol "Coba lagi".
const FAILED_DL_TTL: Duration = Duration::from_secs(3600);
/// Batas entri tugas gagal (evict terlama bila penuh).
const MAX_FAILED_DL_ENTRIES: usize = 512;

struct ActiveJob {
    id: u64,
    label: String,
    stage: String,
    started: Instant,
    cancel: CancellationToken,
}

/// Ensures an active job is always removed from `AppState::jobs` when dropped (including on panic).
pub(crate) struct JobGuard {
    state: Arc<AppState>,
    uid: u64,
    job_id: u64,
}

impl JobGuard {
    pub(crate) fn new(state: Arc<AppState>, uid: u64, job_id: u64) -> Self {
        Self { state, uid, job_id }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.state.remove_job(self.uid, self.job_id);
    }
}

#[derive(Clone)]
pub(crate) struct JobCtx {
    pub(crate) bot: Bot,
    pub(crate) chat: ChatId,
    pub(crate) msg_id: MessageId,
    pub(crate) uid: u64,
    pub(crate) job_id: u64,
    pub(crate) state: Arc<AppState>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DlReq {
    pub(crate) quality: Option<u32>,
    pub(crate) audio_only: bool,
}

impl JobCtx {
    pub(crate) async fn edit(&self, text: &str) {
        let _ = self
            .bot
            .edit_message_text(self.chat, self.msg_id, text)
            .await;
    }

    pub(crate) async fn edit_with_kb(&self, text: &str, kb: InlineKeyboardMarkup) {
        let _ = self
            .bot
            .edit_message_text(self.chat, self.msg_id, text)
            .reply_markup(kb)
            .await;
    }

    pub(crate) fn stage(&self, label: Option<String>, stage: &str) {
        if let Some(list) = crate::lock_or_recover(&self.state.jobs).get_mut(&self.uid) {
            if let Some(j) = list.iter_mut().find(|j| j.id == self.job_id) {
                if let Some(l) = label {
                    j.label = l;
                }
                j.stage = stage.to_string();
            }
        }
    }
}

/// ID pendek kriptografis (16 hex dari /dev/urandom, v36) untuk
/// pending/retry/cache — tidak bisa ditebak seperti hash `DefaultHasher`.
pub(crate) fn crypto_short_id() -> String {
    let b = social::crypto_random_bytes();
    let b2 = social::crypto_random_bytes();
    let mut out = format!(
        "{:016x}{:016x}",
        u64::from_le_bytes(b),
        u64::from_le_bytes(b2)
    );
    out.truncate(16);
    out
}

impl AppState {
    /// Bahasa antarmuka user (default Indonesia). Lock singkat, tanpa await.
    pub fn lang(&self, uid: u64) -> Lang {
        crate::lock_or_recover(&self.social).get_lang(uid)
    }

    /// Simpan URL tertunda untuk callback; kembalikan id pendek acak.
    /// `uid` pemilik disimpan — `get_pending` menolak uid lain (v36).
    pub(crate) fn put_pending(&self, url: String, uid: u64) -> String {
        let mut map = crate::lock_or_recover(&self.pending);
        let now = Instant::now();
        map.retain(|_, (_, _, t)| now.duration_since(*t) < PENDING_TTL);
        if map.len() >= MAX_PENDING_ENTRIES {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, (_, _, t))| *t)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        for _ in 0..100 {
            let id = crypto_short_id();
            if !map.contains_key(&id) {
                map.insert(id.clone(), (url, uid, now));
                return id;
            }
        }
        // Praktis tidak mungkin: fallback dari counter job.
        let id = format!("{:016x}", self.next_id.fetch_add(1, Ordering::Relaxed));
        map.insert(id.clone(), (url, uid, now));
        id
    }

    /// Ambil URL tertunda; `None` bila id tidak ada, kedaluwarsa, atau
    /// uid peminta bukan pemilik (v36).
    pub(crate) fn get_pending(&self, id: &str, uid: u64) -> Option<String> {
        let mut map = crate::lock_or_recover(&self.pending);
        let now = Instant::now();
        map.retain(|_, (_, _, t)| now.duration_since(*t) < PENDING_TTL);
        map.get(id)
            .filter(|(_, owner, _)| *owner == uid)
            .map(|(u, _, _)| u.clone())
    }

    /// Simpan tugas unduhan gagal untuk tombol "Coba lagi"; kembalikan id
    /// pendek acak (16 hex kriptografis, v36). `uid` pemilik disimpan —
    /// `take_failed_job` menolak uid lain. Id kedaluwarsa setelah TTL.
    pub(crate) fn put_failed_job(&self, job: FailedJob, uid: u64) -> String {
        let mut map = crate::lock_or_recover(&self.failed_dl);
        let now = Instant::now();
        map.retain(|_, (_, _, t)| now.duration_since(*t) < FAILED_DL_TTL);
        if map.len() >= MAX_FAILED_DL_ENTRIES {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, (_, _, t))| *t)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let id = crypto_short_id();
        map.insert(id.clone(), (job, uid, now));
        id
    }

    /// Ambil (sekaligus hapus) tugas gagal; `None` bila id tidak ada,
    /// sudah kedaluwarsa, atau uid peminta bukan pemilik (v36) — pemanggil
    /// menjawab dengan pesan ramah.
    pub(crate) fn take_failed_job(&self, id: &str, uid: u64) -> Option<FailedJob> {
        let mut map = crate::lock_or_recover(&self.failed_dl);
        let now = Instant::now();
        map.retain(|_, (_, _, t)| now.duration_since(*t) < FAILED_DL_TTL);
        match map.get(id) {
            Some((_, owner, _)) if *owner == uid => map.remove(id).map(|(job, _, _)| job),
            _ => None,
        }
    }

    /// Ubah status maintenance + simpan ke disk (atomik). Error simpan
    /// hanya dicatat — bot tetap jalan dengan status di memori.
    pub(crate) fn set_maintenance(&self, active: bool, message: String) {
        let m = if active {
            maintenance::Maintenance::on(message)
        } else {
            maintenance::Maintenance::off()
        };
        if let Err(e) = m.save(&self.maintenance_path) {
            tracing::warn!(error = %e, "Gagal menyimpan status maintenance");
        }
        if db::enabled() {
            if let Ok(snap) = serde_json::to_value(&m) {
                db::enqueue(db::StoreKind::Maintenance, snap);
            }
        }
        *crate::lock_or_recover(&self.maintenance) = m;
    }

    fn daily_jobs_used(&self, uid: u64) -> u32 {
        let day = current_wib_day();
        self.rate_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .daily_used(uid, day)
    }

    pub(crate) fn put_hd_pending(
        &self,
        file_id: FileId,
        size: Option<u64>,
        ext: String,
        uid: u64,
    ) -> String {
        let mut map = crate::lock_or_recover(&self.hd_pending);
        let now = Instant::now();
        map.retain(|_, (_, _, _, _, t)| now.duration_since(*t) < PENDING_TTL);
        let id = crypto_short_id();
        map.insert(id.clone(), (file_id, size, ext, uid, now));
        id
    }

    pub(crate) fn take_hd_pending(
        &self,
        id: &str,
        uid: u64,
    ) -> Option<(FileId, Option<u64>, String)> {
        let mut map = crate::lock_or_recover(&self.hd_pending);
        let now = Instant::now();
        map.retain(|_, (_, _, _, _, t)| now.duration_since(*t) < PENDING_TTL);
        match map.get(id) {
            Some((_, _, _, owner, _)) if *owner == uid => {
                map.remove(id).map(|(f, sz, ext, _, _)| (f, sz, ext))
            }
            _ => None,
        }
    }

    fn put_cached<T: Clone>(&self, store: &Mutex<HashMap<String, (T, Instant)>>, val: T) -> String {
        let mut map = crate::lock_or_recover(store);
        let now = Instant::now();
        map.retain(|_, (_, t)| now.duration_since(*t) < PENDING_TTL);
        if map.len() >= MAX_CACHE_ENTRIES {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let id = crypto_short_id();
        map.insert(id.clone(), (val, now));
        id
    }

    fn get_cached<T: Clone>(store: &Mutex<HashMap<String, (T, Instant)>>, id: &str) -> Option<T> {
        let mut map = crate::lock_or_recover(store);
        let now = Instant::now();
        map.retain(|_, (_, t)| now.duration_since(*t) < PENDING_TTL);
        map.get(id).map(|(v, _)| v.clone())
    }

    pub(crate) fn put_search(&self, items: Vec<SearchResult>) -> String {
        self.put_cached(&self.search_cache, items)
    }

    pub(crate) fn get_search(&self, id: &str) -> Option<Vec<SearchResult>> {
        Self::get_cached(&self.search_cache, id)
    }

    pub(crate) fn put_playlist(&self, info: PlaylistInfo) -> String {
        self.put_cached(&self.playlist_cache, info)
    }

    pub(crate) fn get_playlist(&self, id: &str) -> Option<PlaylistInfo> {
        Self::get_cached(&self.playlist_cache, id)
    }

    pub(crate) fn put_preset_search(
        &self,
        query: String,
        items: Vec<AmPresetCatalogItem>,
    ) -> String {
        self.put_cached(&self.preset_search_cache, (query, items))
    }

    pub(crate) fn get_preset_search(&self, id: &str) -> Option<(String, Vec<AmPresetCatalogItem>)> {
        Self::get_cached(&self.preset_search_cache, id)
    }

    pub(crate) fn get_preset_catalog_cache(
        &self,
    ) -> Option<(Vec<AmPresetCatalogItem>, Vec<&'static str>)> {
        let mut g = crate::lock_or_recover(&self.preset_catalog_cache);
        if let Some((ref items, ref sources, t)) = *g {
            if Instant::now().duration_since(t) < PRESET_CATALOG_TTL {
                return Some((items.clone(), sources.clone()));
            }
        }
        *g = None;
        None
    }

    pub(crate) fn set_preset_catalog_cache(
        &self,
        items: Vec<AmPresetCatalogItem>,
        sources: Vec<&'static str>,
    ) {
        let mut g = crate::lock_or_recover(&self.preset_catalog_cache);
        *g = Some((items, sources, Instant::now()));
    }

    pub(crate) fn put_terabox_stream(&self, info: TeraboxInfo) -> String {
        self.put_cached(&self.terabox_stream_cache, info)
    }

    pub(crate) fn get_terabox_stream(&self, id: &str) -> Option<TeraboxInfo> {
        Self::get_cached(&self.terabox_stream_cache, id)
    }

    fn set_awaiting(&self, uid: u64, mode: AwaitMode) {
        let mut map = crate::lock_or_recover(&self.awaiting);
        let now = Instant::now();
        map.retain(|_, (_, t)| now.duration_since(*t) < AWAIT_TTL);
        map.insert(uid, (mode, now));
    }

    fn clear_awaiting(&self, uid: u64) {
        let mut map = crate::lock_or_recover(&self.awaiting);
        map.remove(&uid);
    }

    fn take_awaiting(&self, uid: u64) -> Option<AwaitMode> {
        let mut map = crate::lock_or_recover(&self.awaiting);
        let now = Instant::now();
        map.retain(|_, (_, t)| now.duration_since(*t) < AWAIT_TTL);
        map.remove(&uid).map(|(m, _)| m)
    }

    /// Baca mode menunggu TANPA menghapus (v42, /saluran): dipakai untuk
    /// mencegat pesan forward sebelum guard SSRF/media. `None` bila tidak
    /// ada / sudah kedaluwarsa (>10 menit).
    fn peek_awaiting(&self, uid: u64) -> Option<AwaitMode> {
        let mut map = crate::lock_or_recover(&self.awaiting);
        let now = Instant::now();
        map.retain(|_, (_, t)| now.duration_since(*t) < AWAIT_TTL);
        map.get(&uid).map(|(m, _)| m.clone())
    }

    /// Simpan email sukses `/amgen` untuk alur tempel link (v34).
    /// `/amgen` baru menimpa entri lama; entri kedaluwarsa dibersihkan dulu.
    pub(crate) fn set_amgen_pending(&self, uid: u64, email: String) {
        let mut map = crate::lock_or_recover(&self.amgen_pending);
        let now = Instant::now();
        map.retain(|_, (_, t)| now.duration_since(*t) < AMGEN_PENDING_TTL);
        map.insert(uid, (email, now));
    }

    /// Baca email tersimpan `/amgen` TANPA menghapus (v34). `None` bila
    /// belum ada / sudah kedaluwarsa (>15 menit).
    pub(crate) fn peek_amgen_pending(&self, uid: u64) -> Option<String> {
        let mut map = crate::lock_or_recover(&self.amgen_pending);
        let now = Instant::now();
        map.retain(|_, (_, t)| now.duration_since(*t) < AMGEN_PENDING_TTL);
        map.get(&uid).map(|(email, _)| email.clone())
    }

    fn check_flood(&self, uid: u64, signature: &str) -> FloodVerdict {
        self.rate_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .check_flood(uid, signature, Instant::now())
    }

    fn try_add_job(
        &self,
        uid: u64,
        label: String,
    ) -> std::result::Result<(u64, CancellationToken), JobGuardBlock> {
        // Lock ordering: always `jobs` before `rate_guard` to prevent deadlocks.
        let mut jobs = crate::lock_or_recover(&self.jobs);
        let active_for_user = jobs.get(&uid).map_or(0, Vec::len);
        let mut guard = crate::lock_or_recover(&self.rate_guard);
        // Kuota harian hanya berlaku di mode publik untuk non-admin.
        let quota_applies = self.config.public_mode && !self.config.is_admin(uid);
        let day = current_wib_day();
        // Air terjun kuota (v29): jatah harian dulu; bila habis, pakai 1 saldo
        // hadiah dari bucket terkecil (teman/hadiah). Hadiah tidak kedaluwarsa.
        let mut gift_used: Option<social::GiftSource> = None;
        if quota_applies {
            if let Err(e) = guard.check_daily_quota(uid, self.config.daily_job_limit(), day) {
                if !matches!(e, JobGuardBlock::DailyQuota { .. }) {
                    return Err(e);
                }
                gift_used = crate::lock_or_recover(&self.social).consume_one_gift(uid);
                if gift_used.is_none() {
                    return Err(e);
                }
            }
        }
        if let Err(e) = guard.check_and_mark_job_start(
            uid,
            active_for_user,
            self.config.public_mode,
            Instant::now(),
        ) {
            // Tugas batal (cooldown / masih ada job aktif) → kembalikan hadiah.
            if let Some(src) = gift_used {
                self.social
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .refund_gift(uid, src, social::now_unix());
            }
            return Err(e);
        }
        if quota_applies && gift_used.is_none() && self.config.daily_job_limit().is_some() {
            guard.record_daily_job(uid, day);
        }
        drop(guard);

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        jobs.entry(uid).or_default().push(ActiveJob {
            id,
            label,
            stage: "Menunggu antrean".into(),
            started: Instant::now(),
            cancel: cancel.clone(),
        });
        Ok((id, cancel))
    }

    /// Varian ringan `try_add_job` (v36): hitung kuota harian saja, tanpa
    /// semaphore unduhan / batas job aktif / cooldown / registrasi job.
    /// Dipakai handler API langsung (lirik, sfx, qr, ss, bypass, stalk,
    /// findpreset, cari, play, playlist, pin, canvas, sticker, igstory,
    /// facebook, twitter, soundcloud, gdrive, terabox, amgen, amverif)
    /// yang tidak memakai `begin_job`. Di mode privat / untuk admin
    /// selalu lolos. Hadiah dipakai sebagai pengganti jatah harian bila
    /// kuota habis (sama seperti try_add_job); bila handler gagal setelah
    /// gate ini, hadiah/jatah tetap terhitung — harga satu panggilan API.
    pub(crate) fn try_add_quota_only(&self, uid: u64) -> std::result::Result<(), JobGuardBlock> {
        let quota_applies = self.config.public_mode && !self.config.is_admin(uid);
        if !quota_applies {
            return Ok(());
        }
        let day = current_wib_day();
        let mut guard = crate::lock_or_recover(&self.rate_guard);
        let mut gift_used: Option<social::GiftSource> = None;
        if let Err(e) = guard.check_daily_quota(uid, self.config.daily_job_limit(), day) {
            if !matches!(e, JobGuardBlock::DailyQuota { .. }) {
                return Err(e);
            }
            gift_used = crate::lock_or_recover(&self.social).consume_one_gift(uid);
            if gift_used.is_none() {
                return Err(e);
            }
        }
        if gift_used.is_none() && self.config.daily_job_limit().is_some() {
            guard.record_daily_job(uid, day);
        }
        Ok(())
    }

    /// Simpan rekaman suara tertunda untuk /voicefx tanpa argumen (v36);
    /// kembalikan id pendek acak. Kedaluwarsa 15 menit.
    pub(crate) fn put_voicefx(
        &self,
        file_id: FileId,
        size: Option<u64>,
        name: String,
        ext: String,
        uid: u64,
    ) -> String {
        let mut map = crate::lock_or_recover(&self.voicefx_pending);
        let now = Instant::now();
        map.retain(|_, (_, _, _, _, _, t)| now.duration_since(*t) < Duration::from_secs(900));
        let id = crypto_short_id();
        map.insert(id.clone(), (file_id, size, name, ext, uid, now));
        id
    }

    /// Ambil & hapus rekaman tertunda; `None` bila id tidak ada,
    /// kedaluwarsa, atau uid peminta bukan pemilik (v36).
    pub(crate) fn take_voicefx(
        &self,
        id: &str,
        uid: u64,
    ) -> Option<(FileId, Option<u64>, String, String)> {
        let mut map = crate::lock_or_recover(&self.voicefx_pending);
        let now = Instant::now();
        map.retain(|_, (_, _, _, _, _, t)| now.duration_since(*t) < Duration::from_secs(900));
        match map.get(id) {
            Some((_, _, _, _, owner, _)) if *owner == uid => {
                let (fid, size, name, ext, _, _) = map.remove(id).unwrap();
                Some((fid, size, name, ext))
            }
            _ => None,
        }
    }

    /// Laporan error otomatis ke owner (v36, no. 130): maks 1 laporan per
    /// jenis error per jam. Isinya hanya nama tool + jenis error + waktu
    /// WIB — TANPA isi file, token, atau data pribadi.
    pub(crate) async fn report_error_to_owner(&self, bot: &Bot, tool: &str, err: &anyhow::Error) {
        self.report_error_kind_to_owner(bot, tool, &error_kind(err))
            .await;
    }

    /// Varian `report_error_to_owner` dengan jenis sudah dihitung — untuk
    /// situs gagal yang error-nya bukan `anyhow::Error` (mis. kirim media).
    pub(crate) async fn report_error_kind_to_owner(&self, bot: &Bot, tool: &str, kind: &str) {
        let key = format!("{tool}:{kind}");
        {
            let mut map = crate::lock_or_recover(&self.error_reports);
            if !error_report_due(&mut map, &key, Instant::now()) {
                return;
            }
        }
        let ts = social::format_wib_timestamp(social::now_unix());
        let text = tf(Lang::Id, "error.owner_report", &[tool, kind, &ts]);
        dm_all_admins(bot, self, text).await;
    }

    fn remove_job(&self, uid: u64, job_id: u64) {
        let mut map = crate::lock_or_recover(&self.jobs);
        if let Some(list) = map.get_mut(&uid) {
            list.retain(|j| j.id != job_id);
            if list.is_empty() {
                map.remove(&uid);
            }
        }
        drop(map);
        // Job selesai (sukses/gagal/batal) — catat sebagai aktivitas untuk
        // gate anti-alt redeem (v29). Tanpa expect: remove_job dipanggil dari
        // Drop, jadi jangan panic bila mutex sempat poisoned.
        if let Ok(mut store) = self.social.lock() {
            store.record_completed_job(uid, social::now_unix());
        }
    }

    fn cancel_job(&self, uid: u64, target: Option<u64>) -> Option<u64> {
        let map = crate::lock_or_recover(&self.jobs);
        let list = map.get(&uid)?;
        let job = target.map_or_else(|| list.last(), |id| list.iter().find(|j| j.id == id))?;
        job.cancel.cancel();
        Some(job.id)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "omniget_bot=info".into()),
        )
        .init();

    let config = Config::from_env()?;
    ucdrive::init_cookie(config.uc_drive_cookie.clone());
    errsafe::register_secrets(
        [
            Some(config.bot_token.clone()),
            config.tiiezhu_api_key.clone(),
            config.tiiezhu_api_url.clone(),
            config.discord_bot_token.clone(),
            config.poof_api_key.clone(),
            config.scraperapi_to_key.clone(),
            config.saucenao_api_key.clone(),
            config.urlscan_api_key.clone(),
            config.google_safe_browsing_api_key.clone(),
            config.uc_drive_cookie.clone(),
        ]
        .into_iter()
        .flatten()
        .collect(),
    );
    let http = tools::build_http_client()?;
    let tiiezhu = TiiezhuApiClient::new(
        config.tiiezhu_api_url.clone(),
        config.tiiezhu_api_key.clone(),
        config.discord_bot_token.clone(),
        config.ytdlp_bin.clone(),
        config.ffmpeg_bin.clone(),
    )?
    .with_scraperapi_to_key(config.scraperapi_to_key.clone());
    let instance_id = identity::generate_instance_id();
    let has_api_url = tiiezhu.has_url();
    let has_api_key = tiiezhu.has_key();
    let has_poof_key = config.poof_api_key.is_some();
    tracing::info!(
        bot_version = BOT_VERSION,
        bot_instance_id = %instance_id,
        tiiezhu_api_url_set = has_api_url,
        tiiezhu_api_key_set = has_api_key,
        tiiezhu_api_configured = tiiezhu.is_configured(),
        poof_api_key_set = has_poof_key,
        uc_drive_cookie_set = config.uc_drive_cookie.is_some(),
        ?config,
        "Memulai {BOT_NAME} {BOT_VERSION}"
    );
    let (is_warn, startup_msg) = startup_tiiezhu_notice(has_api_url, has_api_key);
    if is_warn {
        tracing::warn!(
            tiiezhu_api_url_set = has_api_url,
            tiiezhu_api_key_set = has_api_key,
            "{startup_msg}"
        );
    } else {
        tracing::info!(
            tiiezhu_api_url_set = has_api_url,
            tiiezhu_api_key_set = has_api_key,
            "{startup_msg}"
        );
    }
    let (poof_warn, poof_msg) = startup_poof_notice(has_poof_key);
    if poof_warn {
        tracing::warn!(poof_api_key_set = has_poof_key, "{poof_msg}");
    } else {
        tracing::info!(poof_api_key_set = has_poof_key, "{poof_msg}");
    }
    if has_api_url {
        let probe_client = tiiezhu.clone();
        tokio::spawn(async move {
            let cancel = CancellationToken::new();
            match probe_client.health(&cancel).await {
                Ok(h) => tracing::info!(
                    service = %h.service,
                    version = %h.version,
                    status = %h.status,
                    "Koneksi Tiiezhu API sehat"
                ),
                Err(e) => tracing::warn!(
                    error = %errsafe::safe_err(&e),
                    "Health check Tiiezhu API gagal saat startup (fallback lokal akan dipakai bila tersedia)"
                ),
            }
            if probe_client.has_key() {
                match probe_client.usage_me(&cancel).await {
                    Ok(u) => {
                        let scopes_str = if u.key.scopes.is_empty() {
                            "tidak dilaporkan".to_string()
                        } else {
                            u.key.scopes.join(",")
                        };
                        if u.key.revoked {
                            tracing::warn!(
                                key_name = %u.key.name,
                                masked_key = %u.key.masked_key,
                                "API key Tiiezhu berstatus DICABUT (revoked); fitur API tidak aktif"
                            );
                        } else {
                            tracing::info!(
                                key_name = %u.key.name,
                                masked_key = %u.key.masked_key,
                                scopes = %scopes_str,
                                remaining_today = u.quota.remaining_today,
                                daily_limit = u.quota.daily_limit,
                                "API key Tiiezhu terverifikasi aktif"
                            );
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %errsafe::safe_err(&e),
                        "Verifikasi API key (/v1/usage/me) gagal saat startup; periksa TIIEZHU_API_KEY di .env"
                    ),
                }
            }
        });
    }
    if config.public_mode {
        tracing::info!(
            public_mode = true,
            admin_count = config.allowed_user_ids.len(),
            max_concurrent_jobs = config.max_concurrent_jobs,
            "Mode PUBLIK aktif: siapa pun dapat memakai bot (admin terdaftar: {}, maks 1 job/user, cooldown 10 dtk)",
            config.allowed_user_ids.len()
        );
    } else {
        tracing::info!(
            public_mode = false,
            allowed_count = config.allowed_user_ids.len(),
            "Mode privat (allowlist) aktif ({} user diizinkan)",
            config.allowed_user_ids.len()
        );
    }
    tokio::fs::create_dir_all(&config.download_dir).await?;

    let bot = Bot::new(config.bot_token.clone());
    let (bot_username, bot_id) = resolve_bot_identity(&bot, &config, &instance_id).await?;
    let social_store = social::SocialStore::load(config.social_data_path.clone());
    tracing::info!(
        social_data_path = %config.social_data_path.display(),
        social_users = social_store.user_count(),
        "Penyimpanan sosial v29 dimuat"
    );
    // v41: mailbox temp mail bertahan melewati restart (file disk, di
    // samping social.json). Hanya jumlah yang dicatat di log — tanpa alamat/token.
    let tempmail_path = config
        .social_data_path
        .parent()
        .map(|p| p.join("tempmail.json"))
        .unwrap_or_else(|| PathBuf::from("./data/tempmail.json"));
    let tempmail_store = tempmail::TempMailStore::load(tempmail_path.clone());
    tracing::info!(
        tempmail_data_path = %tempmail_path.display(),
        "Penyimpanan temp mail dimuat"
    );
    // v42: tujuan channel per user bertahan melewati restart (file disk, di
    // samping social.json). Hanya jumlah yang dicatat di log — tanpa label/ID.
    let channel_path = config
        .social_data_path
        .parent()
        .map(|p| p.join("channel.json"))
        .unwrap_or_else(|| PathBuf::from("./data/channel.json"));
    let channel_store = channel::ChannelStore::load(channel_path.clone());
    tracing::info!(
        channel_data_path = %channel_path.display(),
        channel_dests = channel_store.count(),
        "Penyimpanan tujuan channel dimuat"
    );
    // v32 no. 71: status maintenance bertahan melewati restart (file disk).
    let maintenance_path = config
        .social_data_path
        .parent()
        .map(|p| p.join("maintenance.json"))
        .unwrap_or_else(|| PathBuf::from("./data/maintenance.json"));
    let maintenance = maintenance::Maintenance::load(&maintenance_path);
    tracing::info!(
        maintenance_active = maintenance.active,
        "Status maintenance dimuat"
    );
    // v75: dual-write Neon tahap 1. Tanpa DATABASE_URL bot jalan persis
    // seperti sebelumnya (JSON saja). Impor awal = snapshot semua store
    // diantre sekali; upsert idempoten, hitungan DB vs JSON dicatat log.
    if let Some(database_url) = config.database_url.clone() {
        if config.db_read_primary {
            tracing::warn!(
                "DB_READ_PRIMARY menyala tetapi tahap 1 selalu membaca JSON (flag tahap 2, belum dipakai)"
            );
        }
        db::init(database_url);
        db::enqueue(db::StoreKind::Social, social_store.snapshot_json());
        db::enqueue(db::StoreKind::TempMail, tempmail_store.snapshot_json());
        db::enqueue(db::StoreKind::Channel, channel_store.snapshot_json());
        if let Ok(snap) = serde_json::to_value(&maintenance) {
            db::enqueue(db::StoreKind::Maintenance, snap);
        }
    }
    let state = Arc::new(AppState {
        semaphore: Arc::new(Semaphore::new(config.max_concurrent_jobs)),
        http,
        tiiezhu,
        pending: Mutex::default(),
        search_cache: Mutex::default(),
        playlist_cache: Mutex::default(),
        preset_search_cache: Mutex::default(),
        preset_catalog_cache: Mutex::default(),
        terabox_stream_cache: Mutex::default(),
        awaiting: Mutex::default(),
        amgen_pending: Mutex::default(),
        rate_guard: Mutex::default(),
        next_id: AtomicU64::new(1),
        jobs: Mutex::default(),
        bot_username,
        bot_id,
        social: std::sync::Mutex::new(social_store),
        tempmail: std::sync::Mutex::new(tempmail_store),
        channel: std::sync::Mutex::new(channel_store),
        social_drafts: Mutex::default(),
        member_sessions: Mutex::default(),
        failed_dl: Mutex::default(),
        maintenance: Mutex::new(maintenance),
        maintenance_path,
        started_at: Instant::now(),
        error_reports: Mutex::default(),
        voicefx_pending: Mutex::default(),
        hd_pending: Mutex::default(),
        config,
    });
    let handler = dptree::entry()
        .branch(Update::filter_message().endpoint(on_message))
        .branch(Update::filter_callback_query().endpoint(on_callback));
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
    Ok(())
}

/// Anti-clone: panggil `getMe`, cocokkan dengan `EXPECTED_BOT_USERNAME`, dan kembalikan
/// username + ID numerik aktif untuk watermark. Gagal cepat bila username tidak cocok.
async fn resolve_bot_identity(
    bot: &Bot,
    config: &Config,
    instance_id: &str,
) -> Result<(Option<String>, Option<u64>)> {
    // Pesan error jaringan dari reqwest memuat URL API (berisi token) — selalu redact.
    let redact = |e: String| errsafe::sanitize(&e);
    let me = tokio::time::timeout(Duration::from_secs(15), bot.get_me()).await;
    let (username, bot_id) = match me {
        Ok(Ok(me)) => (me.username.clone(), Some(me.id.0)),
        Ok(Err(e)) => {
            let detail = redact(e.to_string());
            if config.expected_bot_username.is_some() {
                anyhow::bail!(
                    "Gagal memverifikasi identitas bot lewat getMe (EXPECTED_BOT_USERNAME diatur, jadi bot tidak dijalankan): {detail}"
                );
            }
            tracing::warn!(bot_instance_id = %instance_id, "getMe gagal: {detail}");
            (None, None)
        }
        Err(_) => {
            if config.expected_bot_username.is_some() {
                anyhow::bail!(
                    "Gagal memverifikasi identitas bot: getMe timeout (EXPECTED_BOT_USERNAME diatur, jadi bot tidak dijalankan)."
                );
            }
            tracing::warn!(bot_instance_id = %instance_id, "getMe timeout");
            (None, None)
        }
    };
    identity::verify_username(config.expected_bot_username.as_deref(), username.as_deref())?;
    match (&username, &config.expected_bot_username) {
        (Some(u), Some(_)) => tracing::info!(
            bot_instance_id = %instance_id,
            "Anti-clone OK: bot terverifikasi sebagai @{u}"
        ),
        (Some(u), None) => tracing::info!(
            bot_instance_id = %instance_id,
            "Bot berjalan sebagai @{u} (EXPECTED_BOT_USERNAME kosong, verifikasi dilewati)"
        ),
        _ => {}
    }
    Ok((username, bot_id))
}

/// Apakah mode menunggu ini privat (v42, no. 73): jawabannya mengandung
/// data pribadi (kode, email, tautan magic link, alasan pengajuan, tujuan
/// channel) sehingga tidak boleh diselesaikan di grup. Mode unduh &
/// perkakas publik mengembalikan `false`.
fn is_private_await_mode(mode: &AwaitMode) -> bool {
    member_ui::is_member_mode(mode)
        || social_ui::is_social_mode(mode)
        || matches!(
            mode,
            AwaitMode::AmGen
                | AwaitMode::AjukanReason
                | AwaitMode::TempMailRestore
                | AwaitMode::SaluranForward
        )
}

/// Perintah `/cmd@botlain` di grup BUKAN untuk bot ini — harus diabaikan.
/// Tanpa cek ini bot membajak perintah yang ditujukan ke bot lain: Privacy
/// Mode Disable (perlu supaya tautan biasa di grup sampai ke bot) membuat
/// bot menerima SEMUA pesan grup, dan `split('@')` lama membuang mention
/// begitu saja. Bila username sendiri belum diketahui (`None`, getMe gagal
/// saat startup) perintah tetap diterima seperti dulu — tidak ada yang bisa
/// dibandingkan.
fn command_for_other_bot(raw_cmd: &str, bot_username: Option<&str>) -> bool {
    let Some(mentioned) = raw_cmd.split('@').nth(1) else {
        return false;
    };
    let Some(mine) = bot_username else {
        return false;
    };
    !mentioned.eq_ignore_ascii_case(mine)
}

async fn on_message(bot: Bot, msg: Message, state: Arc<AppState>) -> ResponseResult<()> {
    // v70 audit: pesan bot lain tidak memicu bot ini (anti saling picu di grup).
    if msg.from.as_ref().is_some_and(|u| u.is_bot) {
        return Ok(());
    }
    let Some(uid) = msg.from.as_ref().map(|u| u.id.0) else {
        return Ok(());
    };
    let lang = state.lang(uid);
    // v70 audit: flood-check sebelum balasan gate (denied/blacklist/maintenance)
    // agar spam tidak dibalas satu-satu tanpa batas.
    if let Some(sig) = msg.text().or_else(|| msg.caption()).map(str::trim) {
        match state.check_flood(uid, sig) {
            FloodVerdict::Allow => {}
            FloodVerdict::BlockAndNotify => {
                bot.send_message(msg.chat.id, t(lang, "common.flood"))
                    .await?;
                return Ok(());
            }
            FloodVerdict::BlockSilent => return Ok(()),
        }
    }
    if !state.config.is_allowed(uid) {
        bot.send_message(msg.chat.id, t(lang, "common.denied"))
            .await?;
        return Ok(());
    }
    // Registri sosial + blacklist (v29): catat user yang berinteraksi, tolak
    // yang di-blacklist dengan pesan generik (tanpa bocor alasan/daftar).
    // Lock dilepas SEBELUM await agar future tetap Send.
    let blacklisted = {
        let username = msg.from.as_ref().and_then(|u| u.username.clone());
        let first_name = msg.from.as_ref().map(|u| u.first_name.clone());
        let mut store = crate::lock_or_recover(&state.social);
        store.touch_user(
            uid,
            username.as_deref(),
            first_name.as_deref(),
            social::now_unix(),
        );
        store.is_blacklisted(uid)
    };
    if blacklisted {
        // v36 no. 151: pengguna ter-blacklist tetap boleh memakai /ajukan,
        // /cekblokir, dan /help (serta mengirim alasan pengajuan) — kalau
        // tidak, fitur banding tidak pernah bisa dipakai oleh yang diblokir.
        let cmd_head = msg
            .text()
            .or_else(|| msg.caption())
            .and_then(|t| t.split_whitespace().next())
            .map(|c| c.split('@').next().unwrap_or(c).to_string());
        let in_appeal_flow = {
            let map = crate::lock_or_recover(&state.awaiting);
            matches!(
                map.get(&uid).map(|(m, _)| m.clone()),
                Some(AwaitMode::AjukanReason)
            )
        };
        let appeal_allowed = matches!(
            cmd_head.as_deref(),
            Some("/ajukan" | "/cekblokir" | "/help")
        ) || in_appeal_flow;
        if !appeal_allowed {
            bot.send_message(msg.chat.id, social_ui::blacklisted_notice(lang))
                .await?;
            return Ok(());
        }
    }
    // v32 no. 71: mode maintenance — owner tetap bisa, pengguna biasa
    // menerima pesan maintenance dan tugasnya tidak dijalankan.
    if let Some(notice) = maintenance_notice(&state, uid, lang) {
        bot.send_message(msg.chat.id, notice).await?;
        return Ok(());
    }
    // v42 no. 85: atur tujuan /saluran lewat forward — tangani SEBELUM
    // guard SSRF/media, karena pesan forward berisi konten channel.
    // Perintah (teks '/...') tidak dicegat supaya tetap jalan dan
    // membersihkan mode menunggu.
    if state.peek_awaiting(uid) == Some(AwaitMode::SaluranForward)
        && (msg.forward_from_chat().is_some()
            || !msg.text().is_some_and(|t| t.trim_start().starts_with('/')))
    {
        return tool_handlers::handle_saluran_forward(&bot, &msg, uid, &state, lang).await;
    }
    let chat = msg.chat.id;
    let max_mb = state.config.max_file_mb;
    let public_mode = state.config.public_mode;

    // Choke point SSRF + validasi input: semua URL dari user divalidasi di sini sebelum
    // handler apa pun berjalan; teks non-URL dibatasi panjang & karakter kontrol.
    if let Some(text) = msg.text().or_else(|| msg.caption()) {
        if let Err(warn) = guard::check_user_message(text).await {
            state.clear_awaiting(uid);
            bot.send_message(chat, warn)
                .reply_markup(back_kb(lang))
                .await?;
            return Ok(());
        }
    }

    // Tangani pesan media (foto, video, audio, dokumen) untuk /removebg, /hd, /upload.
    let img_file = tool_handlers::extract_image_file(&msg);
    let upload_file = tool_handlers::extract_upload_file(&msg);
    let voice_file = tool_handlers::extract_voice_file(&msg);
    if img_file.is_some() || upload_file.is_some() || voice_file.is_some() {
        if let Some(cap) = msg.caption().map(str::trim).filter(|s| s.starts_with('/')) {
            let mut parts = cap.split_whitespace();
            let raw_cmd = parts.next().unwrap_or("");
            // v51: /cmd@botlain di caption juga bukan untuk bot ini.
            if command_for_other_bot(raw_cmd, state.bot_username.as_deref()) {
                return Ok(());
            }
            let cmd = raw_cmd.split('@').next().unwrap_or(raw_cmd);
            let arg = parts.next();
            match cmd {
                "/upload" => {
                    if let Some((fid, fsz, fname, ext)) = upload_file {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_file_upload(
                            bot, chat, uid, fid, fsz, fname, ext, state,
                        )
                        .await;
                    }
                }
                "/removebg" => {
                    if let Some((file_id, file_size, ext)) = img_file {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_image_tool(
                            bot,
                            chat,
                            uid,
                            file_id,
                            file_size,
                            ext,
                            ImageToolKind::RemoveBg,
                            state,
                        )
                        .await;
                    }
                }
                "/hd" => {
                    if let Some((file_id, file_size, ext)) = img_file {
                        state.clear_awaiting(uid);
                        match parse_hd_resolution(arg, lang) {
                            Ok(res) => {
                                let _ = res;
                                return tool_handlers::show_hd_choice(
                                    bot, chat, uid, file_id, file_size, ext, state,
                                )
                                .await;
                            }
                            Err(hint) => {
                                bot.send_message(chat, hint)
                                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                                    .await?;
                                return Ok(());
                            }
                        }
                    }
                }
                // v31 no. 48/49 + /hdvideo sebagai caption pada file media.
                "/compress" => {
                    if let Some((fid, fsz, fname, ext)) = upload_file {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_media_tool(
                            bot,
                            chat,
                            uid,
                            fid,
                            fsz,
                            fname,
                            ext,
                            tool_handlers::MediaToolKind::Compress,
                            state,
                        )
                        .await;
                    }
                }
                "/hdvideo" => {
                    if let Some((fid, fsz, fname, ext)) = upload_file {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_media_tool(
                            bot,
                            chat,
                            uid,
                            fid,
                            fsz,
                            fname,
                            ext,
                            tool_handlers::MediaToolKind::HdVideo,
                            state,
                        )
                        .await;
                    }
                }
                // v32 no. 70: /convert sebagai caption pada foto/file gambar.
                "/convert" => {
                    if let Some((fid, fsz, fname, ext)) = upload_file {
                        match parse_convert_cmd(arg, parts.next(), lang) {
                            Ok(kind) => {
                                state.clear_awaiting(uid);
                                return tool_handlers::start_media_tool(
                                    bot, chat, uid, fid, fsz, fname, ext, kind, state,
                                )
                                .await;
                            }
                            Err(hint) => {
                                bot.send_message(chat, hint)
                                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                                    .await?;
                                return Ok(());
                            }
                        }
                    }
                    bot.send_message(chat, t(lang, "media.convert_usage"))
                        .reply_markup(tool_handlers::page_back_kb(2, lang))
                        .await?;
                    return Ok(());
                }
                "/potong" => {
                    if let Some((fid, fsz, fname, ext)) = upload_file {
                        let start = arg.and_then(tool_handlers::parse_time_secs);
                        let end = parts.next().and_then(tool_handlers::parse_time_secs);
                        match start {
                            None => {
                                bot.send_message(chat, t(lang, "media.trim_usage"))
                                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                                    .await?;
                                return Ok(());
                            }
                            Some(start) if start > 86400.0 || end.is_some_and(|e| e > 86400.0) => {
                                bot.send_message(chat, t(lang, "media.trim_too_long"))
                                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                                    .await?;
                                return Ok(());
                            }
                            Some(start) if end.is_some_and(|e| e <= start) => {
                                bot.send_message(chat, t(lang, "media.trim_range"))
                                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                                    .await?;
                                return Ok(());
                            }
                            Some(start) => {
                                state.clear_awaiting(uid);
                                return tool_handlers::start_media_tool(
                                    bot,
                                    chat,
                                    uid,
                                    fid,
                                    fsz,
                                    fname,
                                    ext,
                                    tool_handlers::MediaToolKind::Trim {
                                        start_secs: start,
                                        end_secs: end,
                                    },
                                    state,
                                )
                                .await;
                            }
                        }
                    }
                }
                // v36: caption media baru.
                "/tomp3" => {
                    if let Some((fid, fsz, fname, ext)) = upload_file {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_media_tool(
                            bot,
                            chat,
                            uid,
                            fid,
                            fsz,
                            fname,
                            ext,
                            tool_handlers::MediaToolKind::ToMp3,
                            state,
                        )
                        .await;
                    }
                }
                "/voicefx" => {
                    if let Some((fid, fsz, fname, ext)) = voice_file {
                        state.clear_awaiting(uid);
                        match tool_handlers::parse_voicefx_effect(arg) {
                            Some(effect) => {
                                return tool_handlers::start_media_tool(
                                    bot,
                                    chat,
                                    uid,
                                    fid,
                                    fsz,
                                    fname,
                                    ext,
                                    tool_handlers::MediaToolKind::VoiceFx { effect },
                                    state,
                                )
                                .await;
                            }
                            None => {
                                let id = state.put_voicefx(fid, fsz, fname, ext, uid);
                                bot.send_message(chat, t(lang, "media.voicefx_pick"))
                                    .reply_markup(tool_handlers::voicefx_picker_kb(lang, &id))
                                    .await?;
                                return Ok(());
                            }
                        }
                    }
                }
                "/cleanexif" => {
                    if let Some((fid, fsz, ext)) = img_file {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_media_tool(
                            bot,
                            chat,
                            uid,
                            fid,
                            fsz,
                            format!("photo.{ext}"),
                            ext,
                            tool_handlers::MediaToolKind::CleanExif,
                            state,
                        )
                        .await;
                    }
                }
                "/topdf" => {
                    if let Some((fid, fsz, ext)) = img_file {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_topdf(
                            bot,
                            chat,
                            uid,
                            tool_handlers::TopdfSource::Photo(fid, fsz, ext),
                            state,
                        )
                        .await;
                    }
                }
                "/cekgambar" => {
                    if let Some((fid, fsz, ext)) = img_file {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_cekgambar(
                            bot, chat, uid, fid, fsz, ext, state,
                        )
                        .await;
                    }
                }
                "/timpateks" => {
                    if let Some((fid, fsz, ext)) = img_file {
                        let rest = cap
                            .split_once(char::is_whitespace)
                            .map_or("", |(_, r)| r.trim());
                        match tool_handlers::parse_timpateks_args(rest, true) {
                            Ok((_, text)) => {
                                state.clear_awaiting(uid);
                                return tool_handlers::start_timpateks(
                                    bot,
                                    chat,
                                    uid,
                                    None,
                                    Some((fid, fsz, ext)),
                                    text,
                                    state,
                                )
                                .await;
                            }
                            Err(_) => {
                                bot.send_message(chat, t(lang, "v45.timpateks_usage"))
                                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                                    .await?;
                                return Ok(());
                            }
                        }
                    }
                }
                "/welcome" => {
                    if let Some((fid, fsz, ext)) = img_file {
                        let rest = cap
                            .split_once(char::is_whitespace)
                            .map_or("", |(_, r)| r.trim());
                        match tool_handlers::parse_welcome_args(rest, true) {
                            Ok((username, groupname, _)) => {
                                state.clear_awaiting(uid);
                                return tool_handlers::start_welcome(
                                    bot,
                                    chat,
                                    uid,
                                    username,
                                    groupname,
                                    None,
                                    Some((fid, fsz, ext)),
                                    state,
                                )
                                .await;
                            }
                            Err(_) => {
                                bot.send_message(chat, t(lang, "v45.welcome_usage"))
                                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                                    .await?;
                                return Ok(());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let awaiting_media = {
            let mut map = crate::lock_or_recover(&state.awaiting);
            let now = Instant::now();
            map.retain(|_, (_, t)| now.duration_since(*t) < AWAIT_TTL);
            match map.get(&uid).map(|(m, _)| m.clone()) {
                Some(
                    m @ (AwaitMode::RemoveBg
                    | AwaitMode::Hd(_)
                    | AwaitMode::Upload
                    | AwaitMode::Tomp3
                    | AwaitMode::VoiceFx
                    | AwaitMode::CleanExif
                    | AwaitMode::Topdf
                    | AwaitMode::CekGambar),
                ) => {
                    map.remove(&uid);
                    Some(m)
                }
                _ => None,
            }
        };
        match awaiting_media {
            Some(AwaitMode::Upload) => {
                if let Some((fid, fsz, fname, ext)) = upload_file {
                    return tool_handlers::start_file_upload(
                        bot, chat, uid, fid, fsz, fname, ext, state,
                    )
                    .await;
                }
            }
            Some(AwaitMode::RemoveBg) => {
                if let Some((file_id, file_size, ext)) = img_file {
                    return tool_handlers::start_image_tool(
                        bot,
                        chat,
                        uid,
                        file_id,
                        file_size,
                        ext,
                        ImageToolKind::RemoveBg,
                        state,
                    )
                    .await;
                }
            }
            Some(AwaitMode::Hd(_res)) => {
                if let Some((file_id, file_size, ext)) = img_file {
                    return tool_handlers::show_hd_choice(
                        bot, chat, uid, file_id, file_size, ext, state,
                    )
                    .await;
                }
            }
            // v36: media yang dikirim setelah mengetuk tombol menu baru.
            Some(AwaitMode::Tomp3) => {
                if let Some((fid, fsz, fname, ext)) = upload_file {
                    return tool_handlers::start_media_tool(
                        bot,
                        chat,
                        uid,
                        fid,
                        fsz,
                        fname,
                        ext,
                        tool_handlers::MediaToolKind::ToMp3,
                        state,
                    )
                    .await;
                }
            }
            Some(AwaitMode::VoiceFx) => {
                if let Some((fid, fsz, fname, ext)) = voice_file {
                    let id = state.put_voicefx(fid, fsz, fname, ext, uid);
                    bot.send_message(chat, t(lang, "media.voicefx_pick"))
                        .reply_markup(tool_handlers::voicefx_picker_kb(lang, &id))
                        .await?;
                    return Ok(());
                }
            }
            Some(AwaitMode::CleanExif) => {
                if let Some((fid, fsz, ext)) = img_file {
                    return tool_handlers::start_media_tool(
                        bot,
                        chat,
                        uid,
                        fid,
                        fsz,
                        format!("photo.{ext}"),
                        ext,
                        tool_handlers::MediaToolKind::CleanExif,
                        state,
                    )
                    .await;
                }
            }
            Some(AwaitMode::Topdf) => {
                if let Some((fid, fsz, ext)) = img_file {
                    return tool_handlers::start_topdf(
                        bot,
                        chat,
                        uid,
                        tool_handlers::TopdfSource::Photo(fid, fsz, ext),
                        state,
                    )
                    .await;
                }
            }
            Some(AwaitMode::CekGambar) => {
                if let Some((fid, fsz, ext)) = img_file {
                    return tool_handlers::start_cekgambar(bot, chat, uid, fid, fsz, ext, state)
                        .await;
                }
            }
            _ => {}
        }
        return Ok(());
    }

    // v42 no. 73: bot baru ditambahkan ke grup — sambutan singkat sekali.
    // Pesan layanan (new_chat_members) tidak punya teks, jadi dicek di sini
    // sebelum early-return pesan tanpa teks di bawah.
    if let Some(members) = msg.new_chat_members() {
        let bot_joined = members.iter().any(|u| {
            Some(u.id.0) == state.bot_id
                || state
                    .bot_username
                    .as_deref()
                    .is_some_and(|b| u.username.as_deref() == Some(b))
        });
        if bot_joined {
            bot.send_message(chat, t(lang, "group.welcome")).await?;
            return Ok(());
        }
    }

    let Some(text) = msg.text() else {
        return Ok(());
    };

    // Pesan biasa (bukan perintah): link yang ditempel langsung, atau
    // jawaban atas pertanyaan menu (tombol tool).
    if !text.starts_with('/') {
        let trimmed = text.trim();
        match state.take_awaiting(uid) {
            // v42 no. 73: mode menunggu yang privat (member/sosial/magic
            // link/pengajuan/saluran) tidak boleh diselesaikan di grup —
            // isinya (kode, email, tautan, alasan) akan terlihat semua
            // anggota grup. Mode unduh & perkakas publik tetap jalan.
            Some(mode) if !msg.chat.is_private() && is_private_await_mode(&mode) => {
                bot.send_message(chat, t(lang, "group.private_only"))
                    .await?;
                return Ok(());
            }
            Some(mode) if member_ui::is_member_mode(&mode) => {
                return member_ui::handle_member_awaiting_text(
                    bot, chat, uid, mode, trimmed, state,
                )
                .await;
            }
            Some(mode) if social_ui::is_social_mode(&mode) => {
                return social_ui::handle_awaiting_text(bot, chat, uid, mode, trimmed, state).await;
            }
            Some(AwaitMode::Download) => {
                return start_dl(
                    bot,
                    chat,
                    uid,
                    trimmed,
                    DlReq {
                        quality: None,
                        audio_only: false,
                    },
                    state,
                )
                .await;
            }
            Some(AwaitMode::Info) => return start_info(bot, chat, uid, trimmed, state).await,
            Some(AwaitMode::Audio) => {
                return start_dl(
                    bot,
                    chat,
                    uid,
                    trimmed,
                    DlReq {
                        quality: None,
                        audio_only: true,
                    },
                    state,
                )
                .await;
            }
            Some(AwaitMode::Thumbnail) => {
                return start_thumbnail(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::File) => {
                return start_dl(
                    bot,
                    chat,
                    uid,
                    trimmed,
                    DlReq {
                        quality: None,
                        audio_only: false,
                    },
                    state,
                )
                .await;
            }
            Some(AwaitMode::Photo) => return start_photo(bot, chat, uid, trimmed, state).await,
            Some(AwaitMode::CapCut) => {
                return start_capcut(bot, chat, uid, trimmed, false, state).await;
            }
            Some(AwaitMode::MediaFire) => {
                return start_mediafire_info(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::Spotify) => {
                return start_music(bot, chat, uid, trimmed, MusicSource::Spotify, state).await;
            }
            Some(AwaitMode::AppleMusic) => {
                return start_music(bot, chat, uid, trimmed, MusicSource::AppleMusic, state).await;
            }
            Some(AwaitMode::Play) => {
                return tool_handlers::start_play(bot, chat, uid, trimmed, None, state).await;
            }
            Some(AwaitMode::Cari) => {
                return tool_handlers::start_cari(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::Playlist) => {
                return tool_handlers::start_playlist(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(mode @ (AwaitMode::RemoveBg | AwaitMode::Hd(_))) => {
                let low = trimmed.to_ascii_lowercase();
                if low.starts_with("http://") || low.starts_with("https://") {
                    let is_hd = matches!(mode, AwaitMode::Hd(_));
                    return tool_handlers::start_v131_image_url_tool(
                        bot, chat, uid, trimmed, is_hd, state,
                    )
                    .await;
                }
                state.set_awaiting(uid, mode);
                bot.send_message(chat, t(lang, "common.need_photo_text"))
                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                    .await?;
                return Ok(());
            }
            Some(AwaitMode::Sticker) => {
                return tool_handlers::start_sticker(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::Lirik) => {
                return tool_handlers::start_lirik(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::Sfx) => {
                return tool_handlers::start_sfx(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::Screenshot) => {
                let mut parts = trimmed.split_whitespace();
                let url = parts.next().unwrap_or("");
                let dev = match tiiezhu::parse_ss_device(parts.next()) {
                    Ok(d) => d,
                    Err(e) => {
                        bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                            .reply_markup(tool_handlers::page_back_kb(2, lang))
                            .await?;
                        return Ok(());
                    }
                };
                return tool_handlers::start_screenshot(bot, chat, uid, url, dev, state).await;
            }
            Some(AwaitMode::Pin) => {
                return tool_handlers::start_pin_search(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::Qr) => {
                return tool_handlers::start_qr(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::Bypass) => {
                return tool_handlers::start_bypass(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::AmPreset) => {
                return tool_handlers::start_ampreset(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::AmGen) => {
                // v35: dalam mode ini, email → kirim magic link; tautan
                // auth Firebase yang ditempel → verifikasi dengan email
                // tersimpan /amgen (bila ada; bila tidak, handler
                // menjawab no_email). Gate member+owner ada di handler.
                if tools::is_firebase_auth_link(trimmed) {
                    let email = state.peek_amgen_pending(uid);
                    return tool_handlers::start_amverif(
                        bot, chat, uid, email, trimmed, state, lang,
                    )
                    .await;
                }
                return tool_handlers::start_amgen(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::FindPreset) => {
                return tool_handlers::start_findpreset(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::StalkGame(platform)) => {
                return tool_handlers::start_stalk_game(
                    bot, chat, uid, platform, trimmed, state, lang,
                )
                .await;
            }
            Some(AwaitMode::StalkSocial(platform)) => {
                return tool_handlers::start_stalk_social(
                    bot, chat, uid, platform, trimmed, state, lang,
                )
                .await;
            }
            Some(AwaitMode::IgStory) => {
                return tool_handlers::start_ig_story(bot, chat, uid, trimmed, state, lang).await;
            }
            Some(AwaitMode::Cekid) => {
                return tool_handlers::run_cekid_lookup(bot, chat, lang, trimmed).await;
            }
            Some(AwaitMode::Canvas(kind)) => {
                return tool_handlers::start_canvas(bot, chat, uid, kind, trimmed, state).await;
            }
            Some(AwaitMode::Terabox) => {
                return tool_handlers::start_terabox(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::Facebook) => {
                return tool_handlers::start_facebook(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::Twitter) => {
                return tool_handlers::start_twitter(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::SoundCloud) => {
                return tool_handlers::start_soundcloud(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::GDrive) => {
                return tool_handlers::start_gdrive(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::Stream) => {
                return stream::start_stream(bot, chat, uid, trimmed, state).await;
            }
            // v36: jawaban teks untuk tombol menu baru.
            Some(AwaitMode::Lagu) => {
                return tool_handlers::start_lagu(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::FindCreator) => {
                return tool_handlers::start_findcreator(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::Topdf) => {
                return tool_handlers::start_topdf(
                    bot,
                    chat,
                    uid,
                    tool_handlers::TopdfSource::Text(trimmed.to_string()),
                    state,
                )
                .await;
            }
            Some(AwaitMode::CekAman) => {
                return tool_handlers::start_cekaman(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::CekAiSlop) => {
                return tool_handlers::start_cekaislop(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::GoogleSearch) => {
                return tool_handlers::start_google_search(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::ObfLua) => {
                return tool_handlers::start_obflua(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::UtilTools) => {
                return tool_handlers::start_tools(bot, chat, uid, trimmed, state).await;
            }
            Some(AwaitMode::TimpaTeks) => {
                match tool_handlers::parse_timpateks_args(trimmed, false) {
                    Ok((bg, text)) => {
                        return tool_handlers::start_timpateks(
                            bot, chat, uid, bg, None, text, state,
                        )
                        .await;
                    }
                    Err(_) => {
                        bot.send_message(chat, t(lang, "v45.timpateks_usage"))
                            .reply_markup(tool_handlers::page_back_kb(2, lang))
                            .await?;
                        return Ok(());
                    }
                }
            }
            Some(AwaitMode::Welcome) => match tool_handlers::parse_welcome_args(trimmed, false) {
                Ok((username, groupname, avatar)) => {
                    return tool_handlers::start_welcome(
                        bot, chat, uid, username, groupname, avatar, None, state,
                    )
                    .await;
                }
                Err(_) => {
                    bot.send_message(chat, t(lang, "v45.welcome_usage"))
                        .reply_markup(tool_handlers::page_back_kb(2, lang))
                        .await?;
                    return Ok(());
                }
            },
            Some(AwaitMode::AudioSticker) => {
                match tool_handlers::parse_audiosticker_args(trimmed) {
                    Ok((media, audio, pack, author)) => {
                        return tool_handlers::start_audiosticker(
                            bot, chat, uid, media, audio, pack, author, state,
                        )
                        .await;
                    }
                    Err(_) => {
                        bot.send_message(chat, t(lang, "v45.audiosticker_usage"))
                            .reply_markup(tool_handlers::page_back_kb(2, lang))
                            .await?;
                        return Ok(());
                    }
                }
            }
            Some(AwaitMode::AjukanReason) => {
                return submit_appeal(&bot, chat, &state, uid, trimmed, lang).await;
            }
            Some(AwaitMode::TempMailRestore) => {
                return tool_handlers::restore_tempmail_mailbox(
                    bot, chat, uid, trimmed, state, lang,
                )
                .await;
            }
            Some(AwaitMode::RateNote(stars)) => {
                return submit_rating(&bot, chat, &state, uid, stars, trimmed, lang).await;
            }
            Some(
                mode @ (AwaitMode::Tomp3
                | AwaitMode::VoiceFx
                | AwaitMode::CleanExif
                | AwaitMode::CekGambar),
            ) => {
                state.set_awaiting(uid, mode);
                bot.send_message(chat, t(lang, "common.need_file_text"))
                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                    .await?;
                return Ok(());
            }
            Some(AwaitMode::Upload) => {
                state.set_awaiting(uid, AwaitMode::Upload);
                bot.send_message(chat, t(lang, "common.need_file_text"))
                    .reply_markup(tool_handlers::page_back_kb(3, lang))
                    .await?;
                return Ok(());
            }
            None => {
                // v34: tautan verifikasi Firebase yang ditempel biasa (bukan
                // perintah) → verifikasi dengan email tersimpan /amgen
                // (bila ada; bila tidak, handler menjawab no_email).
                // Gate member+owner ada di handler; tautan bukan Firebase
                // jatuh ke logika lama.
                if tools::is_firebase_auth_link(trimmed) {
                    let email = state.peek_amgen_pending(uid);
                    return tool_handlers::start_amverif(
                        bot, chat, uid, email, trimmed, state, lang,
                    )
                    .await;
                }
                // v31 no. 44: tempel 2–5 link sekaligus → antre, unduh satu per satu.
                let split = guard::split_text(trimmed);
                if split.urls.len() >= 2 {
                    return queue::enqueue_links(
                        bot,
                        chat,
                        uid,
                        split.urls.into_iter().map(str::to_string).collect(),
                        state,
                    )
                    .await;
                }
                if omniget::looks_like_url(trimmed) {
                    return start_info(bot, chat, uid, trimmed, state).await;
                }
                // v70 audit: obrolan biasa di grup tidak dibalas menu.
                if !msg.chat.is_private() {
                    return Ok(());
                }
                bot.send_message(chat, t(lang, "common.no_tool_msg"))
                    .reply_markup(main_menu_kb(lang, hemat_on(&state, uid)))
                    .await?;
                return Ok(());
            }
            _ => {
                // v71: jangan diam. Mode tak terduga di chat privat dibalas
                // jujur; di grup tetap diam agar tidak spam.
                if msg.chat.is_private() {
                    bot.send_message(chat, t(lang, "common.no_tool_msg"))
                        .reply_markup(main_menu_kb(lang, hemat_on(&state, uid)))
                        .await?;
                }
                return Ok(());
            }
        }
    }

    let mut parts = text.split_whitespace();
    let Some(raw_cmd) = parts.next() else {
        return Ok(());
    };
    // v51: /cmd@botlain bukan untuk bot ini — abaikan diam-diam.
    if command_for_other_bot(raw_cmd, state.bot_username.as_deref()) {
        return Ok(());
    }
    let cmd = raw_cmd.split('@').next().unwrap_or(raw_cmd);
    let args: Vec<&str> = parts.collect();
    let rest_arg = text[raw_cmd.len()..].trim();

    // v42 no. 73: perintah privat ditolak sopan di grup (tanpa bocor info
    // member/key). Perintah unduh & perkakas publik lolos ke match di bawah.
    if !msg.chat.is_private() && PRIVATE_ONLY_COMMANDS.contains(&cmd) {
        state.clear_awaiting(uid);
        bot.send_message(chat, t(lang, "group.private_only"))
            .await?;
        return Ok(());
    }

    match cmd {
        "/start" => {
            state.clear_awaiting(uid);
            // v42 no. 73: /start di grup = sambutan grup singkat; alur privat
            // (pemilih bahasa, verifikasi, kode daftar) tidak jalan di grup.
            if !msg.chat.is_private() {
                bot.send_message(chat, t(lang, "group.welcome")).await?;
                return Ok(());
            }
            if let Some(code) = args.first().copied().and_then(parse_start_register_code) {
                let username = msg.from.as_ref().and_then(|u| u.username.clone());
                let first_name = msg.from.as_ref().map(|u| u.first_name.clone());
                return tool_handlers::start_member_register_confirm(
                    bot, chat, uid as i64, username, first_name, code, state,
                )
                .await;
            }
            // v31: pengguna baru (belum pernah memilih bahasa) melihat
            // pemilih bahasa DULU — baru setelah memilih, intro tampil
            // dalam bahasa itu. Pengguna lama langsung masuk intro.
            if !crate::lock_or_recover(&state.social).has_lang(uid) {
                bot.send_message(chat, t(lang, "lang.pick"))
                    .reply_markup(language_kb_first(lang))
                    .await?;
                return Ok(());
            }
            bot.send_message(
                chat,
                start_text(
                    lang,
                    max_mb,
                    public_mode,
                    state.config.daily_job_limit(),
                    state.bot_username.as_deref(),
                ),
            )
            .reply_markup(start_verify_kb(lang))
            .await?;
        }
        "/menu" => {
            state.clear_awaiting(uid);
            send_menu(
                &bot,
                chat,
                uid,
                max_mb,
                public_mode,
                state.bot_username.as_deref(),
                lang,
                &state,
            )
            .await?;
        }
        "/daftar" => {
            state.clear_awaiting(uid);
            if let Some(raw_code) = args.first().copied() {
                let code = parse_start_register_code(raw_code).unwrap_or(raw_code);
                let username = msg.from.as_ref().and_then(|u| u.username.clone());
                let first_name = msg.from.as_ref().map(|u| u.first_name.clone());
                return tool_handlers::start_member_register_confirm(
                    bot, chat, uid as i64, username, first_name, code, state,
                )
                .await;
            }
            return tool_handlers::start_member_daftar(bot, chat, state, lang).await;
        }
        "/help" => {
            state.clear_awaiting(uid);
            let (part1, part2) = help_text_parts(
                lang,
                max_mb,
                public_mode,
                state.config.daily_job_limit(),
                state.bot_username.as_deref(),
            );
            bot.send_message(chat, part1).await?;
            bot.send_message(chat, part2)
                .reply_markup(back_kb(lang))
                .await?;
        }
        "/info" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return start_info(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Info);
                prompt_for_input(&bot, chat, AwaitMode::Info, lang).await?;
            }
        },
        "/dl" => match args.first().copied() {
            None => {
                state.set_awaiting(uid, AwaitMode::Download);
                prompt_for_input(&bot, chat, AwaitMode::Download, lang).await?;
            }
            Some(url) => {
                state.clear_awaiting(uid);
                match parse_quality(args.get(1).copied(), lang) {
                    Ok(req) => return start_dl(bot, chat, uid, url, req, state).await,
                    Err(hint) => {
                        bot.send_message(chat, hint)
                            .reply_markup(back_kb(lang))
                            .await?;
                    }
                }
            }
        },
        "/foto" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return start_photo(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Photo);
                prompt_for_input(&bot, chat, AwaitMode::Photo, lang).await?;
            }
        },
        "/capcut" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                let audio_only = args
                    .get(1)
                    .is_some_and(|a| matches!(a.to_ascii_lowercase().as_str(), "audio" | "mp3"));
                return start_capcut(bot, chat, uid, url, audio_only, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::CapCut);
                prompt_for_input(&bot, chat, AwaitMode::CapCut, lang).await?;
            }
        },
        "/mediafire" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return start_mediafire_info(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::MediaFire);
                prompt_for_input(&bot, chat, AwaitMode::MediaFire, lang).await?;
            }
        },
        "/spotify" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return start_music(bot, chat, uid, url, MusicSource::Spotify, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Spotify);
                prompt_for_input(&bot, chat, AwaitMode::Spotify, lang).await?;
            }
        },
        "/apple" | "/applemusic" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return start_music(bot, chat, uid, url, MusicSource::AppleMusic, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::AppleMusic);
                prompt_for_input(&bot, chat, AwaitMode::AppleMusic, lang).await?;
            }
        },
        "/play" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Play);
                prompt_for_input(&bot, chat, AwaitMode::Play, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_play(bot, chat, uid, rest_arg, None, state).await;
            }
        }
        "/cari" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Cari);
                prompt_for_input(&bot, chat, AwaitMode::Cari, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_cari(bot, chat, uid, rest_arg, state, lang).await;
            }
        }
        "/playlist" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_playlist(bot, chat, uid, url, state, lang).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Playlist);
                prompt_for_input(&bot, chat, AwaitMode::Playlist, lang).await?;
            }
        },
        "/removebg" => {
            if let Some(url) = args
                .first()
                .copied()
                .filter(|a| a.starts_with("http://") || a.starts_with("https://"))
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_v131_image_url_tool(bot, chat, uid, url, false, state)
                    .await;
            }
            if let Some((fid, fsz, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_image_file)
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_image_tool(
                    bot,
                    chat,
                    uid,
                    fid,
                    fsz,
                    ext,
                    ImageToolKind::RemoveBg,
                    state,
                )
                .await;
            }
            state.set_awaiting(uid, AwaitMode::RemoveBg);
            prompt_for_input(&bot, chat, AwaitMode::RemoveBg, lang).await?;
        }
        "/hd" => {
            if let Some(url) = args
                .iter()
                .copied()
                .find(|a| a.starts_with("http://") || a.starts_with("https://"))
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_v131_image_url_tool(bot, chat, uid, url, true, state)
                    .await;
            }
            match parse_hd_resolution(args.first().copied(), lang) {
                Ok(res) => {
                    if let Some((fid, fsz, ext)) = msg
                        .reply_to_message()
                        .and_then(tool_handlers::extract_image_file)
                    {
                        state.clear_awaiting(uid);
                        let _ = res;
                        return tool_handlers::show_hd_choice(bot, chat, uid, fid, fsz, ext, state)
                            .await;
                    }
                    let mode = AwaitMode::Hd(res);
                    state.set_awaiting(uid, mode.clone());
                    prompt_for_input(&bot, chat, mode, lang).await?;
                }
                Err(hint) => {
                    bot.send_message(chat, hint)
                        .reply_markup(tool_handlers::page_back_kb(2, lang))
                        .await?;
                }
            }
        }
        // v31 no. 48: kompres file media (balas ke file).
        "/compress" => {
            if let Some((fid, fsz, fname, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_upload_file)
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_media_tool(
                    bot,
                    chat,
                    uid,
                    fid,
                    fsz,
                    fname,
                    ext,
                    tool_handlers::MediaToolKind::Compress,
                    state,
                )
                .await;
            }
            bot.send_message(
                chat,
                tf(lang, "media.need_file", &[t(lang, "media.label_compress")]),
            )
            .reply_markup(back_kb(lang))
            .await?;
        }
        // v31 no. 49: potong audio/video (balas ke media + waktu).
        "/potong" => {
            state.clear_awaiting(uid);
            let Some(start_raw) = args.first().copied() else {
                bot.send_message(chat, t(lang, "media.trim_usage"))
                    .reply_markup(back_kb(lang))
                    .await?;
                return Ok(());
            };
            let Some(start) = tool_handlers::parse_time_secs(start_raw) else {
                bot.send_message(chat, t(lang, "media.trim_invalid"))
                    .reply_markup(back_kb(lang))
                    .await?;
                return Ok(());
            };
            let mut end = None;
            if let Some(end_raw) = args.get(1).copied() {
                match tool_handlers::parse_time_secs(end_raw) {
                    Some(v) => end = Some(v),
                    None => {
                        bot.send_message(chat, t(lang, "media.trim_invalid"))
                            .reply_markup(back_kb(lang))
                            .await?;
                        return Ok(());
                    }
                }
            }
            if start > 86400.0 || end.is_some_and(|e| e > 86400.0) {
                bot.send_message(chat, t(lang, "media.trim_too_long"))
                    .reply_markup(back_kb(lang))
                    .await?;
                return Ok(());
            }
            if let Some(e) = end {
                if e <= start {
                    bot.send_message(chat, t(lang, "media.trim_range"))
                        .reply_markup(back_kb(lang))
                        .await?;
                    return Ok(());
                }
            }
            if let Some((fid, fsz, fname, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_upload_file)
            {
                return tool_handlers::start_media_tool(
                    bot,
                    chat,
                    uid,
                    fid,
                    fsz,
                    fname,
                    ext,
                    tool_handlers::MediaToolKind::Trim {
                        start_secs: start,
                        end_secs: end,
                    },
                    state,
                )
                .await;
            }
            bot.send_message(
                chat,
                tf(lang, "media.need_file", &[t(lang, "media.label_trim")]),
            )
            .reply_markup(back_kb(lang))
            .await?;
        }
        // v36: video/file → MP3 (balas ke media).
        "/tomp3" => {
            if let Some((fid, fsz, fname, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_upload_file)
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_media_tool(
                    bot,
                    chat,
                    uid,
                    fid,
                    fsz,
                    fname,
                    ext,
                    tool_handlers::MediaToolKind::ToMp3,
                    state,
                )
                .await;
            }
            state.set_awaiting(uid, AwaitMode::Tomp3);
            prompt_for_input(&bot, chat, AwaitMode::Tomp3, lang).await?;
        }
        // v36: ubah pitch/kecepatan rekaman suara (balas ke suara/audio).
        "/voicefx" => {
            if let Some((fid, fsz, fname, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_voice_file)
            {
                state.clear_awaiting(uid);
                match tool_handlers::parse_voicefx_effect(args.first().copied()) {
                    Some(effect) => {
                        return tool_handlers::start_media_tool(
                            bot,
                            chat,
                            uid,
                            fid,
                            fsz,
                            fname,
                            ext,
                            tool_handlers::MediaToolKind::VoiceFx { effect },
                            state,
                        )
                        .await;
                    }
                    None => {
                        let id = state.put_voicefx(fid, fsz, fname, ext, uid);
                        bot.send_message(chat, t(lang, "media.voicefx_pick"))
                            .reply_markup(tool_handlers::voicefx_picker_kb(lang, &id))
                            .await?;
                        return Ok(());
                    }
                }
            }
            state.set_awaiting(uid, AwaitMode::VoiceFx);
            prompt_for_input(&bot, chat, AwaitMode::VoiceFx, lang).await?;
        }
        // v36: hapus metadata EXIF foto (balas ke foto).
        "/cleanexif" => {
            if let Some((fid, fsz, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_image_file)
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_media_tool(
                    bot,
                    chat,
                    uid,
                    fid,
                    fsz,
                    format!("photo.{ext}"),
                    ext,
                    tool_handlers::MediaToolKind::CleanExif,
                    state,
                )
                .await;
            }
            state.set_awaiting(uid, AwaitMode::CleanExif);
            prompt_for_input(&bot, chat, AwaitMode::CleanExif, lang).await?;
        }
        // v36: paket lagu lengkap — MP3 + cover + lirik.
        "/lagu" => match args.first().copied() {
            Some(_) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_lagu(bot, chat, uid, rest_arg, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Lagu);
                prompt_for_input(&bot, chat, AwaitMode::Lagu, lang).await?;
            }
        },
        // v36: cari preset AM dari kreator (disaring dari field author).
        "/findcreator" => match args.first().copied() {
            Some(_) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_findcreator(bot, chat, uid, rest_arg, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::FindCreator);
                prompt_for_input(&bot, chat, AwaitMode::FindCreator, lang).await?;
            }
        },
        // v36: foto/teks → PDF.
        "/topdf" => {
            if let Some((fid, fsz, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_image_file)
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_topdf(
                    bot,
                    chat,
                    uid,
                    tool_handlers::TopdfSource::Photo(fid, fsz, ext),
                    state,
                )
                .await;
            }
            if let Some(replied_text) = msg.reply_to_message().and_then(|m| m.text()) {
                state.clear_awaiting(uid);
                return tool_handlers::start_topdf(
                    bot,
                    chat,
                    uid,
                    tool_handlers::TopdfSource::Text(replied_text.to_string()),
                    state,
                )
                .await;
            }
            if !rest_arg.is_empty() {
                state.clear_awaiting(uid);
                return tool_handlers::start_topdf(
                    bot,
                    chat,
                    uid,
                    tool_handlers::TopdfSource::Text(rest_arg.to_string()),
                    state,
                )
                .await;
            }
            state.set_awaiting(uid, AwaitMode::Topdf);
            prompt_for_input(&bot, chat, AwaitMode::Topdf, lang).await?;
        }
        // v36: cari sumber gambar (reverse image search).
        "/cekgambar" => {
            if let Some((fid, fsz, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_image_file)
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_cekgambar(bot, chat, uid, fid, fsz, ext, state).await;
            }
            state.set_awaiting(uid, AwaitMode::CekGambar);
            prompt_for_input(&bot, chat, AwaitMode::CekGambar, lang).await?;
        }
        // v36: cek keamanan link.
        "/cekaman" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_cekaman(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::CekAman);
                prompt_for_input(&bot, chat, AwaitMode::CekAman, lang).await?;
            }
        },
        // v45: 6 perintah baru (API v1.31).
        "/cekaislop" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_cekaislop(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::CekAiSlop);
                prompt_for_input(&bot, chat, AwaitMode::CekAiSlop, lang).await?;
            }
        },
        "/google" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::GoogleSearch);
                prompt_for_input(&bot, chat, AwaitMode::GoogleSearch, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_google_search(bot, chat, uid, rest_arg, state).await;
            }
        }
        "/obflua" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_obflua(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::ObfLua);
                prompt_for_input(&bot, chat, AwaitMode::ObfLua, lang).await?;
            }
        },
        "/tools" => {
            state.clear_awaiting(uid);
            return tool_handlers::start_tools(bot, chat, uid, rest_arg, state).await;
        }
        "/timpateks" => {
            let reply_photo = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_image_file);
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::TimpaTeks);
                prompt_for_input(&bot, chat, AwaitMode::TimpaTeks, lang).await?;
            } else {
                match tool_handlers::parse_timpateks_args(rest_arg, reply_photo.is_some()) {
                    Ok((bg, text)) => {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_timpateks(
                            bot,
                            chat,
                            uid,
                            bg,
                            reply_photo,
                            text,
                            state,
                        )
                        .await;
                    }
                    Err(_) => {
                        bot.send_message(chat, t(lang, "v45.timpateks_usage"))
                            .reply_markup(tool_handlers::page_back_kb(2, lang))
                            .await?;
                    }
                }
            }
        }
        "/welcome" => {
            let reply_photo = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_image_file);
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Welcome);
                prompt_for_input(&bot, chat, AwaitMode::Welcome, lang).await?;
            } else {
                match tool_handlers::parse_welcome_args(rest_arg, reply_photo.is_some()) {
                    Ok((username, groupname, avatar)) => {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_welcome(
                            bot,
                            chat,
                            uid,
                            username,
                            groupname,
                            avatar,
                            reply_photo,
                            state,
                        )
                        .await;
                    }
                    Err(_) => {
                        bot.send_message(chat, t(lang, "v45.welcome_usage"))
                            .reply_markup(tool_handlers::page_back_kb(2, lang))
                            .await?;
                    }
                }
            }
        }
        "/audiosticker" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::AudioSticker);
                prompt_for_input(&bot, chat, AwaitMode::AudioSticker, lang).await?;
            } else {
                match tool_handlers::parse_audiosticker_args(rest_arg) {
                    Ok((media, audio, pack, author)) => {
                        state.clear_awaiting(uid);
                        return tool_handlers::start_audiosticker(
                            bot, chat, uid, media, audio, pack, author, state,
                        )
                        .await;
                    }
                    Err(_) => {
                        bot.send_message(chat, t(lang, "v45.audiosticker_usage"))
                            .reply_markup(tool_handlers::page_back_kb(2, lang))
                            .await?;
                    }
                }
            }
        }
        // v36: latensi API + uptime bot.
        "/ping" => {
            state.clear_awaiting(uid);
            send_ping(&bot, chat, &state, lang).await?;
        }
        // v41: kartu identitas bot (tanpa info api-key apa pun).
        "/botinfo" => {
            state.clear_awaiting(uid);
            send_botinfo(&bot, chat, &state, lang).await?;
        }
        // v41: temp mail — mailbox sekali pakai (API no. 132-134).
        "/tempmail" => {
            state.clear_awaiting(uid);
            tool_handlers::handle_tempmail(bot, chat, uid, &args, state, lang).await?;
        }
        // v42 no. 85: kirim hasil unduhan ke channel/grup sendiri.
        // Privat-only (lihat PRIVATE_ONLY_COMMANDS): pengaturan tujuan
        // tidak boleh dibuka di grup.
        "/saluran" => {
            state.clear_awaiting(uid);
            tool_handlers::handle_saluran(bot, chat, uid, &args, state, lang).await?;
        }
        // v47/v48: cari username / nama grup / nama channel dari ID numerik Telegram
        // lewat Bot API langsung (getChat) — publik, tanpa kuota/key, DM & grup.
        "/cekid" => {
            state.clear_awaiting(uid);
            tool_handlers::run_cekid_lookup(bot, chat, lang, rest_arg).await?;
        }
        // v36: mode hemat — /info & /dl otomatis 360p.
        "/hemat" => {
            state.clear_awaiting(uid);
            let now_on = toggle_hemat(&state, uid);
            bot.send_message(
                chat,
                t(
                    lang,
                    if now_on {
                        "tool.hemat_on"
                    } else {
                        "tool.hemat_off"
                    },
                ),
            )
            .await?;
        }
        // v36: kartu ajakan bagikan bot.
        "/share" => {
            state.clear_awaiting(uid);
            let link = share_link(&state);
            bot.send_message(chat, tf(lang, "tool.share_text", &[&link]))
                .await?;
        }
        // v36: beri rating 1..5 (+ catatan opsional); v43: tanpa argumen
        // → tombol bintang 1–5; `/rate <n> [catatan]` tetap jalan.
        "/rate" => {
            state.clear_awaiting(uid);
            match args.first().copied() {
                None => {
                    send_rate_picker(&bot, chat, lang).await?;
                }
                Some(a) => match a.parse::<u8>() {
                    Ok(stars) if (1..=5).contains(&stars) => {
                        let note = rest_arg
                            .split_whitespace()
                            .skip(1)
                            .collect::<Vec<_>>()
                            .join(" ");
                        submit_rating(&bot, chat, &state, uid, stars, &note, lang).await?;
                    }
                    _ => {
                        bot.send_message(chat, t(lang, "tool.rate_usage"))
                            .reply_markup(back_kb(lang))
                            .await?;
                    }
                },
            }
        }
        // v36 (owner): statistik rating — rata-rata + jumlah, tanpa nama.
        "/ratingstats" => {
            state.clear_awaiting(uid);
            if !state.config.is_admin(uid) {
                bot.send_message(chat, t(lang, "tool.ratingstats_denied"))
                    .await?;
            } else {
                let (count, avg) = crate::lock_or_recover(&state.social).rating_stats();
                if count == 0 {
                    bot.send_message(chat, t(lang, "tool.ratingstats_empty"))
                        .await?;
                } else {
                    bot.send_message(
                        chat,
                        tf(
                            lang,
                            "tool.ratingstats_text",
                            &[&format!("{avg:.1}"), &count.to_string()],
                        ),
                    )
                    .await?;
                }
            }
        }
        // v36: versi + changelog.
        "/update" => {
            state.clear_awaiting(uid);
            bot.send_message(chat, tf(lang, "tool.update_text", &[BOT_VERSION]))
                .await?;
        }
        // v36: hitung mundur reset kuota harian 00.00 WIB.
        "/reset" => {
            state.clear_awaiting(uid);
            send_reset(&bot, chat, &state, uid, lang).await?;
        }
        // v36: apakah diri sendiri diblokir (via endpoint sesi anggota).
        "/cekblokir" => {
            state.clear_awaiting(uid);
            let text = check_block_status(&state, uid).await;
            bot.send_message(chat, text).await?;
        }
        // v36: ajukan buka blokir (maks 1/hari) — diteruskan ke owner.
        "/ajukan" => {
            state.clear_awaiting(uid);
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::AjukanReason);
                prompt_for_input(&bot, chat, AwaitMode::AjukanReason, lang).await?;
            } else {
                submit_appeal(&bot, chat, &state, uid, rest_arg, lang).await?;
            }
        }
        // v31: HD Video Cepat — Lanczos + denoise + sharpen (BUKAN AI).
        "/hdvideo" => {
            if let Some((fid, fsz, fname, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_upload_file)
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_media_tool(
                    bot,
                    chat,
                    uid,
                    fid,
                    fsz,
                    fname,
                    ext,
                    tool_handlers::MediaToolKind::HdVideo,
                    state,
                )
                .await;
            }
            bot.send_message(
                chat,
                tf(lang, "media.need_file", &[t(lang, "media.label_hdvideo")]),
            )
            .reply_markup(back_kb(lang))
            .await?;
        }
        // v32 no. 70: konversi gambar (balas ke foto).
        "/convert" => match parse_convert_cmd(args.first().copied(), args.get(1).copied(), lang) {
            Ok(kind) => {
                if let Some((fid, fsz, fname, ext)) = msg
                    .reply_to_message()
                    .and_then(tool_handlers::extract_upload_file)
                {
                    state.clear_awaiting(uid);
                    return tool_handlers::start_media_tool(
                        bot, chat, uid, fid, fsz, fname, ext, kind, state,
                    )
                    .await;
                }
                bot.send_message(
                    chat,
                    tf(lang, "media.need_file", &[t(lang, "media.label_convert")]),
                )
                .reply_markup(back_kb(lang))
                .await?;
            }
            Err(hint) => {
                bot.send_message(chat, hint)
                    .reply_markup(back_kb(lang))
                    .await?;
            }
        },
        "/sticker" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_sticker(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Sticker);
                prompt_for_input(&bot, chat, AwaitMode::Sticker, lang).await?;
            }
        },
        "/lirik" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Lirik);
                prompt_for_input(&bot, chat, AwaitMode::Lirik, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_lirik(bot, chat, uid, rest_arg, state, lang).await;
            }
        }
        "/sfx" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Sfx);
                prompt_for_input(&bot, chat, AwaitMode::Sfx, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_sfx(bot, chat, uid, rest_arg, state, lang).await;
            }
        }
        "/ss" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                match tiiezhu::parse_ss_device(args.get(1).copied()) {
                    Ok(dev) => {
                        return tool_handlers::start_screenshot(bot, chat, uid, url, dev, state)
                            .await;
                    }
                    Err(e) => {
                        bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                            .reply_markup(tool_handlers::page_back_kb(2, lang))
                            .await?;
                    }
                }
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Screenshot);
                prompt_for_input(&bot, chat, AwaitMode::Screenshot, lang).await?;
            }
        },
        "/pin" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Pin);
                prompt_for_input(&bot, chat, AwaitMode::Pin, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_pin_search(bot, chat, uid, rest_arg, state).await;
            }
        }
        "/qr" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Qr);
                prompt_for_input(&bot, chat, AwaitMode::Qr, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_qr(bot, chat, uid, rest_arg, state, lang).await;
            }
        }
        "/bypass" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_bypass(bot, chat, uid, url, state, lang).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Bypass);
                prompt_for_input(&bot, chat, AwaitMode::Bypass, lang).await?;
            }
        },
        "/ampreset" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_ampreset(bot, chat, uid, url, state, lang).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::AmPreset);
                prompt_for_input(&bot, chat, AwaitMode::AmPreset, lang).await?;
            }
        },
        // v34: AM Generator (member & owner, lewat Tiiezhu API sendiri).
        "/amgen" => match args.first().copied() {
            Some(email) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_amgen(bot, chat, uid, email, state, lang).await;
            }
            None => {
                bot.send_message(chat, t(lang, "tool.amgen_usage"))
                    .reply_markup(tool_handlers::page_back_kb(2, lang))
                    .await?;
            }
        },
        "/amverif" => {
            state.clear_awaiting(uid);
            match args.as_slice() {
                [] => {
                    bot.send_message(chat, t(lang, "tool.amverif_usage"))
                        .reply_markup(tool_handlers::page_back_kb(2, lang))
                        .await?;
                }
                [link] => {
                    return tool_handlers::start_amverif(bot, chat, uid, None, link, state, lang)
                        .await;
                }
                [email, link, ..] => {
                    return tool_handlers::start_amverif(
                        bot,
                        chat,
                        uid,
                        Some((*email).to_string()),
                        link,
                        state,
                        lang,
                    )
                    .await;
                }
            }
        }
        "/findpreset" | "/amfind" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::FindPreset);
                prompt_for_input(&bot, chat, AwaitMode::FindPreset, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_findpreset(bot, chat, uid, rest_arg, state, lang)
                    .await;
            }
        }
        "/stalkgame" => {
            state.clear_awaiting(uid);
            match args.first().copied() {
                None => {
                    bot.send_message(chat, t(lang, "tool.stalk_game_picker"))
                        .reply_markup(tool_handlers::stalk_game_picker_kb(lang))
                        .await?;
                }
                Some(g) => match GamePlatform::parse(g) {
                    Ok(platform) => {
                        let input = rest_arg[g.len()..].trim();
                        if input.is_empty() {
                            state.set_awaiting(uid, AwaitMode::StalkGame(platform));
                            prompt_for_input(&bot, chat, AwaitMode::StalkGame(platform), lang)
                                .await?;
                        } else {
                            return tool_handlers::start_stalk_game(
                                bot, chat, uid, platform, input, state, lang,
                            )
                            .await;
                        }
                    }
                    Err(e) => {
                        bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                            .reply_markup(tool_handlers::stalk_game_picker_kb(lang))
                            .await?;
                    }
                },
            }
        }
        "/ff" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::StalkGame(GamePlatform::FreeFire));
                prompt_for_input(
                    &bot,
                    chat,
                    AwaitMode::StalkGame(GamePlatform::FreeFire),
                    lang,
                )
                .await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_stalk_game(
                    bot,
                    chat,
                    uid,
                    GamePlatform::FreeFire,
                    rest_arg,
                    state,
                    lang,
                )
                .await;
            }
        }
        "/ml" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::StalkGame(GamePlatform::MobileLegends));
                prompt_for_input(
                    &bot,
                    chat,
                    AwaitMode::StalkGame(GamePlatform::MobileLegends),
                    lang,
                )
                .await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_stalk_game(
                    bot,
                    chat,
                    uid,
                    GamePlatform::MobileLegends,
                    rest_arg,
                    state,
                    lang,
                )
                .await;
            }
        }
        "/roblox" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::StalkGame(GamePlatform::Roblox));
                prompt_for_input(&bot, chat, AwaitMode::StalkGame(GamePlatform::Roblox), lang)
                    .await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_stalk_game(
                    bot,
                    chat,
                    uid,
                    GamePlatform::Roblox,
                    rest_arg,
                    state,
                    lang,
                )
                .await;
            }
        }
        // v44: Genshin Impact + Honkai: Star Rail (API v1.30 no. 184/185).
        "/genshin" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::StalkGame(GamePlatform::Genshin));
                prompt_for_input(
                    &bot,
                    chat,
                    AwaitMode::StalkGame(GamePlatform::Genshin),
                    lang,
                )
                .await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_stalk_game(
                    bot,
                    chat,
                    uid,
                    GamePlatform::Genshin,
                    rest_arg,
                    state,
                    lang,
                )
                .await;
            }
        }
        "/hsr" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::StalkGame(GamePlatform::Hsr));
                prompt_for_input(&bot, chat, AwaitMode::StalkGame(GamePlatform::Hsr), lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_stalk_game(
                    bot,
                    chat,
                    uid,
                    GamePlatform::Hsr,
                    rest_arg,
                    state,
                    lang,
                )
                .await;
            }
        }
        "/stalk" => {
            state.clear_awaiting(uid);
            match args.first().copied() {
                None => {
                    bot.send_message(chat, t(lang, "tool.stalk_picker"))
                        .reply_markup(tool_handlers::stalk_social_picker_kb(lang))
                        .await?;
                }
                Some(p) if p.eq_ignore_ascii_case("game") => {
                    let after_game = rest_arg[p.len()..].trim();
                    let mut gparts = after_game.split_whitespace();
                    match gparts.next() {
                        None => {
                            bot.send_message(chat, t(lang, "tool.stalk_game_picker"))
                                .reply_markup(tool_handlers::stalk_game_picker_kb(lang))
                                .await?;
                        }
                        Some(g) => match GamePlatform::parse(g) {
                            Ok(platform) => {
                                let input = after_game[g.len()..].trim();
                                if input.is_empty() {
                                    state.set_awaiting(uid, AwaitMode::StalkGame(platform));
                                    prompt_for_input(
                                        &bot,
                                        chat,
                                        AwaitMode::StalkGame(platform),
                                        lang,
                                    )
                                    .await?;
                                } else {
                                    return tool_handlers::start_stalk_game(
                                        bot, chat, uid, platform, input, state, lang,
                                    )
                                    .await;
                                }
                            }
                            Err(e) => {
                                bot.send_message(
                                    chat,
                                    format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)),
                                )
                                .reply_markup(tool_handlers::stalk_game_picker_kb(lang))
                                .await?;
                            }
                        },
                    }
                }
                Some(p) => match SocialPlatform::parse(p) {
                    Ok(platform) => {
                        let input = rest_arg[p.len()..].trim();
                        if input.is_empty() {
                            state.set_awaiting(uid, AwaitMode::StalkSocial(platform));
                            prompt_for_input(&bot, chat, AwaitMode::StalkSocial(platform), lang)
                                .await?;
                        } else {
                            return tool_handlers::start_stalk_social(
                                bot, chat, uid, platform, input, state, lang,
                            )
                            .await;
                        }
                    }
                    Err(e) => {
                        bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                            .reply_markup(tool_handlers::stalk_social_picker_kb(lang))
                            .await?;
                    }
                },
            }
        }
        "/stalkdiscord" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::StalkSocial(SocialPlatform::Discord));
                prompt_for_input(
                    &bot,
                    chat,
                    AwaitMode::StalkSocial(SocialPlatform::Discord),
                    lang,
                )
                .await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_stalk_social(
                    bot,
                    chat,
                    uid,
                    SocialPlatform::Discord,
                    rest_arg,
                    state,
                    lang,
                )
                .await;
            }
        }
        "/igstory" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::IgStory);
                prompt_for_input(&bot, chat, AwaitMode::IgStory, lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_ig_story(bot, chat, uid, rest_arg, state, lang).await;
            }
        }
        "/canvas" => {
            state.clear_awaiting(uid);
            match args.first().copied() {
                None => {
                    bot.send_message(chat, t(lang, "tool.canvas_picker"))
                        .reply_markup(tool_handlers::canvas_picker_kb(lang))
                        .await?;
                }
                Some(k) => match CanvasKind::parse(k) {
                    Ok(kind) => {
                        let input = rest_arg[k.len()..].trim();
                        if input.is_empty() {
                            state.set_awaiting(uid, AwaitMode::Canvas(kind));
                            prompt_for_input(&bot, chat, AwaitMode::Canvas(kind), lang).await?;
                        } else {
                            return tool_handlers::start_canvas(bot, chat, uid, kind, input, state)
                                .await;
                        }
                    }
                    Err(e) => {
                        bot.send_message(chat, format!("⚠️ {e}", e = crate::errsafe::safe_err(&e)))
                            .reply_markup(tool_handlers::canvas_picker_kb(lang))
                            .await?;
                    }
                },
            }
        }
        "/brat" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Canvas(CanvasKind::Brat));
                prompt_for_input(&bot, chat, AwaitMode::Canvas(CanvasKind::Brat), lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_canvas(
                    bot,
                    chat,
                    uid,
                    CanvasKind::Brat,
                    rest_arg,
                    state,
                )
                .await;
            }
        }
        "/bratvid" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Canvas(CanvasKind::BratVid));
                prompt_for_input(&bot, chat, AwaitMode::Canvas(CanvasKind::BratVid), lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_canvas(
                    bot,
                    chat,
                    uid,
                    CanvasKind::BratVid,
                    rest_arg,
                    state,
                )
                .await;
            }
        }
        "/iqc" => {
            if rest_arg.is_empty() {
                state.set_awaiting(uid, AwaitMode::Canvas(CanvasKind::Iqc));
                prompt_for_input(&bot, chat, AwaitMode::Canvas(CanvasKind::Iqc), lang).await?;
            } else {
                state.clear_awaiting(uid);
                return tool_handlers::start_canvas(
                    bot,
                    chat,
                    uid,
                    CanvasKind::Iqc,
                    rest_arg,
                    state,
                )
                .await;
            }
        }
        "/terabox" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_terabox(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Terabox);
                prompt_for_input(&bot, chat, AwaitMode::Terabox, lang).await?;
            }
        },
        "/facebook" | "/fb" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_facebook(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Facebook);
                prompt_for_input(&bot, chat, AwaitMode::Facebook, lang).await?;
            }
        },
        "/twitter" | "/x" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_twitter(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Twitter);
                prompt_for_input(&bot, chat, AwaitMode::Twitter, lang).await?;
            }
        },
        "/soundcloud" | "/sc" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_soundcloud(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::SoundCloud);
                prompt_for_input(&bot, chat, AwaitMode::SoundCloud, lang).await?;
            }
        },
        "/gdrive" | "/drive" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return tool_handlers::start_gdrive(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::GDrive);
                prompt_for_input(&bot, chat, AwaitMode::GDrive, lang).await?;
            }
        },
        "/stream" => match args.first().copied() {
            Some(url) => {
                state.clear_awaiting(uid);
                return stream::start_stream(bot, chat, uid, url, state).await;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::Stream);
                prompt_for_input(&bot, chat, AwaitMode::Stream, lang).await?;
            }
        },
        "/upload" => {
            if let Some((fid, fsz, fname, ext)) = msg
                .reply_to_message()
                .and_then(tool_handlers::extract_upload_file)
            {
                state.clear_awaiting(uid);
                return tool_handlers::start_file_upload(
                    bot, chat, uid, fid, fsz, fname, ext, state,
                )
                .await;
            }
            state.set_awaiting(uid, AwaitMode::Upload);
            prompt_for_input(&bot, chat, AwaitMode::Upload, lang).await?;
        }
        "/language" => {
            state.clear_awaiting(uid);
            bot.send_message(chat, t(lang, "lang.pick"))
                .reply_markup(language_kb(lang))
                .await?;
        }
        "/privacy" => {
            state.clear_awaiting(uid);
            bot.send_message(chat, t(lang, "privacy.text"))
                .reply_markup(back_kb(lang))
                .await?;
        }
        // v32 no. 71: mode maintenance (owner-only).
        "/maintenance" => {
            state.clear_awaiting(uid);
            if !state.config.is_admin(uid) {
                bot.send_message(chat, t(lang, "maint.not_owner"))
                    .reply_markup(back_kb(lang))
                    .await?;
                return Ok(());
            }
            if rest_arg.is_empty() {
                bot.send_message(chat, t(lang, "maint.usage"))
                    .reply_markup(back_kb(lang))
                    .await?;
            } else if rest_arg.eq_ignore_ascii_case("off") {
                state.set_maintenance(false, String::new());
                bot.send_message(chat, t(lang, "maint.off"))
                    .reply_markup(back_kb(lang))
                    .await?;
            } else {
                let message = rest_arg.to_string();
                state.set_maintenance(true, message.clone());
                bot.send_message(chat, tf(lang, "maint.on", &[&message]))
                    .reply_markup(back_kb(lang))
                    .await?;
            }
        }
        "/status" => {
            state.clear_awaiting(uid);
            send_status_animated(&bot, chat, &state, uid, lang, None).await?;
        }
        "/keluar" => {
            // v37 no. 165: cabut sesi Member di bot ini (token sesi ini saja),
            // buang cache lokal, arahkan ke /daftar bila mau masuk lagi.
            state.clear_awaiting(uid);
            return member_ui::logout_current_session(&bot, chat, uid, &state).await;
        }
        "/email" => {
            return member_ui::cmd_email(&bot, chat, uid, rest_arg, &state).await;
        }
        "/minta" => {
            state.clear_awaiting(uid);
            // v31: Member API memakai Panel Anggota — alur lokal hanya untuk Guest.
            if member_ui::is_api_member(&state, uid) {
                return member_ui::send_member_redirect(&bot, chat, uid, &state).await;
            }
            return social_ui::cmd_minta(bot, chat, uid, state).await;
        }
        "/redeem" => {
            state.clear_awaiting(uid);
            // v31: Member API memakai Panel Anggota; pengecualian: kode lama
            // FT-... tetap ditukar lewat sistem lokal sampai habis/dinonaktifkan.
            let code = args.first().copied().unwrap_or("");
            if member_ui::is_api_member(&state, uid)
                && !code.to_ascii_uppercase().starts_with("FT-")
            {
                return member_ui::send_member_redirect(&bot, chat, uid, &state).await;
            }
            return social_ui::cmd_redeem(bot, chat, uid, args.first().copied(), state).await;
        }
        "/lapor" => {
            state.clear_awaiting(uid);
            // v31: Member API memakai Panel Anggota — alur lokal hanya untuk Guest.
            if member_ui::is_api_member(&state, uid) {
                return member_ui::send_member_redirect(&bot, chat, uid, &state).await;
            }
            return social_ui::cmd_lapor(bot, chat, uid, state).await;
        }
        // v31 no. 51: data saya — berlaku untuk Guest & Member (data lokal bot).
        "/mydata" => {
            state.clear_awaiting(uid);
            return social_ui::cmd_mydata(bot, chat, uid, state).await;
        }
        "/deletedata" => {
            state.clear_awaiting(uid);
            return social_ui::cmd_deletedata(bot, chat, uid, state).await;
        }
        "/cancel" => {
            state.clear_awaiting(uid);
            match args.first() {
                Some(raw) => match raw.trim_start_matches('#').parse::<u64>() {
                    Ok(id) => {
                        bot.send_message(chat, cancel_msg(&state, uid, Some(id), lang))
                            .reply_markup(back_kb(lang))
                            .await?;
                    }
                    Err(_) => {
                        bot.send_message(chat, t(lang, "common.cancel_bad_id"))
                            .reply_markup(back_kb(lang))
                            .await?;
                    }
                },
                None => {
                    let (text, kb) = cancel_list(&state, uid, lang);
                    bot.send_message(chat, text).reply_markup(kb).await?;
                }
            }
        }
        _ => {
            bot.send_message(chat, t(lang, "common.unknown_cmd"))
                .reply_markup(main_menu_kb(lang, hemat_on(&state, uid)))
                .await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditErrorAction {
    IgnoreNotModified,
    SendFreshMessage,
}

fn classify_edit_error(err_msg: &str) -> EditErrorAction {
    let lower = err_msg.to_ascii_lowercase();
    if lower.contains("message is not modified") || lower.contains("messagenotmodified") {
        EditErrorAction::IgnoreNotModified
    } else {
        EditErrorAction::SendFreshMessage
    }
}

fn unknown_callback_notice(lang: Lang) -> &'static str {
    t(lang, "common.unknown_button")
}

async fn answer_callback_safe(
    bot: &Bot,
    qid: teloxide::types::CallbackQueryId,
    text: Option<&str>,
    show_alert: bool,
) {
    let mut req = bot.answer_callback_query(qid);
    if let Some(t) = text {
        req = req.text(t);
    }
    if show_alert {
        req = req.show_alert(true);
    }
    if let Err(e) = req.await {
        tracing::debug!(
            error = %errsafe::safe_err(&e),
            "answer_callback_query gagal (diabaikan secara defensif)"
        );
    }
}

async fn edit_or_send_menu(
    bot: &Bot,
    chat: ChatId,
    msg_id: MessageId,
    text: String,
    kb: InlineKeyboardMarkup,
) {
    match bot
        .edit_message_text(chat, msg_id, text.clone())
        .reply_markup(kb.clone())
        .await
    {
        Ok(_) => {}
        Err(e) => {
            let err_str = e.to_string();
            match classify_edit_error(&err_str) {
                EditErrorAction::IgnoreNotModified => {
                    tracing::debug!("edit_message_text: message is not modified (diabaikan)");
                }
                EditErrorAction::SendFreshMessage => {
                    tracing::debug!(
                        error = %errsafe::safe_err(&e),
                        "edit_message_text gagal (mis. pesan foto/lama), mengirim pesan menu baru"
                    );
                    let _ = bot.send_message(chat, text).reply_markup(kb).await;
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CallbackRoute<'a> {
    VerifyRun,
    MenuPage(u8),
    /// Halaman grup Menu Utama (v51, `menu:g:<grup>[:<halaman>]`) — navigasi.
    MenuGroup(&'a str),
    MenuDaftar,
    MenuStalkGame,
    MenuStalk,
    MenuChecker,
    MenuCanvas,
    MenuStatus,
    MenuCancel,
    MenuHelp,
    LanguageMenu,
    /// Kode bahasa + apakah dipilih dari pemilih pertama kali (/start).
    Language(&'a str, bool),
    /// Panel Anggota (v31, `menu:member`).
    MemberPanel,
    /// Aksi panel Anggota (v31, `member:*`).
    Member(&'a str),
    /// Coba lagi unduhan gagal (v32, `retry:<id>`).
    Retry(&'a str),
    /// Langkah onboarding (v32, `onb:<1|2|3|done|skip>`).
    Onboarding(&'a str),
    Social(&'a str),
    SetMode(AwaitMode),
    Cancel(&'a str),
    Download(&'a str),
    MediaFire(&'a str),
    CapCutAudio(&'a str),
    Cari(&'a str),
    Playlist(&'a str),
    Sfx(&'a str),
    LegacyExpired,
    Screenshot(&'a str),
    AvatarHd(&'a str),
    StalkVideo(&'a str),
    FindPresetPop,
    FindPreset(&'a str),
    TeraboxStream(&'a str),
    UcDrive(&'a str),
    /// Aksi tombol menu v36 tanpa AwaitMode (ping, hemat, share, rate,
    /// update, reset, cekblokir, ajukan): `menu:<aksi>`.
    MenuAction(&'a str),
    /// Pilih efek voicefx: `vfx:<id>:<efek>`.
    VoiceFx(&'a str),
    HdChoice(&'a str),
    /// Daftar skin MLBB: `ml:skins:<game_id>:<server_id>[:<source>]` (v37 no. 153;
    /// v39: sumber lookup dasar ikut di-encode untuk short-circuit).
    MlSkins(&'a str),
    /// Detail Roblox: `rbx:detail:<username>` (v37 no. 154).
    RobloxDetail(&'a str),
    /// Temp mail (v41): `tm:n` (buat) | `tm:l` (daftar) | `tm:i:<id>` (inbox)
    /// | `tm:d:<id>` (minta hapus) | `tm:dc:<id>` (konfirmasi hapus).
    TempMail(&'a str),
    /// Saluran (v42, no. 85): `sal:setup` | `sal:toggle` | `sal:del` |
    /// `sal:delc` (konfirmasi hapus) | `sal:back`.
    Saluran(&'a str),
    /// Rating (v43): `rate:<1..5>` pilih bintang | `rate:skip` lewati
    /// pendapat.
    Rate(&'a str),
}

fn route_callback(data: &str) -> Option<CallbackRoute<'_>> {
    if data == "verify:run" {
        return Some(CallbackRoute::VerifyRun);
    }
    if let Some(page) = resolve_menu_callback(data) {
        return Some(CallbackRoute::MenuPage(page));
    }
    if let Some(group) = data.strip_prefix("menu:g:") {
        return Some(CallbackRoute::MenuGroup(group));
    }
    if let Some(mode) = menu_callback_mode(data) {
        return Some(CallbackRoute::SetMode(mode));
    }
    match data {
        "menu:daftar" => return Some(CallbackRoute::MenuDaftar),
        "menu:stalkgame" => return Some(CallbackRoute::MenuStalkGame),
        "menu:stalk" => return Some(CallbackRoute::MenuStalk),
        "menu:checker" => return Some(CallbackRoute::MenuChecker),
        "menu:canvas" => return Some(CallbackRoute::MenuCanvas),
        "menu:status" => return Some(CallbackRoute::MenuStatus),
        "menu:cancel" => return Some(CallbackRoute::MenuCancel),
        "menu:help" => return Some(CallbackRoute::MenuHelp),
        "menu:language" => return Some(CallbackRoute::LanguageMenu),
        "menu:ping" | "menu:hemat" | "menu:share" | "menu:rate" | "menu:update" | "menu:reset"
        | "menu:cekblokir" | "menu:ajukan" | "menu:botinfo" | "menu:tempmail" => {
            return Some(CallbackRoute::MenuAction(
                data.strip_prefix("menu:").unwrap_or(data),
            ));
        }
        "menu:member" => return Some(CallbackRoute::MemberPanel),
        "fp:pop" => return Some(CallbackRoute::FindPresetPop),
        _ => {}
    }
    if let Some(code) = data.strip_prefix("sg:") {
        return GamePlatform::parse(code)
            .ok()
            .map(|p| CallbackRoute::SetMode(AwaitMode::StalkGame(p)));
    }
    if let Some(code) = data.strip_prefix("ssoc:") {
        return SocialPlatform::parse(code)
            .ok()
            .map(|p| CallbackRoute::SetMode(AwaitMode::StalkSocial(p)));
    }
    if let Some(code) = data.strip_prefix("cnv:") {
        return CanvasKind::parse(code)
            .ok()
            .map(|k| CallbackRoute::SetMode(AwaitMode::Canvas(k)));
    }
    if let Some(rest) = data.strip_prefix("soc:") {
        return Some(CallbackRoute::Social(rest));
    }
    if let Some(rest) = data.strip_prefix("retry:") {
        return Some(CallbackRoute::Retry(rest));
    }
    if let Some(rest) = data.strip_prefix("onb:") {
        return Some(CallbackRoute::Onboarding(rest));
    }
    if let Some(rest) = data.strip_prefix("member:") {
        return Some(CallbackRoute::Member(rest));
    }
    if let Some(code) = data.strip_prefix("lang:") {
        let (code, from_start) = match code.strip_suffix(":start") {
            Some(c) => (c, true),
            None => (code, false),
        };
        return Some(CallbackRoute::Language(code, from_start));
    }
    if let Some(rest) = data.strip_prefix("cancel:") {
        return Some(CallbackRoute::Cancel(rest));
    }
    if let Some(rest) = data.strip_prefix("dl:") {
        return Some(CallbackRoute::Download(rest));
    }
    if let Some(rest) = data.strip_prefix("mf:") {
        return Some(CallbackRoute::MediaFire(rest));
    }
    if let Some(rest) = data.strip_prefix("cc_audio:") {
        return Some(CallbackRoute::CapCutAudio(rest));
    }
    if let Some(rest) = data.strip_prefix("cari:") {
        return Some(CallbackRoute::Cari(rest));
    }
    if let Some(rest) = data.strip_prefix("pl:") {
        return Some(CallbackRoute::Playlist(rest));
    }
    if let Some(rest) = data.strip_prefix("sfx:") {
        return Some(CallbackRoute::Sfx(rest));
    }
    if data.starts_with("stk:pg:") || data.starts_with("lyr:") {
        return Some(CallbackRoute::LegacyExpired);
    }
    if let Some(rest) = data.strip_prefix("ss:") {
        return Some(CallbackRoute::Screenshot(rest));
    }
    if let Some(rest) = data.strip_prefix("avhd:") {
        return Some(CallbackRoute::AvatarHd(rest));
    }
    if let Some(rest) = data.strip_prefix("stvid:") {
        return Some(CallbackRoute::StalkVideo(rest));
    }
    if let Some(rest) = data.strip_prefix("fp:") {
        return Some(CallbackRoute::FindPreset(rest));
    }
    if let Some(rest) = data.strip_prefix("sttb:") {
        return Some(CallbackRoute::TeraboxStream(rest));
    }
    if let Some(rest) = data.strip_prefix("ucd:") {
        return Some(CallbackRoute::UcDrive(rest));
    }
    if let Some(rest) = data.strip_prefix("vfx:") {
        return Some(CallbackRoute::VoiceFx(rest));
    }
    if let Some(rest) = data.strip_prefix("ml:skins:") {
        return Some(CallbackRoute::MlSkins(rest));
    }
    if let Some(rest) = data.strip_prefix("rbx:detail:") {
        return Some(CallbackRoute::RobloxDetail(rest));
    }
    if let Some(rest) = data.strip_prefix("tm:") {
        return Some(CallbackRoute::TempMail(rest));
    }
    if let Some(rest) = data.strip_prefix("sal:") {
        return Some(CallbackRoute::Saluran(rest));
    }
    if let Some(rest) = data.strip_prefix("hdchoice:") {
        return Some(CallbackRoute::HdChoice(rest));
    }
    if let Some(rest) = data.strip_prefix("rate:") {
        return Some(CallbackRoute::Rate(rest));
    }
    None
}

#[cfg(test)]
fn is_handled_callback(data: &str) -> bool {
    matches!(
        route_callback(data),
        Some(r) if !matches!(r, CallbackRoute::LegacyExpired)
    )
}

impl<'a> CallbackRoute<'a> {
    /// Apakah callback ini langsung memulai tugas baru (unduhan/dll)?
    /// Dipakai gate maintenance (v32, no. 71): navigasi menu, pemilih
    /// bahasa, dan batal job TIDAK dihitung sebagai tugas baru.
    fn starts_job(&self) -> bool {
        matches!(
            self,
            CallbackRoute::Download(_)
                | CallbackRoute::Retry(_)
                | CallbackRoute::MediaFire(_)
                | CallbackRoute::CapCutAudio(_)
                | CallbackRoute::Cari(_)
                | CallbackRoute::Playlist(_)
                | CallbackRoute::Sfx(_)
                | CallbackRoute::Screenshot(_)
                | CallbackRoute::AvatarHd(_)
                | CallbackRoute::StalkVideo(_)
                | CallbackRoute::FindPreset(_)
                | CallbackRoute::TeraboxStream(_)
                | CallbackRoute::UcDrive(_)
                | CallbackRoute::MlSkins(_)
                | CallbackRoute::RobloxDetail(_)
                | CallbackRoute::TempMail(_)
                // v70 audit: maintenance juga menutup member/sosial/
                // voicefx/findpreset-pop/tempmail-menu (mutasi & API).
                | CallbackRoute::VoiceFx(_)
                | CallbackRoute::HdChoice(_)
                | CallbackRoute::FindPresetPop
                | CallbackRoute::Member(_)
                | CallbackRoute::Social(_)
                | CallbackRoute::Saluran(_)
        ) || matches!(self, CallbackRoute::MenuAction("tempmail"))
    }

    /// Apakah callback ini privat (v42, no. 73): menampilkan/mengubah data
    /// pribadi (panel anggota, temp mail, alur sosial, tujuan channel) atau
    /// memulai mode menunggu yang privat — ditolak di grup.
    fn is_private(&self) -> bool {
        matches!(
            self,
            CallbackRoute::MenuStatus
                | CallbackRoute::MemberPanel
                | CallbackRoute::Member(_)
                | CallbackRoute::MenuDaftar
                | CallbackRoute::TempMail(_)
                | CallbackRoute::Social(_)
                | CallbackRoute::Saluran(_)
                | CallbackRoute::SetMode(AwaitMode::AmGen)
                | CallbackRoute::SetMode(AwaitMode::MemberEmailAddress)
        ) || matches!(self, CallbackRoute::MenuAction("tempmail"))
    }
}

async fn on_callback(bot: Bot, q: CallbackQuery, state: Arc<AppState>) -> ResponseResult<()> {
    let uid = q.from.id.0;
    let lang = state.lang(uid);
    if !state.config.is_allowed(uid) {
        answer_callback_safe(&bot, q.id, Some(t(lang, "common.denied")), true).await;
        return Ok(());
    }
    // Registri sosial + blacklist (v29), sama seperti on_message.
    // Lock dilepas SEBELUM await agar future tetap Send.
    let blacklisted = {
        let username = q.from.username.clone();
        let first_name = q.from.first_name.clone();
        let mut store = crate::lock_or_recover(&state.social);
        store.touch_user(
            uid,
            username.as_deref(),
            Some(first_name.as_str()),
            social::now_unix(),
        );
        store.is_blacklisted(uid)
    };
    // v70 audit: banding via tombol tetap boleh untuk user blacklist.
    let appeal_cb = matches!(q.data.as_deref(), Some("menu:ajukan" | "menu:cekblokir"));
    if blacklisted && !appeal_cb {
        answer_callback_safe(&bot, q.id, Some(social_ui::blacklisted_notice(lang)), true).await;
        return Ok(());
    }
    let (Some(data), Some(msg)) = (q.data.as_deref(), q.message.as_ref()) else {
        answer_callback_safe(&bot, q.id, Some(unknown_callback_notice(lang)), true).await;
        return Ok(());
    };
    let chat = msg.chat().id;
    let msg_id = msg.id();
    let max_mb = state.config.max_file_mb;
    let public_mode = state.config.public_mode;

    match state.check_flood(uid, data) {
        FloodVerdict::Allow => {}
        FloodVerdict::BlockAndNotify => {
            answer_callback_safe(&bot, q.id, Some(t(lang, "common.flood")), true).await;
            return Ok(());
        }
        FloodVerdict::BlockSilent => {
            answer_callback_safe(&bot, q.id, None, false).await;
            return Ok(());
        }
    }

    let route = route_callback(data);
    // v32 no. 71: maintenance menolak tugas baru dari pengguna biasa
    // (tombol unduh/retry/dll). Navigasi & pemilih bahasa tetap jalan.
    if let Some(route) = &route {
        if route.starts_job() {
            if let Some(notice) = maintenance_notice(&state, uid, lang) {
                answer_callback_safe(&bot, q.id, Some(&notice), true).await;
                return Ok(());
            }
        }
    }
    // v42 no. 73: callback privat ditolak di grup (tanpa bocor info
    // member/key/mailbox/tujuan channel). Perkakas publik tetap jalan.
    if !msg.chat().is_private() {
        if let Some(route) = &route {
            if route.is_private() {
                answer_callback_safe(&bot, q.id, Some(t(lang, "group.private_only")), true).await;
                return Ok(());
            }
        }
    }

    match route {
        Some(CallbackRoute::VerifyRun) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            let live_username = match tokio::time::timeout(Duration::from_secs(10), bot.get_me())
                .await
            {
                Ok(Ok(me)) => me.username.clone(),
                Ok(Err(e)) => {
                    tracing::warn!(error = %errsafe::safe_err(&e), "getMe gagal saat verify:run");
                    if state.config.expected_bot_username.is_some() {
                        None
                    } else {
                        state.bot_username.clone()
                    }
                }
                Err(_) => {
                    tracing::warn!("getMe timeout saat verify:run");
                    if state.config.expected_bot_username.is_some() {
                        None
                    } else {
                        state.bot_username.clone()
                    }
                }
            };
            let (text, kb) = evaluate_verify_run(
                lang,
                state.config.expected_bot_username.as_deref(),
                live_username.as_deref(),
            );
            let markup = kb.unwrap_or_else(|| {
                InlineKeyboardMarkup::new(Vec::<Vec<InlineKeyboardButton>>::new())
            });
            edit_or_send_menu(&bot, chat, msg_id, text, markup).await;
        }
        Some(CallbackRoute::MenuPage(page)) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                menu_page_text(
                    page,
                    lang,
                    max_mb,
                    public_mode,
                    state.bot_username.as_deref(),
                ),
                menu_page_kb(page, lang, hemat_on(&state, uid)),
            )
            .await;
        }
        // v51: halaman grup Menu Utama (`menu:g:<grup>[:<halaman>]`).
        // Grup tak dikenal → kembali ke halaman utama (bukan tombol mati).
        Some(CallbackRoute::MenuGroup(rest)) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            let (group, gpage) = match rest.split_once(':') {
                Some((g, p)) => (g, p.parse::<u8>().unwrap_or(1)),
                None => (rest, 1),
            };
            let (text, kb) = match group {
                "checker" => (
                    t(lang, "tool.checker_menu").to_string(),
                    tool_handlers::telegram_checker_picker_kb(lang, true),
                ),
                "download" | "musik" | "foto" | "game" | "kontrol" => (
                    tf(lang, "menu.group_page", &[menu_group_label(lang, group)]),
                    menu_group_kb(group, gpage, lang, hemat_on(&state, uid)),
                ),
                _ => (
                    menu_page_text(1, lang, max_mb, public_mode, state.bot_username.as_deref()),
                    menu_page_kb(1, lang, hemat_on(&state, uid)),
                ),
            };
            edit_or_send_menu(&bot, chat, msg_id, text, kb).await;
        }
        Some(CallbackRoute::SetMode(mode)) => {
            set_mode_and_edit(&bot, &state, q.id, chat, msg_id, uid, mode).await;
        }
        Some(CallbackRoute::MenuDaftar) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            let dashboard_url =
                tool_handlers::member_dashboard_url(state.config.tiiezhu_api_url.as_deref());
            let info = if state.tiiezhu.has_url() {
                let cancel = CancellationToken::new();
                tokio::time::timeout(Duration::from_secs(3), state.tiiezhu.public_info(&cancel))
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                None
            };
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                tool_handlers::daftar_guide_text(lang, info.as_ref(), &dashboard_url),
                tool_handlers::daftar_kb(lang, &dashboard_url),
            )
            .await;
        }
        Some(CallbackRoute::MenuStalkGame) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                t(lang, "tool.stalkgame_menu").into(),
                tool_handlers::stalk_game_picker_kb(lang),
            )
            .await;
        }
        Some(CallbackRoute::MenuStalk) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                t(lang, "tool.stalk_menu").into(),
                tool_handlers::stalk_social_picker_kb(lang),
            )
            .await;
        }
        // Stub publik "Telegram Checker": fitur berbayar hanya tersedia di bot resmi.
        Some(CallbackRoute::MenuChecker) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                t(lang, "tool.checker_menu").into(),
                tool_handlers::telegram_checker_picker_kb(lang, false),
            )
            .await;
        }
        Some(CallbackRoute::MenuCanvas) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                t(lang, "tool.canvas_menu").into(),
                tool_handlers::canvas_picker_kb(lang),
            )
            .await;
        }
        Some(CallbackRoute::MenuStatus) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            send_status_animated(&bot, chat, &state, uid, lang, Some(msg_id)).await?;
        }
        Some(CallbackRoute::MenuCancel) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            let (text, kb) = cancel_list(&state, uid, lang);
            edit_or_send_menu(&bot, chat, msg_id, text, kb).await;
        }
        Some(CallbackRoute::MenuHelp) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            // Edit pesan menu jadi bagian 1 (di bawah batas), lalu kirim
            // bagian 2 sebagai pesan baru — edit 1 pesan penuh >4096
            // karakter ditolak Telegram.
            let (part1, part2) = help_text_parts(
                lang,
                max_mb,
                public_mode,
                state.config.daily_job_limit(),
                state.bot_username.as_deref(),
            );
            edit_or_send_menu(&bot, chat, msg_id, part1, back_kb(lang)).await;
            bot.send_message(chat, part2).await?;
        }
        Some(CallbackRoute::LanguageMenu) => {
            state.clear_awaiting(uid);
            answer_callback_safe(&bot, q.id, None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                t(lang, "lang.pick").to_string(),
                language_kb(lang),
            )
            .await;
        }
        Some(CallbackRoute::Language(code, from_start)) => {
            let new_lang = Lang::from_code(code);
            state
                .social
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_lang(uid, new_lang, social::now_unix());
            answer_callback_safe(
                &bot,
                q.id,
                Some(t(new_lang, lang_saved_key(new_lang))),
                false,
            )
            .await;
            if from_start {
                // v32 no. 67: pengguna baru yang belum onboarded melihat
                // langkah 1 tur (bukan intro); pengguna lama langsung intro.
                let onboarded = crate::lock_or_recover(&state.social).is_onboarded(uid);
                if show_onboarding_after_first_lang(true, onboarded) {
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        t(new_lang, "onb.step1").to_string(),
                        onboarding_kb(new_lang, "2"),
                    )
                    .await;
                } else {
                    // v31: habis memilih bahasa pertama kali → tampilkan intro
                    // dalam bahasa itu (dengan tombol Verifikasi Bot).
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        start_text(
                            new_lang,
                            max_mb,
                            public_mode,
                            state.config.daily_job_limit(),
                            state.bot_username.as_deref(),
                        ),
                        start_verify_kb(new_lang),
                    )
                    .await;
                }
            } else {
                edit_or_send_menu(
                    &bot,
                    chat,
                    msg_id,
                    t(new_lang, lang_saved_key(new_lang)).to_string(),
                    main_menu_kb(new_lang, hemat_on(&state, uid)),
                )
                .await;
            }
        }
        Some(CallbackRoute::Social(rest)) => {
            social_ui::handle_social_callback(bot, &q, chat, msg_id, uid, rest, state).await?;
        }
        Some(CallbackRoute::MemberPanel) => {
            answer_callback_safe(&bot, q.id, None, false).await;
            member_ui::show_member_panel(&bot, chat, Some(msg_id), uid, &state).await?;
        }
        Some(CallbackRoute::Member(rest)) => {
            member_ui::handle_member_callback(&bot, &q, chat, msg_id, uid, rest, &state).await?;
        }
        Some(CallbackRoute::MlSkins(rest)) => {
            // v39: `ml:skins:<gid>:<sid>[:<source>]`; bentuk lama tanpa
            // sumber tetap jalan (source = None → lookup seperti biasa).
            let Some((gid, sid, source)) = tool_handlers::parse_ml_skins_rest(rest) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                    .await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, None, false).await;
            tool_handlers::handle_ml_skins_callback(
                bot,
                chat,
                uid,
                &gid,
                &sid,
                source.as_deref(),
                state,
                lang,
            )
            .await?;
        }
        Some(CallbackRoute::RobloxDetail(username)) => {
            answer_callback_safe(&bot, q.id, None, false).await;
            tool_handlers::handle_roblox_detail_callback(bot, chat, uid, username, state, lang)
                .await?;
        }
        // Temp mail: `tm:n` pilih domain | `tm:n:<domain>` buat | `tm:r` pulihkan | `tm:l` daftar
        // | `tm:i:<id>` inbox | `tm:d:<id>` minta hapus | `tm:dc:<id>` konfirmasi hapus.
        Some(CallbackRoute::TempMail(rest)) => match rest {
            "n" => {
                state.clear_awaiting(uid);
                answer_callback_safe(&bot, q.id, None, false).await;
                tool_handlers::prompt_tempmail_domain(bot, chat, uid, state, lang).await?;
            }
            "r" => {
                answer_callback_safe(&bot, q.id, None, false).await;
                tool_handlers::prompt_tempmail_restore(bot, chat, uid, state, lang).await?;
            }
            "l" => {
                state.clear_awaiting(uid);
                answer_callback_safe(&bot, q.id, None, false).await;
                tool_handlers::show_tempmail_list(bot, chat, uid, state, lang).await?;
            }
            _ => {
                if let Some(domain) = tool_handlers::parse_tempmail_domain_callback(rest) {
                    state.clear_awaiting(uid);
                    answer_callback_safe(&bot, q.id, None, false).await;
                    tool_handlers::create_tempmail_mailbox(
                        bot,
                        chat,
                        uid,
                        Some(domain),
                        state,
                        lang,
                    )
                    .await?;
                } else if let Some(id) = rest.strip_prefix("i:") {
                    state.clear_awaiting(uid);
                    answer_callback_safe(&bot, q.id, None, false).await;
                    tool_handlers::handle_tempmail_inbox_callback(bot, chat, uid, id, state, lang)
                        .await?;
                } else if let Some(id) = rest.strip_prefix("d:") {
                    state.clear_awaiting(uid);
                    answer_callback_safe(&bot, q.id, None, false).await;
                    tool_handlers::handle_tempmail_delete_prompt(bot, chat, uid, id, state, lang)
                        .await?;
                } else if let Some(id) = rest.strip_prefix("dc:") {
                    state.clear_awaiting(uid);
                    answer_callback_safe(&bot, q.id, None, false).await;
                    tool_handlers::handle_tempmail_delete_confirm(bot, chat, uid, id, state, lang)
                        .await?;
                } else {
                    answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                        .await;
                }
            }
        },
        // v42 no. 85: tombol panel /saluran (setup/toggle/hapus).
        Some(CallbackRoute::Saluran(rest)) => {
            answer_callback_safe(&bot, q.id, None, false).await;
            tool_handlers::handle_saluran_callback(bot, chat, msg_id, uid, rest, state, lang)
                .await?;
        }
        // v43: /rate tombol bintang + pendapat opsional.
        Some(CallbackRoute::Rate(rest)) => {
            if rest == "skip" {
                // Lewati pendapat: simpan rating dengan catatan kosong.
                // Bintang diambil dari state menunggu (kedaluwarsa >10 mnt
                // → toast, jangan simpan bintang yang tidak diketahui).
                match state.peek_awaiting(uid) {
                    Some(AwaitMode::RateNote(stars)) => {
                        answer_callback_safe(&bot, q.id, None, false).await;
                        submit_rating(&bot, chat, &state, uid, stars, "", lang).await?;
                    }
                    _ => {
                        answer_callback_safe(
                            &bot,
                            q.id,
                            Some(t(lang, "common.unknown_button")),
                            false,
                        )
                        .await;
                    }
                }
            } else if let Ok(stars) = rest.parse::<u8>() {
                if !(1..=5).contains(&stars) {
                    answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                        .await;
                } else {
                    state.set_awaiting(uid, AwaitMode::RateNote(stars));
                    answer_callback_safe(&bot, q.id, None, false).await;
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        tf(lang, "tool.rate_note_ask", &[&stars.to_string()]),
                        rate_skip_kb(lang),
                    )
                    .await;
                }
            } else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                    .await;
            }
        }
        Some(CallbackRoute::Cancel(rest)) => {
            let Ok(id) = rest.parse::<u64>() else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "cancel.invalid_id")), false).await;
                return Ok(());
            };
            let text = cancel_msg(&state, uid, Some(id), lang);
            answer_callback_safe(&bot, q.id, Some(t(lang, "cancel.sent_toast")), false).await;
            edit_or_send_menu(&bot, chat, msg_id, text, back_kb(lang)).await;
        }
        Some(CallbackRoute::Retry(id)) => {
            let Some(job) = state.take_failed_job(id, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "retry.expired")), true).await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, Some(t(lang, "common.starting_download")), false)
                .await;
            match job {
                FailedJob::Info { url } => {
                    start_info(bot, chat, uid, &url, state).await?;
                }
                FailedJob::Dl { url, req } => {
                    start_dl(bot, chat, uid, &url, req, state).await?;
                }
            }
        }
        Some(CallbackRoute::Onboarding(rest)) => {
            answer_callback_safe(&bot, q.id, None, false).await;
            match rest {
                "1" => {
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        t(lang, "onb.step1").to_string(),
                        onboarding_kb(lang, "2"),
                    )
                    .await;
                }
                "2" => {
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        t(lang, "onb.step2").to_string(),
                        onboarding_kb(lang, "3"),
                    )
                    .await;
                }
                "3" => {
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        t(lang, "onb.step3").to_string(),
                        onboarding_kb(lang, "done"),
                    )
                    .await;
                }
                "done" | "skip" => {
                    state
                        .social
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .set_onboarded(uid, social::now_unix());
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        t(lang, "onb.try").to_string(),
                        main_menu_kb(lang, hemat_on(&state, uid)),
                    )
                    .await;
                }
                _ => {}
            }
        }
        Some(CallbackRoute::Download(rest)) => {
            let p: Vec<&str> = rest.split(':').collect();
            let Some(req) = (p.len() == 2)
                .then(|| parse_quality(Some(p[0]), lang).ok())
                .flatten()
            else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                    .await;
                return Ok(());
            };
            let Some(url) = state.get_pending(p[1], uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.btn_expired_info")), true)
                    .await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, Some(t(lang, "common.starting_download")), false)
                .await;
            start_dl(bot, chat, uid, &url, req, state).await?;
        }
        Some(CallbackRoute::MediaFire(id)) => {
            let Some(url) = state.get_pending(id, uid) else {
                answer_callback_safe(
                    &bot,
                    q.id,
                    Some(t(lang, "tool.btn_expired_mediafire")),
                    true,
                )
                .await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, Some(t(lang, "tool.starting_mediafire")), false).await;
            start_mediafire_download(bot, chat, uid, &url, state).await?;
        }
        Some(CallbackRoute::CapCutAudio(id)) => {
            let Some(url) = state.get_pending(id, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.btn_expired_capcut")), true)
                    .await;
                return Ok(());
            };
            answer_callback_safe(
                &bot,
                q.id,
                Some(t(lang, "tool.extracting_capcut_audio")),
                false,
            )
            .await;
            start_capcut(bot, chat, uid, &url, true, state).await?;
        }
        Some(CallbackRoute::Cari(rest)) => {
            let p: Vec<&str> = rest.split(':').collect();
            let Some((kind, cid, idx)) = (p.len() == 3)
                .then(|| p[2].parse::<usize>().ok().map(|i| (p[0], p[1], i)))
                .flatten()
            else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                    .await;
                return Ok(());
            };
            let Some(item) = state.get_search(cid).and_then(|v| v.get(idx).cloned()) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.search_expired")), true).await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, Some(t(lang, "common.starting_download")), false)
                .await;
            if kind == "a" {
                let qtext = if item.channel.is_empty() {
                    item.title.clone()
                } else {
                    format!("{} {}", item.title, item.channel)
                };
                tool_handlers::start_play(bot, chat, uid, &qtext, Some(item.url), state).await?;
            } else {
                tool_handlers::start_cari_video(bot, chat, uid, item, state).await?;
            }
        }
        Some(CallbackRoute::Playlist(rest)) => {
            let p: Vec<&str> = rest.split(':').collect();
            let Some((action, cid, num)) = (p.len() == 3)
                .then(|| p[2].parse::<usize>().ok().map(|n| (p[0], p[1], n)))
                .flatten()
            else {
                answer_callback_safe(
                    &bot,
                    q.id,
                    Some(t(lang, "tool.playlist_invalid_action")),
                    false,
                )
                .await;
                return Ok(());
            };
            let Some(info) = state.get_playlist(cid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.playlist_expired")), true)
                    .await;
                return Ok(());
            };
            match action {
                "pg" => {
                    answer_callback_safe(&bot, q.id, None, false).await;
                    let (text, kb) = tool_handlers::format_playlist_page(lang, cid, &info, num);
                    edit_or_send_menu(&bot, chat, msg_id, text, kb).await;
                }
                "dl" => {
                    let Some(track) = info.tracks.get(num) else {
                        answer_callback_safe(
                            &bot,
                            q.id,
                            Some(t(lang, "tool.track_not_found")),
                            false,
                        )
                        .await;
                        return Ok(());
                    };
                    answer_callback_safe(
                        &bot,
                        q.id,
                        Some(t(lang, "tool.downloading_track")),
                        false,
                    )
                    .await;
                    let qtext = tool_handlers::format_track_label(track);
                    let fb = track.url.as_ref().filter(|u| u.contains("youtu")).cloned();
                    tool_handlers::start_play(bot, chat, uid, &qtext, fb, state).await?;
                }
                _ => {
                    answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                        .await;
                }
            }
        }
        Some(CallbackRoute::Sfx(pid)) => {
            let Some(packed) = state.get_pending(pid, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.sfx_expired")), true).await;
                return Ok(());
            };
            let Some((title, audio_url)) = packed.split_once('|') else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.sfx_invalid")), false).await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, Some(t(lang, "tool.downloading_sfx")), false).await;
            tool_handlers::start_sfx_download(
                bot,
                chat,
                uid,
                title.to_string(),
                audio_url.to_string(),
                state,
            )
            .await?;
        }
        Some(CallbackRoute::LegacyExpired) => {
            answer_callback_safe(&bot, q.id, Some(t(lang, "tool.btn_expired_legacy")), true).await;
        }
        Some(CallbackRoute::Screenshot(rest)) => {
            let p: Vec<&str> = rest.split(':').collect();
            let Some((dev, pid)) = (p.len() == 2)
                .then(|| tiiezhu::parse_ss_device(Some(p[0])).ok().map(|d| (d, p[1])))
                .flatten()
            else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.ss_invalid_mode")), false)
                    .await;
                return Ok(());
            };
            let Some(url) = state.get_pending(pid, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.btn_expired_ss")), true).await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, Some(t(lang, "tool.taking_screenshot")), false).await;
            tool_handlers::start_screenshot(bot, chat, uid, &url, dev, state).await?;
        }
        Some(CallbackRoute::AvatarHd(pid)) => {
            let Some(url) = state.get_pending(pid, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.avatar_expired")), true).await;
                return Ok(());
            };
            answer_callback_safe(
                &bot,
                q.id,
                Some(t(lang, "tool.downloading_hd_image")),
                false,
            )
            .await;
            tool_handlers::start_avatar_hd_download(bot, chat, uid, url, state).await?;
        }
        Some(CallbackRoute::StalkVideo(pid)) => {
            let Some(url) = state.get_pending(pid, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.video_expired")), true).await;
                return Ok(());
            };
            answer_callback_safe(
                &bot,
                q.id,
                Some(t(lang, "tool.starting_video_download")),
                false,
            )
            .await;
            start_dl(
                bot,
                chat,
                uid,
                &url,
                DlReq {
                    quality: None,
                    audio_only: false,
                },
                state,
            )
            .await?;
        }
        Some(CallbackRoute::FindPresetPop) => {
            state.clear_awaiting(uid);
            answer_callback_safe(
                &bot,
                q.id,
                Some(t(lang, "tool.loading_popular_presets")),
                false,
            )
            .await;
            tool_handlers::start_findpreset(bot, chat, uid, "populer", state, lang).await?;
        }
        Some(CallbackRoute::FindPreset(rest)) => {
            let p: Vec<&str> = rest.split(':').collect();
            let Some((action, cid, num)) = (p.len() == 3)
                .then(|| p[2].parse::<usize>().ok().map(|n| (p[0], p[1], n)))
                .flatten()
            else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.findpreset_invalid")), false)
                    .await;
                return Ok(());
            };
            let Some((query, items)) = state.get_preset_search(cid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.findpreset_expired")), true)
                    .await;
                return Ok(());
            };
            match action {
                "pg" => {
                    answer_callback_safe(&bot, q.id, None, false).await;
                    let (text, kb) =
                        tool_handlers::format_findpreset_page(lang, cid, &query, &items, num);
                    edit_or_send_menu(&bot, chat, msg_id, text, kb).await;
                }
                "sel" => {
                    let Some(item) = items.get(num) else {
                        answer_callback_safe(
                            &bot,
                            q.id,
                            Some(t(lang, "tool.preset_not_found")),
                            false,
                        )
                        .await;
                        return Ok(());
                    };
                    answer_callback_safe(&bot, q.id, None, false).await;
                    let (text, kb) = tool_handlers::format_findpreset_detail(lang, cid, item, num);
                    edit_or_send_menu(&bot, chat, msg_id, text, kb).await;
                }
                "ext" => {
                    let Some(src_url) = items.get(num).and_then(|it| it.source_url.clone()) else {
                        answer_callback_safe(
                            &bot,
                            q.id,
                            Some(t(lang, "tool.preset_no_source")),
                            false,
                        )
                        .await;
                        return Ok(());
                    };
                    answer_callback_safe(
                        &bot,
                        q.id,
                        Some(t(lang, "tool.extracting_preset")),
                        false,
                    )
                    .await;
                    tool_handlers::start_ampreset(bot, chat, uid, &src_url, state, lang).await?;
                }
                _ => {
                    answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                        .await;
                }
            }
        }
        Some(CallbackRoute::TeraboxStream(rest)) => {
            let p: Vec<&str> = rest.split(':').collect();
            let Some((cid, idx)) = (p.len() == 2)
                .then(|| p[1].parse::<usize>().ok().map(|i| (p[0], i)))
                .flatten()
            else {
                answer_callback_safe(
                    &bot,
                    q.id,
                    Some(t(lang, "tool.terabox_invalid_choice")),
                    false,
                )
                .await;
                return Ok(());
            };
            let Some(info) = state.get_terabox_stream(cid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.terabox_expired")), true).await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, Some(t(lang, "tool.preparing_stream")), false).await;
            stream::start_terabox_stream_file(bot, chat, uid, info, idx, state).await?;
        }
        Some(CallbackRoute::UcDrive(rest)) => {
            let p: Vec<&str> = rest.split(':').collect();
            let Some((kind, cid, idx)) = (p.len() == 3)
                .then(|| p[2].parse::<usize>().ok().map(|i| (p[0], p[1], i)))
                .flatten()
            else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                    .await;
                return Ok(());
            };
            let Some((share, videos)) = ucdrive::get_cached_share(cid, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "ucdrive.expired")), true).await;
                return Ok(());
            };
            match kind {
                "s" => {
                    answer_callback_safe(&bot, q.id, Some(t(lang, "tool.preparing_stream")), false)
                        .await;
                    stream::start_ucdrive_stream_file(bot, chat, uid, share, videos, idx, state)
                        .await?;
                }
                "v" => {
                    answer_callback_safe(
                        &bot,
                        q.id,
                        Some(t(lang, "common.starting_download")),
                        false,
                    )
                    .await;
                    start_ucdrive_dl_file(bot, chat, uid, share, videos, idx, false, state).await?;
                }
                "a" => {
                    answer_callback_safe(
                        &bot,
                        q.id,
                        Some(t(lang, "common.starting_download")),
                        false,
                    )
                    .await;
                    start_ucdrive_dl_file(bot, chat, uid, share, videos, idx, true, state).await?;
                }
                _ => {
                    answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                        .await;
                }
            }
        }
        Some(CallbackRoute::MenuAction(action)) => {
            handle_menu_action(&bot, &state, q.id, chat, msg_id, uid, action, lang).await?;
        }
        Some(CallbackRoute::VoiceFx(rest)) => {
            let p: Vec<&str> = rest.split(':').collect();
            let Some((id, effect)) = (p.len() == 2).then(|| (p[0], p[1])) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                    .await;
                return Ok(());
            };
            let Some((file_id, size, name, ext)) = state.take_voicefx(id, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), true)
                    .await;
                return Ok(());
            };
            let Some(effect) = tool_handlers::VoiceFxEffect::from_callback(effect) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), false)
                    .await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, Some(t(lang, "common.starting_download")), false)
                .await;
            tool_handlers::start_media_tool(
                bot,
                chat,
                uid,
                file_id,
                size,
                name,
                ext,
                tool_handlers::MediaToolKind::VoiceFx { effect },
                state,
            )
            .await?;
        }
        Some(CallbackRoute::HdChoice(rest)) => {
            // v70: pilihan Cepat/Maksimal /hd, terikat pemilik foto.
            let p: Vec<&str> = rest.split(':').collect();
            let Some((choice, id)) = (p.len() == 2).then(|| (p[0], p[1])) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), true)
                    .await;
                return Ok(());
            };
            let kind = match choice {
                "fast" => ImageToolKind::HdFast,
                "max2" => ImageToolKind::Hd(Some(2)),
                "max4" => ImageToolKind::Hd(Some(4)),
                _ => {
                    answer_callback_safe(&bot, q.id, Some(t(lang, "common.invalid_action")), true)
                        .await;
                    return Ok(());
                }
            };
            let Some((file_id, file_size, ext)) = state.take_hd_pending(id, uid) else {
                answer_callback_safe(&bot, q.id, Some(t(lang, "tool.hd_choice_expired")), true)
                    .await;
                return Ok(());
            };
            answer_callback_safe(&bot, q.id, None, false).await;
            tool_handlers::start_image_tool(bot, chat, uid, file_id, file_size, ext, kind, state)
                .await?;
        }
        None => {
            answer_callback_safe(&bot, q.id, Some(unknown_callback_notice(lang)), true).await;
        }
    }
    Ok(())
}

async fn set_mode_and_edit(
    bot: &Bot,
    state: &AppState,
    qid: teloxide::types::CallbackQueryId,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    mode: AwaitMode,
) {
    state.set_awaiting(uid, mode.clone());
    answer_callback_safe(bot, qid, None, false).await;
    let lang = state.lang(uid);
    let kb = mode_back_kb(mode.clone(), lang);
    edit_or_send_menu(bot, chat, msg_id, prompt_text(lang, mode).to_string(), kb).await;
}

fn mode_back_kb(mode: AwaitMode, lang: Lang) -> InlineKeyboardMarkup {
    if mode == AwaitMode::FindPreset {
        return tool_handlers::findpreset_prompt_kb(lang);
    }
    // v51: kembali ke grup tempat mode itu berada + Menu Utama.
    let group = menu_group_for_mode(mode);
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            format!("⬅️ {}", menu_group_label(lang, group)),
            format!("menu:g:{group}"),
        )],
        vec![InlineKeyboardButton::callback(
            t(lang, "menu.btn.home"),
            "menu:p1",
        )],
    ])
}

/// v51: grup Menu Utama tempat sebuah mode berada — dipakai tombol
/// kembali di prompt mode (dulu nomor halaman 1–3).
fn menu_group_for_mode(mode: AwaitMode) -> &'static str {
    match mode {
        AwaitMode::Download
        | AwaitMode::Audio
        | AwaitMode::Photo
        | AwaitMode::Thumbnail
        | AwaitMode::CapCut
        | AwaitMode::MediaFire
        | AwaitMode::File
        | AwaitMode::Info
        | AwaitMode::Facebook
        | AwaitMode::Twitter
        | AwaitMode::SoundCloud
        | AwaitMode::GDrive
        | AwaitMode::Stream
        | AwaitMode::Terabox
        | AwaitMode::Upload => "download",
        AwaitMode::Spotify
        | AwaitMode::AppleMusic
        | AwaitMode::Play
        | AwaitMode::Cari
        | AwaitMode::Playlist
        | AwaitMode::Lirik
        | AwaitMode::Sfx
        | AwaitMode::Tomp3
        | AwaitMode::Lagu
        | AwaitMode::VoiceFx => "musik",
        AwaitMode::RemoveBg
        | AwaitMode::Hd(_)
        | AwaitMode::Sticker
        | AwaitMode::Pin
        | AwaitMode::Screenshot
        | AwaitMode::Qr
        | AwaitMode::Canvas(_)
        | AwaitMode::Bypass
        | AwaitMode::AmPreset
        | AwaitMode::AmGen
        | AwaitMode::FindPreset
        | AwaitMode::CleanExif
        | AwaitMode::FindCreator
        | AwaitMode::Topdf
        | AwaitMode::CekGambar
        | AwaitMode::CekAman
        | AwaitMode::CekAiSlop
        | AwaitMode::GoogleSearch
        | AwaitMode::ObfLua
        | AwaitMode::UtilTools
        | AwaitMode::TimpaTeks
        | AwaitMode::Welcome
        | AwaitMode::AudioSticker => "foto",
        AwaitMode::StalkGame(_)
        | AwaitMode::StalkSocial(_)
        | AwaitMode::IgStory
        | AwaitMode::Cekid
        | AwaitMode::TempMailRestore => "game",
        AwaitMode::MintaFriendTarget
        | AwaitMode::MintaReasonOwner
        | AwaitMode::MintaReasonFriend(_)
        | AwaitMode::KirimTarget
        | AwaitMode::KirimAmount(_)
        | AwaitMode::OwnerSendTarget
        | AwaitMode::OwnerSendAmount(_)
        | AwaitMode::LaporFeature
        | AwaitMode::LaporResult
        | AwaitMode::OwnerCodeCustom
        | AwaitMode::OwnerBlacklistTarget
        | AwaitMode::RedeemCode
        | AwaitMode::MemberSendTarget
        | AwaitMode::MemberSendAmount(_)
        | AwaitMode::MemberRequestTarget
        | AwaitMode::MemberRequestAmount(_)
        | AwaitMode::MemberRequestNote(_, _)
        | AwaitMode::MemberRedeemCode
        | AwaitMode::MemberBugFeature
        | AwaitMode::MemberBugResult(_)
        | AwaitMode::MemberBugDesc(_, _)
        | AwaitMode::MemberKeyQuotaAmount(_, _)
        | AwaitMode::MemberKeyQuotaDuration(_, _, _)
        | AwaitMode::MemberKeyQuotaNote(_, _, _, _)
        | AwaitMode::MemberEmailAddress
        | AwaitMode::MemberEmailOtp(_)
        | AwaitMode::AjukanReason
        | AwaitMode::RateNote(_)
        | AwaitMode::SaluranForward => "kontrol",
    }
}

fn parse_start_register_code(arg: &str) -> Option<&str> {
    arg.trim().strip_prefix("reg_")
}

fn menu_callback_mode(data: &str) -> Option<AwaitMode> {
    match data {
        "menu:stream" => Some(AwaitMode::Stream),
        "menu:download" => Some(AwaitMode::Download),
        "menu:info" => Some(AwaitMode::Info),
        "menu:audio" => Some(AwaitMode::Audio),
        "menu:thumb" => Some(AwaitMode::Thumbnail),
        "menu:file" => Some(AwaitMode::File),
        "menu:photo" => Some(AwaitMode::Photo),
        "menu:capcut" => Some(AwaitMode::CapCut),
        "menu:mediafire" => Some(AwaitMode::MediaFire),
        "menu:spotify" => Some(AwaitMode::Spotify),
        "menu:apple" => Some(AwaitMode::AppleMusic),
        "menu:play" => Some(AwaitMode::Play),
        "menu:cari" => Some(AwaitMode::Cari),
        "menu:playlist" => Some(AwaitMode::Playlist),
        "menu:removebg" => Some(AwaitMode::RemoveBg),
        "menu:hd" => Some(AwaitMode::Hd(None)),
        "menu:sticker" => Some(AwaitMode::Sticker),
        "menu:lirik" => Some(AwaitMode::Lirik),
        "menu:sfx" => Some(AwaitMode::Sfx),
        "menu:ss" => Some(AwaitMode::Screenshot),
        "menu:pin" => Some(AwaitMode::Pin),
        "menu:qr" => Some(AwaitMode::Qr),
        "menu:ampreset" => Some(AwaitMode::AmPreset),
        "menu:amgen" => Some(AwaitMode::AmGen),
        "menu:findpreset" => Some(AwaitMode::FindPreset),
        "menu:bypass" => Some(AwaitMode::Bypass),
        "menu:facebook" => Some(AwaitMode::Facebook),
        "menu:twitter" => Some(AwaitMode::Twitter),
        "menu:soundcloud" => Some(AwaitMode::SoundCloud),
        "menu:gdrive" => Some(AwaitMode::GDrive),
        "menu:terabox" => Some(AwaitMode::Terabox),
        "menu:upload" => Some(AwaitMode::Upload),
        "menu:igstory" => Some(AwaitMode::IgStory),
        "menu:cekid" => Some(AwaitMode::Cekid),
        "menu:tomp3" => Some(AwaitMode::Tomp3),
        "menu:voicefx" => Some(AwaitMode::VoiceFx),
        "menu:lagu" => Some(AwaitMode::Lagu),
        "menu:cleanexif" => Some(AwaitMode::CleanExif),
        "menu:findcreator" => Some(AwaitMode::FindCreator),
        "menu:topdf" => Some(AwaitMode::Topdf),
        "menu:cekgambar" => Some(AwaitMode::CekGambar),
        "menu:cekaman" => Some(AwaitMode::CekAman),
        "menu:cekaislop" => Some(AwaitMode::CekAiSlop),
        "menu:google" => Some(AwaitMode::GoogleSearch),
        "menu:obflua" => Some(AwaitMode::ObfLua),
        "menu:tools" => Some(AwaitMode::UtilTools),
        "menu:email" => Some(AwaitMode::MemberEmailAddress),
        "menu:timpateks" => Some(AwaitMode::TimpaTeks),
        "menu:welcome" => Some(AwaitMode::Welcome),
        "menu:audiosticker" => Some(AwaitMode::AudioSticker),
        _ => None,
    }
}

/// v51: Menu Utama SATU halaman grup — tidak ada lagi halaman 2/3.
/// Tombol halaman lama dialihkan dengan ramah ke halaman utama (1).
const MENU_PAGE_COUNT: u8 = 1;

fn resolve_menu_callback(data: &str) -> Option<u8> {
    match data {
        "menu:p1" | "menu:main" => Some(1),
        // v51: halaman 2/3 tidak ada lagi (menu kini satu halaman grup) —
        // tombol lama (termasuk dari pesan lama) dialihkan ke halaman utama.
        "menu:p2" | "menu:more" | "menu:p3" | "menu:p4" | "menu:p5" | "menu:v10" | "menu:p6" => {
            Some(1)
        }
        _ => None,
    }
}

fn menu_nav_rows(page: u8, lang: Lang) -> Vec<Vec<InlineKeyboardButton>> {
    let p = page.clamp(1, MENU_PAGE_COUNT);
    let prev = if p == 1 { MENU_PAGE_COUNT } else { p - 1 };
    let next = if p == MENU_PAGE_COUNT { 1 } else { p + 1 };
    let mut nav = Vec::with_capacity(usize::from(MENU_PAGE_COUNT) + 2);
    nav.push(InlineKeyboardButton::callback(
        "◀️",
        format!("menu:p{prev}"),
    ));
    for n in 1..=MENU_PAGE_COUNT {
        let label = if n == p {
            format!("• {n} •")
        } else {
            format!("{n}")
        };
        nav.push(InlineKeyboardButton::callback(label, format!("menu:p{n}")));
    }
    nav.push(InlineKeyboardButton::callback(
        "▶️",
        format!("menu:p{next}"),
    ));
    vec![
        nav,
        vec![InlineKeyboardButton::callback(
            t(lang, "menu.btn.home"),
            "menu:p1",
        )],
    ]
}

/// Status mode hemat user (v36) untuk label tombol menu.
fn hemat_on(state: &AppState, uid: u64) -> bool {
    crate::lock_or_recover(&state.social).is_hemat(uid)
}

/// v51: daftar grup Menu Utama — (id grup, kunci label).
/// Label diurutkan abjad (tanpa emoji) dalam bahasa aktif saat render.
const MENU_GROUPS: &[(&str, &str)] = &[
    ("download", "menu.group.download"),
    ("musik", "menu.group.musik"),
    ("foto", "menu.group.foto"),
    ("game", "menu.group.game"),
    ("checker", "menu.group.checker"),
    ("kontrol", "menu.group.kontrol"),
];

/// Label grup (dipakai tombol grup + tombol kembali) — kunci literal
/// supaya tes paritas i18n memindai semuanya.
fn menu_group_label(lang: Lang, group: &str) -> &'static str {
    match group {
        "download" => t(lang, "menu.group.download"),
        "musik" => t(lang, "menu.group.musik"),
        "foto" => t(lang, "menu.group.foto"),
        "game" => t(lang, "menu.group.game"),
        "checker" => t(lang, "menu.group.checker"),
        _ => t(lang, "menu.group.kontrol"),
    }
}

/// Kunci urut abjad: label tanpa emoji di depan (karakter non-ASCII di
/// awal dilewati) + huruf kecil semua. "⬇️ Download Video" → "download video".
fn menu_sort_key(label: &str) -> String {
    label
        .chars()
        .skip_while(|c| !c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

/// Baris tombol grup di halaman utama (v51): 6 grup, 2 kolom,
/// diurutkan abjad menurut label tanpa emoji dalam bahasa aktif.
fn menu_group_rows(lang: Lang) -> Vec<Vec<InlineKeyboardButton>> {
    let mut groups: Vec<(&str, &str)> = MENU_GROUPS.to_vec();
    groups.sort_by_key(|(_, key)| menu_sort_key(t(lang, key)));
    groups
        .chunks(2)
        .map(|pair| {
            pair.iter()
                .map(|(id, key)| {
                    InlineKeyboardButton::callback(t(lang, key), format!("menu:g:{id}"))
                })
                .collect()
        })
        .collect()
}

/// v51: isi tiap grup — (kunci label, callback). Diurutkan abjad saat
/// render (bukan hardcode urutan), supaya fitur baru otomatis masuk
/// urutan yang benar. Label tetap yang sudah dikenal user.
/// Grup "checker" tidak ada di sini — pemilihnya memakai stub publik
/// `telegram_checker_picker_kb` (tautan bot resmi + /cekid).
const MENU_GROUP_FEATURES: &[(&str, &[(&str, &str)])] = &[
    (
        "download",
        &[
            ("menu.btn.dl_video", "menu:download"),
            ("menu.btn.dl_audio", "menu:audio"),
            ("menu.btn.dl_photo", "menu:photo"),
            ("menu.btn.dl_thumb", "menu:thumb"),
            ("menu.btn.capcut", "menu:capcut"),
            ("menu.btn.mediafire", "menu:mediafire"),
            ("menu.btn.dl_file", "menu:file"),
            ("menu.btn.info", "menu:info"),
            ("menu.btn.facebook", "menu:facebook"),
            ("menu.btn.twitter", "menu:twitter"),
            ("menu.btn.soundcloud", "menu:soundcloud"),
            ("menu.btn.gdrive", "menu:gdrive"),
            ("menu.btn.stream", "menu:stream"),
            ("menu.btn.terabox", "menu:terabox"),
            ("menu.btn.upload", "menu:upload"),
        ],
    ),
    (
        "musik",
        &[
            ("menu.btn.spotify", "menu:spotify"),
            ("menu.btn.apple", "menu:apple"),
            ("menu.btn.play", "menu:play"),
            ("menu.btn.cari", "menu:cari"),
            ("menu.btn.playlist", "menu:playlist"),
            ("menu.btn.lirik", "menu:lirik"),
            ("menu.btn.sfx", "menu:sfx"),
            ("menu.btn.tomp3", "menu:tomp3"),
            ("menu.btn.lagu", "menu:lagu"),
            ("menu.btn.voicefx", "menu:voicefx"),
        ],
    ),
    (
        "foto",
        &[
            ("menu.btn.removebg", "menu:removebg"),
            ("menu.btn.hd", "menu:hd"),
            ("menu.btn.sticker", "menu:sticker"),
            ("menu.btn.pin", "menu:pin"),
            ("menu.btn.ss", "menu:ss"),
            ("menu.btn.qr", "menu:qr"),
            ("menu.btn.canvas", "menu:canvas"),
            ("menu.btn.bypass", "menu:bypass"),
            ("menu.btn.ampreset", "menu:ampreset"),
            ("menu.btn.findpreset", "menu:findpreset"),
            ("menu.btn.amgen", "menu:amgen"),
            ("menu.btn.cleanexif", "menu:cleanexif"),
            ("menu.btn.findcreator", "menu:findcreator"),
            ("menu.btn.topdf", "menu:topdf"),
            ("menu.btn.cekgambar", "menu:cekgambar"),
            ("menu.btn.cekaman", "menu:cekaman"),
            ("menu.btn.cekaislop", "menu:cekaislop"),
            ("menu.btn.google", "menu:google"),
            ("menu.btn.obflua", "menu:obflua"),
            ("menu.btn.tools", "menu:tools"),
            ("menu.btn.timpateks", "menu:timpateks"),
            ("menu.btn.welcome", "menu:welcome"),
            ("menu.btn.audiosticker", "menu:audiosticker"),
        ],
    ),
    (
        "game",
        &[
            ("menu.btn.stalkgame", "menu:stalkgame"),
            ("menu.btn.stalk", "menu:stalk"),
            ("menu.btn.tempmail", "menu:tempmail"),
            // v51: IG Story sebelumnya hanya ada di pemilih Cek Profil —
            // kini juga 2 ketuk dari halaman utama lewat grup ini.
            ("tool.soc_igstory", "menu:igstory"),
        ],
    ),
    (
        "kontrol",
        &[
            ("menu.btn.status", "menu:status"),
            ("menu.btn.cancel", "menu:cancel"),
            ("menu.btn.help", "menu:help"),
            ("menu.btn.daftar", "menu:daftar"),
            ("member.btn_panel", "menu:member"),
            ("menu.btn.email", "menu:email"),
            ("menu.btn.ping", "menu:ping"),
            ("menu.btn.hemat_off", "menu:hemat"),
            ("menu.btn.share", "menu:share"),
            ("menu.btn.rate", "menu:rate"),
            ("menu.btn.update", "menu:update"),
            ("menu.btn.reset", "menu:reset"),
            ("menu.btn.cekblokir", "menu:cekblokir"),
            ("menu.btn.ajukan", "menu:ajukan"),
            ("menu.btn.language", "menu:language"),
            ("menu.btn.botinfo", "menu:botinfo"),
        ],
    ),
];

/// Keyboard halaman grup (v51). `group_page` 1-based; grup dengan >14
/// tombol dipecah jadi beberapa halaman (Foto & Desain, 22 tombol → 11+11).
/// Grup tak dikenal → keyboard halaman utama (tombol lama yang kedaluwarsa
/// tidak boleh jadi tombol mati).
fn menu_group_kb(group: &str, group_page: u8, lang: Lang, hemat_on: bool) -> InlineKeyboardMarkup {
    let Some((_, features)) = MENU_GROUP_FEATURES.iter().find(|(id, _)| *id == group) else {
        return menu_page_kb(1, lang, hemat_on);
    };
    let mut items: Vec<(&str, &str)> = features.to_vec();
    items.sort_by_key(|(key, _)| menu_sort_key(t(lang, key)));
    const GROUP_PAGE_SIZE: usize = 14;
    let total_pages = items.len().div_ceil(GROUP_PAGE_SIZE);
    let page = usize::from(group_page.clamp(1, total_pages.max(1) as u8));
    let start = (page - 1) * GROUP_PAGE_SIZE;
    let page_items = &items[start..(start + GROUP_PAGE_SIZE).min(items.len())];
    let mut rows: Vec<Vec<InlineKeyboardButton>> = page_items
        .chunks(2)
        .map(|pair| {
            pair.iter()
                .map(|(key, cb)| {
                    let label = if *cb == "menu:hemat" {
                        t(
                            lang,
                            if hemat_on {
                                "menu.btn.hemat_on"
                            } else {
                                "menu.btn.hemat_off"
                            },
                        )
                    } else {
                        t(lang, key)
                    };
                    InlineKeyboardButton::callback(label, (*cb).to_string())
                })
                .collect()
        })
        .collect();
    if total_pages > 1 {
        let mut nav = Vec::with_capacity(total_pages + 2);
        nav.push(InlineKeyboardButton::callback(
            "◀️",
            format!(
                "menu:g:{group}:{}",
                if page == 1 { total_pages } else { page - 1 }
            ),
        ));
        for n in 1..=total_pages {
            let label = if n == page {
                format!("• {n} •")
            } else {
                format!("{n}")
            };
            nav.push(InlineKeyboardButton::callback(
                label,
                format!("menu:g:{group}:{n}"),
            ));
        }
        nav.push(InlineKeyboardButton::callback(
            "▶️",
            format!(
                "menu:g:{group}:{}",
                if page == total_pages { 1 } else { page + 1 }
            ),
        ));
        rows.push(nav);
    }
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.home"),
        "menu:p1",
    )]);
    InlineKeyboardMarkup::new(rows)
}

fn menu_page_kb(_page: u8, lang: Lang, _hemat_on: bool) -> InlineKeyboardMarkup {
    // v51: halaman utama HANYA berisi tombol grup (diurutkan abjad) +
    // baris navigasi yang sudah ada. Nomor halaman & Hemat tidak lagi
    // dipakai di sini (Hemat pindah ke grup Kontrol).
    let mut rows = menu_group_rows(lang);
    rows.extend(menu_nav_rows(1, lang));
    InlineKeyboardMarkup::new(rows)
}

fn menu_page_text(
    _page: u8,
    lang: Lang,
    max_mb: u64,
    public_mode: bool,
    username: Option<&str>,
) -> String {
    // v51: satu halaman grup — nomor halaman tidak lagi dipakai.
    // Kunci menu.page2/page3 tetap ada di tabel i18n (dipakai tes paritas),
    // tapi tidak lagi dirender.
    let mode_note = if public_mode {
        t(lang, "menu.mode_note_public")
    } else {
        t(lang, "menu.mode_note_private")
    };
    tf(
        lang,
        "menu.page1",
        &[
            BOT_NAME,
            &max_mb.to_string(),
            mode_note,
            &identity::official_footer(username, lang),
        ],
    )
}

fn main_menu_kb(lang: Lang, hemat_on: bool) -> InlineKeyboardMarkup {
    menu_page_kb(1, lang, hemat_on)
}

pub(crate) fn back_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.home"),
        "menu:main",
    )]])
}

/// Keyboard "Coba lagi" (v32, no. 61) untuk pesan unduhan gagal: tombol
/// retry membawa id pendek tugas gagal + tombol kembali ke menu utama.
fn retry_kb(lang: Lang, retry_id: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            t(lang, "retry.button"),
            format!("retry:{retry_id}"),
        )],
        vec![InlineKeyboardButton::callback(
            t(lang, "menu.btn.home"),
            "menu:main",
        )],
    ])
}

/// Keyboard untuk pesan gagal unduhan: tombol "Coba lagi" (parameter tugas
/// disimpan di memori, TTL 1 jam) + tombol menu. Dipakai semua jalur gagal
/// `run_job`/`start_info` — satu implementasi bersama, bukan tambalan per tool.
fn failed_dl_kb(state: &AppState, job: FailedJob, uid: u64, lang: Lang) -> InlineKeyboardMarkup {
    let id = state.put_failed_job(job, uid);
    retry_kb(lang, &id)
}

/// Keputusan throttle laporan error (v36, no. 130): `true` bila laporan
/// untuk kunci `tool:jenis` ini boleh dikirim sekarang (belum ada laporan
/// <1 jam), sekaligus mencatat waktu laporan. Dipisah dari pengiriman agar
/// bisa dites tanpa jaringan.
fn error_report_due(map: &mut HashMap<String, Instant>, key: &str, now: Instant) -> bool {
    if let Some(&t) = map.get(key) {
        if now.duration_since(t) < Duration::from_secs(3600) {
            return false;
        }
    }
    map.insert(key.to_string(), now);
    true
}

/// Jenis error singkat untuk deduplikasi laporan owner (v36): nama varian
/// saja, TANPA pesan/URL/detail (bisa berisi data sensitif).
fn error_kind(err: &anyhow::Error) -> String {
    if let Some(e) = err.downcast_ref::<OmnigetError>() {
        return match e {
            OmnigetError::Cancelled => "cancelled".into(),
            OmnigetError::Timeout => "timeout".into(),
        };
    }
    if let Some(e) = err.downcast_ref::<tiiezhu::TiiezhuClientError>() {
        return format!(
            "api:{}:{}",
            e.status,
            e.code.as_deref().unwrap_or("unknown")
        );
    }
    "other".into()
}

/// Kirim DM ke semua admin (v36): dipakai /ajukan & laporan error.
/// Gagal kirim diabaikan (owner mungkin belum /start bot).
pub(crate) async fn dm_all_admins(bot: &Bot, state: &AppState, text: String) {
    for id in state
        .config
        .allowed_user_ids
        .iter()
        .copied()
        .collect::<Vec<_>>()
    {
        let _ = bot.send_message(ChatId(id as i64), text.clone()).await;
    }
}

/// Pesan "kuota habis" (v36): dipakai handler API langsung yang memakai
/// `try_add_quota_only` (tanpa begin_job).
pub(crate) async fn send_quota_blocked(
    bot: &Bot,
    chat: ChatId,
    state: &AppState,
    uid: u64,
    limit: u32,
    lang: Lang,
) {
    let is_member = crate::lock_or_recover(&state.social).is_member(uid);
    let _ = bot
        .send_message(chat, social_ui::exhausted_text(lang, limit, is_member))
        .reply_markup(social_ui::exhausted_kb(lang, is_member))
        .await;
}

/// Gate kuota ringan (v36): `true` = lanjut, `false` = kuota habis dan
/// pesan sudah dikirim. Dipakai handler API langsung di tool_handlers.rs.
pub(crate) async fn check_quota_only(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    state: &Arc<AppState>,
    lang: Lang,
) -> bool {
    match state.try_add_quota_only(uid) {
        Ok(()) => true,
        Err(JobGuardBlock::DailyQuota { limit }) => {
            send_quota_blocked(bot, chat, state, uid, limit, lang).await;
            false
        }
        // try_add_quota_only tidak pernah mengembalikan varian lain;
        // bila ada, izinkan lewat (bukan alasan memblokir panggilan API).
        Err(_) => true,
    }
}

/// Pesan maintenance untuk pengguna biasa (v32, no. 71); `None` bila
/// maintenance mati atau user adalah owner (owner tetap bisa memakai bot).
fn maintenance_notice(state: &AppState, uid: u64, lang: Lang) -> Option<String> {
    if state.config.is_admin(uid) {
        return None;
    }
    let m = crate::lock_or_recover(&state.maintenance);
    m.active_message()
        .map(|msg| tf(lang, "maint.notice", &[msg]))
}

/// Apakah tur onboarding ditampilkan setelah pemilih bahasa pertama.
/// Hanya pengguna yang BARU saja memilih bahasa pertama kali (dari
/// /start) dan belum onboarded — pengguna lama tidak pernah melihatnya.
fn show_onboarding_after_first_lang(from_start: bool, onboarded: bool) -> bool {
    from_start && !onboarded
}

/// Keyboard satu langkah onboarding (v32, no. 67): tombol Lanjut ke langkah
/// berikut + tombol Lewati di setiap langkah.
fn onboarding_kb(lang: Lang, next: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            t(lang, "onb.next"),
            format!("onb:{next}"),
        )],
        vec![InlineKeyboardButton::callback(
            t(lang, "onb.skip"),
            "onb:skip",
        )],
    ])
}

fn language_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(t(lang, "lang.id_button"), "lang:id"),
            InlineKeyboardButton::callback(t(lang, "lang.en_button"), "lang:en"),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "menu.btn.home"),
            "menu:main",
        )],
    ])
}

/// Pemilih bahasa pertama kali (v31, setelah /start): tanpa tombol Home —
/// user memilih dulu sebelum masuk intro.
fn language_kb_first(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(t(lang, "lang.id_button"), "lang:id:start"),
        InlineKeyboardButton::callback(t(lang, "lang.en_button"), "lang:en:start"),
    ]])
}

fn start_verify_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.verify"),
        "verify:run",
    )]])
}

fn open_menu_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.open_menu"),
        "menu:main",
    )]])
}

fn evaluate_verify_run(
    lang: Lang,
    expected: Option<&str>,
    actual: Option<&str>,
) -> (String, Option<InlineKeyboardMarkup>) {
    match identity::verify_username_in(expected, actual, lang) {
        Ok(()) => (
            identity::verify_text(actual, lang),
            Some(open_menu_kb(lang)),
        ),
        Err(e) => (
            tf(
                lang,
                "identity.verify_failed",
                &[&errsafe::safe_err(&e).to_string()],
            ),
            None,
        ),
    }
}

fn public_rules_text(lang: Lang, max_mb: u64, daily_limit: Option<u32>) -> String {
    let daily = daily_limit.map_or_else(
        || t(lang, "rules.daily_unlimited").to_string(),
        |n| tf(lang, "rules.daily_n", &[&n.to_string()]),
    );
    format!(
        "{}\n{}\n{daily}\n{}",
        t(lang, "rules.queue"),
        t(lang, "rules.cooldown"),
        tf(lang, "rules.max_file", &[&max_mb.to_string()])
    )
}

fn start_text(
    lang: Lang,
    max_mb: u64,
    public_mode: bool,
    daily_limit: Option<u32>,
    username: Option<&str>,
) -> String {
    let rules = if public_mode {
        tf(
            lang,
            "start.rules_public_head",
            &[&public_rules_text(lang, max_mb, daily_limit)],
        )
    } else {
        tf(lang, "start.rules_private", &[&max_mb.to_string()])
    };
    format!(
        "{}\n\n{}\n\n{}\n\n{}{}\n{}{}",
        tf(lang, "start.intro", &[BOT_NAME, BOT_VERSION]),
        t(lang, "start.what"),
        t(lang, "start.steps"),
        t(lang, "start.pages"),
        rules,
        t(lang, "start.privacy_line"),
        identity::official_footer(username, lang)
    )
}

/// Teks /help penuh (hanya dipakai tes: produksi mengirim 2 bagian via
/// [`help_text_parts`] karena batas 4.096 karakter Telegram).
#[cfg(test)]
fn help_text(
    lang: Lang,
    max_mb: u64,
    public_mode: bool,
    daily_limit: Option<u32>,
    username: Option<&str>,
) -> String {
    let (a, b) = help_text_parts(lang, max_mb, public_mode, daily_limit, username);
    format!("{a}\n\n{b}")
}

/// /help dikirim sebagai 2 pesan (v36): teks penuh 82 perintah (~5,5 ribu
/// karakter) melebihi batas 4.096 karakter Telegram. Bagian 1 = intro +
/// hal.1 + hal.2, bagian 2 = hal.3 + catatan + privasi; masing-masing
/// di bawah batas di kedua bahasa.
fn help_text_parts(
    lang: Lang,
    max_mb: u64,
    public_mode: bool,
    daily_limit: Option<u32>,
    username: Option<&str>,
) -> (String, String) {
    let public_rules = if public_mode {
        tf(
            lang,
            "help.rules_public_head",
            &[&public_rules_text(lang, max_mb, daily_limit)],
        )
    } else {
        String::new()
    };
    let intro = tf(lang, "help.intro", &[BOT_NAME, BOT_VERSION]);
    let p1 = t(lang, "help.p1");
    let p2 = t(lang, "help.p2");
    let p3 = tf(
        lang,
        "help.p3",
        &[
            &max_mb.to_string(),
            &identity::official_footer(username, lang),
        ],
    );
    let note = tf(
        lang,
        "help.note",
        &[
            &max_mb.to_string(),
            &guard::MAX_TEXT_LEN.to_string(),
            &public_rules,
        ],
    );
    let privacy = t(lang, "help.privacy_line");
    (
        format!("{intro}\n\n{p1}\n\n{p2}"),
        format!("{p3}\n\n{note}{privacy}"),
    )
}

fn prompt_text(lang: Lang, mode: AwaitMode) -> &'static str {
    match mode {
        AwaitMode::Download => t(lang, "prompt.download"),
        AwaitMode::Info => t(lang, "prompt.info"),
        AwaitMode::Audio => t(lang, "prompt.audio"),
        AwaitMode::Thumbnail => t(lang, "prompt.thumbnail"),
        AwaitMode::File => t(lang, "prompt.file"),
        AwaitMode::Photo => t(lang, "prompt.photo"),
        AwaitMode::CapCut => t(lang, "prompt.capcut"),
        AwaitMode::MediaFire => t(lang, "prompt.mediafire"),
        AwaitMode::Spotify => t(lang, "prompt.spotify"),
        AwaitMode::AppleMusic => t(lang, "prompt.apple"),
        AwaitMode::Play => t(lang, "prompt.play"),
        AwaitMode::Cari => t(lang, "prompt.cari"),
        AwaitMode::Playlist => t(lang, "prompt.playlist"),
        AwaitMode::RemoveBg => t(lang, "prompt.removebg"),
        AwaitMode::Hd(Some(4)) => t(lang, "prompt.hd4"),
        AwaitMode::Hd(_) => t(lang, "prompt.hd"),
        AwaitMode::Sticker => t(lang, "prompt.sticker"),
        AwaitMode::Lirik => t(lang, "prompt.lirik"),
        AwaitMode::Sfx => t(lang, "prompt.sfx"),
        AwaitMode::Screenshot => t(lang, "prompt.screenshot"),
        AwaitMode::Pin => t(lang, "prompt.pin"),
        AwaitMode::Qr => t(lang, "prompt.qr"),
        AwaitMode::Bypass => t(lang, "prompt.bypass"),
        AwaitMode::AmPreset => t(lang, "prompt.ampreset"),
        AwaitMode::AmGen => t(lang, "prompt.amgen"),
        AwaitMode::FindPreset => t(lang, "prompt.findpreset"),
        AwaitMode::StalkGame(GamePlatform::FreeFire) => t(lang, "prompt.stalkgame_ff"),
        AwaitMode::StalkGame(GamePlatform::MobileLegends) => t(lang, "prompt.stalkgame_ml"),
        AwaitMode::StalkGame(GamePlatform::Roblox) => t(lang, "prompt.stalkgame_roblox"),
        AwaitMode::StalkGame(GamePlatform::Genshin) => t(lang, "prompt.stalkgame_genshin"),
        AwaitMode::StalkGame(GamePlatform::Hsr) => t(lang, "prompt.stalkgame_hsr"),
        AwaitMode::StalkSocial(SocialPlatform::Instagram) => t(lang, "prompt.stalk_ig"),
        AwaitMode::StalkSocial(SocialPlatform::TikTok) => t(lang, "prompt.stalk_tiktok"),
        AwaitMode::StalkSocial(SocialPlatform::Twitter) => t(lang, "prompt.stalk_twitter"),
        AwaitMode::StalkSocial(SocialPlatform::GitHub) => t(lang, "prompt.stalk_github"),
        AwaitMode::StalkSocial(SocialPlatform::YouTube) => t(lang, "prompt.stalk_youtube"),
        AwaitMode::StalkSocial(SocialPlatform::Spotify) => t(lang, "prompt.stalk_spotify"),
        AwaitMode::StalkSocial(SocialPlatform::Telegram) => t(lang, "prompt.stalk_telegram"),
        AwaitMode::StalkSocial(SocialPlatform::Discord) => t(lang, "prompt.stalk_discord"),
        AwaitMode::IgStory => t(lang, "prompt.igstory"),
        AwaitMode::Cekid => t(lang, "cekid.prompt"),
        AwaitMode::Canvas(CanvasKind::Brat) => t(lang, "prompt.canvas_brat"),
        AwaitMode::Canvas(CanvasKind::BratVid) => t(lang, "prompt.canvas_bratvid"),
        AwaitMode::Canvas(CanvasKind::Iqc) => t(lang, "prompt.canvas_iqc"),
        AwaitMode::Canvas(CanvasKind::Wmp1) => t(lang, "prompt.canvas_wmp1"),
        AwaitMode::Canvas(CanvasKind::Wmp2) => t(lang, "prompt.canvas_wmp2"),
        AwaitMode::Canvas(CanvasKind::Nokia) => t(lang, "prompt.canvas_nokia"),
        AwaitMode::Canvas(CanvasKind::FakeFf) => t(lang, "prompt.canvas_fakeff"),
        AwaitMode::Canvas(CanvasKind::FakeFfDuo) => t(lang, "prompt.canvas_fakeffduo"),
        AwaitMode::Terabox => t(lang, "prompt.terabox"),
        AwaitMode::Facebook => t(lang, "prompt.facebook"),
        AwaitMode::Twitter => t(lang, "prompt.twitter"),
        AwaitMode::SoundCloud => t(lang, "prompt.soundcloud"),
        AwaitMode::GDrive => t(lang, "prompt.gdrive"),
        AwaitMode::Upload => t(lang, "prompt.upload"),
        AwaitMode::Stream => t(lang, "prompt.stream"),
        AwaitMode::Tomp3 => t(lang, "prompt.tomp3"),
        AwaitMode::VoiceFx => t(lang, "prompt.voicefx"),
        AwaitMode::CleanExif => t(lang, "prompt.cleanexif"),
        AwaitMode::Lagu => t(lang, "prompt.lagu"),
        AwaitMode::FindCreator => t(lang, "prompt.findcreator"),
        AwaitMode::Topdf => t(lang, "prompt.topdf"),
        AwaitMode::CekGambar => t(lang, "prompt.cekgambar"),
        AwaitMode::CekAman => t(lang, "prompt.cekaman"),
        AwaitMode::CekAiSlop => t(lang, "prompt.cekaislop"),
        AwaitMode::GoogleSearch => t(lang, "prompt.google"),
        AwaitMode::ObfLua => t(lang, "prompt.obflua"),
        AwaitMode::UtilTools => t(lang, "tools.help"),
        AwaitMode::TimpaTeks => t(lang, "prompt.timpateks"),
        AwaitMode::Welcome => t(lang, "prompt.welcome"),
        AwaitMode::AudioSticker => t(lang, "prompt.audiosticker"),
        AwaitMode::AjukanReason => t(lang, "prompt.ajukan"),
        AwaitMode::TempMailRestore => t(lang, "tool.tempmail_restore_prompt"),
        AwaitMode::RateNote(_) => t(lang, "prompt.rate_note"),
        AwaitMode::SaluranForward => t(lang, "saluran.prompt"),
        AwaitMode::MintaFriendTarget => t(lang, "prompt.minta_friend_target"),
        AwaitMode::MintaReasonOwner => t(lang, "prompt.minta_reason_owner"),
        AwaitMode::MintaReasonFriend(_) => t(lang, "prompt.minta_reason_friend"),
        AwaitMode::KirimTarget => t(lang, "prompt.kirim_target"),
        AwaitMode::KirimAmount(_) => t(lang, "prompt.kirim_amount"),
        AwaitMode::OwnerSendTarget => t(lang, "prompt.owner_send_target"),
        AwaitMode::OwnerSendAmount(_) => t(lang, "prompt.owner_send_amount"),
        AwaitMode::LaporFeature => t(lang, "prompt.lapor_feature"),
        AwaitMode::LaporResult => t(lang, "prompt.lapor_result"),
        AwaitMode::OwnerCodeCustom => t(lang, "prompt.owner_code_custom"),
        AwaitMode::OwnerBlacklistTarget => t(lang, "prompt.owner_blacklist_target"),
        AwaitMode::RedeemCode => t(lang, "prompt.redeem_code"),
        AwaitMode::MemberSendTarget => t(lang, "member.send_target"),
        AwaitMode::MemberSendAmount(_) => t(lang, "member.prompt_send_amount"),
        AwaitMode::MemberRequestTarget => t(lang, "member.request_target"),
        AwaitMode::MemberRequestAmount(_) => t(lang, "member.prompt_send_amount"),
        AwaitMode::MemberRequestNote(_, _) => t(lang, "member.prompt_request_note"),
        AwaitMode::MemberRedeemCode => t(lang, "member.redeem_code"),
        AwaitMode::MemberBugFeature => t(lang, "member.bug_feature"),
        AwaitMode::MemberBugResult(_) => t(lang, "member.bug_result"),
        AwaitMode::MemberBugDesc(_, _) => t(lang, "member.bug_desc"),
        AwaitMode::MemberKeyQuotaAmount(_, _) => t(lang, "member.prompt_keyquota_amount"),
        AwaitMode::MemberKeyQuotaDuration(_, _, _) => t(lang, "member.prompt_keyquota_duration"),
        AwaitMode::MemberKeyQuotaNote(_, _, _, _) => t(lang, "member.prompt_keyquota_note"),
        AwaitMode::MemberEmailAddress => t(lang, "email.prompt"),
        AwaitMode::MemberEmailOtp(_) => t(lang, "email.prompt_otp"),
    }
}

#[allow(clippy::too_many_arguments)] // handler teloxide: banyak konteks wajib
async fn send_menu(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    max_mb: u64,
    public_mode: bool,
    username: Option<&str>,
    lang: Lang,
    state: &AppState,
) -> ResponseResult<()> {
    bot.send_message(chat, menu_page_text(1, lang, max_mb, public_mode, username))
        .reply_markup(main_menu_kb(lang, hemat_on(state, uid)))
        .await?;
    Ok(())
}

/// Balik mode hemat user (v36, no. 87); kembalikan status baru.
fn toggle_hemat(state: &AppState, uid: u64) -> bool {
    let mut store = crate::lock_or_recover(&state.social);
    let cur = store.is_hemat(uid);
    store.set_hemat(uid, !cur, social::now_unix());
    !cur
}

/// Tautan bagikan bot (v36, no. 114): username aktif bila ada, fallback
/// ke username bot publik yang diketahui.
fn share_link(state: &AppState) -> String {
    match state.bot_username.as_deref() {
        Some(u) => format!("https://t.me/{u}"),
        None => "https://t.me/freetools_app_bot".to_string(),
    }
}

/// Pesan status server (v36, no. 84): latensi /health API + uptime bot.
async fn send_ping(
    bot: &Bot,
    chat: ChatId,
    state: &Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let uptime = fmt_dur(state.started_at.elapsed().as_secs_f64());
    let text = if !state.tiiezhu.has_url() {
        tf(lang, "tool.ping_api_unset", &[BOT_VERSION, &uptime])
    } else {
        let cancel = CancellationToken::new();
        let start = Instant::now();
        match tokio::time::timeout(Duration::from_secs(10), state.tiiezhu.health(&cancel)).await {
            Ok(Ok(h)) => tf(
                lang,
                "tool.ping_text",
                &[
                    &h.version,
                    &start.elapsed().as_millis().to_string(),
                    BOT_VERSION,
                    &uptime,
                    match (lang, state.config.public_mode) {
                        (Lang::Id, true) => "publik",
                        (Lang::Id, false) => "privat",
                        (_, true) => "public",
                        (_, false) => "private",
                    },
                ],
            ),
            Ok(Err(e)) => tf(
                lang,
                "tool.ping_api_down",
                &[&errsafe::safe_err(&e), BOT_VERSION, &uptime],
            ),
            Err(_) => tf(
                lang,
                "tool.ping_api_down",
                &["timeout 10 dtk", BOT_VERSION, &uptime],
            ),
        }
    };
    bot.send_message(chat, text).await?;
    Ok(())
}

/// Parameter kartu /botinfo — dipisah supaya format bisa dites tanpa AppState.
/// v43: ping API + versi API DIHAPUS dari kartu (permintaan user); yang
/// tersisa hanya identitas bot, total fitur, versi bot, uptime, maintenance.
pub(crate) struct BotInfoParams<'a> {
    pub(crate) bot_name: &'a str,
    pub(crate) username: Option<&'a str>,
    pub(crate) bot_id: Option<u64>,
    pub(crate) total_features: usize,
    pub(crate) uptime: String,
    pub(crate) maintenance_on: bool,
}

/// Kartu identitas bot (v41, /botinfo; v43: tanpa ping & versi API).
/// TANPA info api-key apa pun: tidak ada nama key, sisa kuota, ID key,
/// atau batas key — perintah ini BUKAN /status. Nama owner "Tiiezhu"
/// (nama publik bot ini, sama seperti /start); ID bot hanya tampil bila
/// getMe berhasil saat startup.
pub(crate) fn format_botinfo_card(lang: Lang, p: &BotInfoParams<'_>) -> String {
    let username = p.username.unwrap_or("freetools_app_bot");
    let maintenance = t(
        lang,
        if p.maintenance_on {
            "tool.botinfo_maintenance_on"
        } else {
            "tool.botinfo_maintenance_off"
        },
    );
    match p.bot_id {
        Some(id) => tf(
            lang,
            "tool.botinfo_text",
            &[
                p.bot_name,
                username,
                &id.to_string(),
                "Tiiezhu",
                &p.total_features.to_string(),
                BOT_VERSION,
                &p.uptime,
                maintenance,
            ],
        ),
        None => tf(
            lang,
            "tool.botinfo_text_noid",
            &[
                p.bot_name,
                username,
                "Tiiezhu",
                &p.total_features.to_string(),
                BOT_VERSION,
                &p.uptime,
                maintenance,
            ],
        ),
    }
}

/// Tombol di bawah kartu /botinfo: hanya "🌐 Website" (tombol Owner
/// dihapus v60 atas keputusan owner).
pub(crate) fn botinfo_kb(lang: Lang) -> InlineKeyboardMarkup {
    let website_btn = match reqwest::Url::parse("https://tiiezhu.my.id") {
        Ok(url) => InlineKeyboardButton::url(t(lang, "menu.btn.botinfo_website"), url),
        Err(_) => {
            InlineKeyboardButton::callback(t(lang, "menu.btn.botinfo_website"), "menu:botinfo")
        }
    };
    InlineKeyboardMarkup::new([[website_btn]])
}

/// Kirim kartu /botinfo (v41; v60: tombol Website saja di bawah kartu).
async fn send_botinfo(
    bot: &Bot,
    chat: ChatId,
    state: &Arc<AppState>,
    lang: Lang,
) -> ResponseResult<()> {
    let uptime = fmt_dur(state.started_at.elapsed().as_secs_f64());
    let maintenance_on = crate::lock_or_recover(&state.maintenance).active;
    let text = format_botinfo_card(
        lang,
        &BotInfoParams {
            bot_name: BOT_NAME,
            username: state.bot_username.as_deref(),
            bot_id: state.bot_id,
            total_features: CANONICAL_COMMANDS.len(),
            uptime,
            maintenance_on,
        },
    );
    bot.send_message(chat, text)
        .reply_markup(botinfo_kb(lang))
        .await?;
    Ok(())
}

/// Keyboard pemilih bintang /rate (v43): ⭐1–⭐5.
pub(crate) fn rate_picker_kb(_lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback("⭐1", "rate:1"),
            InlineKeyboardButton::callback("⭐2", "rate:2"),
            InlineKeyboardButton::callback("⭐3", "rate:3"),
        ],
        vec![
            InlineKeyboardButton::callback("⭐4", "rate:4"),
            InlineKeyboardButton::callback("⭐5", "rate:5"),
        ],
    ])
}

/// Keyboard "Lewati" untuk langkah pendapat /rate (v43).
pub(crate) fn rate_skip_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new([[InlineKeyboardButton::callback(
        t(lang, "tool.rate_skip"),
        "rate:skip",
    )]])
}

/// Tampilkan pemilih bintang /rate (v43): dipakai `/rate` tanpa argumen
/// dan tombol menu "⭐ Beri Rating".
async fn send_rate_picker(bot: &Bot, chat: ChatId, lang: Lang) -> ResponseResult<()> {
    bot.send_message(chat, t(lang, "tool.rate_pick"))
        .reply_markup(rate_picker_kb(lang))
        .await?;
    Ok(())
}

/// Simpan rating + pendapat (v43): satu suara per user (yang lama
/// diganti, mengikuti `add_rating` v36), pendapat dibersihkan + dipotong
/// 200 karakter, lalu diteruskan ke owner bersama rating. Dipakai jalur
/// ketik `/rate <n> [catatan]`, tombol bintang, maupun "Lewati".
async fn submit_rating(
    bot: &Bot,
    chat: ChatId,
    state: &Arc<AppState>,
    uid: u64,
    stars: u8,
    note: &str,
    lang: Lang,
) -> ResponseResult<()> {
    state.clear_awaiting(uid);
    let note = social::sanitize_plain_text(note, 200, true);
    state
        .social
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .add_rating(uid, stars, &note, social::now_unix());
    let confirm = if note.is_empty() {
        tf(lang, "tool.rate_ok", &[&stars.to_string()])
    } else {
        tf(lang, "tool.rate_ok_note", &[&stars.to_string()])
    };
    bot.send_message(chat, confirm).await?;
    let owner_text = if note.is_empty() {
        tf(lang, "tool.rate_owner_nonote", &[&stars.to_string()])
    } else {
        tf(lang, "tool.rate_owner", &[&stars.to_string(), &note])
    };
    dm_all_admins(bot, state, owner_text).await;
    Ok(())
}

/// Pesan hitung mundur reset kuota harian 00.00 WIB (v36, no. 131).
async fn send_reset(
    bot: &Bot,
    chat: ChatId,
    state: &Arc<AppState>,
    uid: u64,
    lang: Lang,
) -> ResponseResult<()> {
    let now = social::now_unix();
    let next_reset = (current_wib_day() + 1) * SECS_PER_DAY - WIB_OFFSET_SECS;
    let countdown = fmt_dur(next_reset.saturating_sub(now) as f64);
    let used = state.daily_jobs_used(uid);
    let limit_suffix = match state.config.daily_job_limit() {
        Some(l) => format!(" / {l}"),
        None => String::new(),
    };
    bot.send_message(
        chat,
        tf(
            lang,
            "tool.reset_text",
            &[&countdown, &used.to_string(), &limit_suffix],
        ),
    )
    .await?;
    Ok(())
}

/// Kirim pengajuan buka blokir ke owner (v36, no. 151): maks 1/hari/user.
/// `reason` disanitasi di sini. JANGAN panggil endpoint unblacklist dari
/// bot — itu admin-only (butuh ADMIN_TOKEN yang tidak boleh disimpan bot).
async fn submit_appeal(
    bot: &Bot,
    chat: ChatId,
    state: &Arc<AppState>,
    uid: u64,
    reason: &str,
    lang: Lang,
) -> ResponseResult<()> {
    let reason = social::sanitize_plain_text(reason, 500, true);
    let can = {
        let store = crate::lock_or_recover(&state.social);
        store.can_appeal(uid, social::now_unix())
    };
    if !can {
        bot.send_message(chat, t(lang, "tool.ajukan_limit")).await?;
        return Ok(());
    }
    let label = {
        let store = crate::lock_or_recover(&state.social);
        store.format_user_label(uid)
    };
    let dashboard = tool_handlers::member_dashboard_url(state.config.tiiezhu_api_url.as_deref());
    let text = tf(lang, "tool.ajukan_owner", &[&label, &reason, &dashboard]);
    dm_all_admins(bot, state, text).await;
    {
        let mut store = crate::lock_or_recover(&state.social);
        store.record_appeal(uid, social::now_unix());
    }
    bot.send_message(chat, t(lang, "tool.ajukan_ok")).await?;
    Ok(())
}

/// Aksi tombol menu v36 tanpa AwaitMode (ping, hemat, share, rate, update,
/// reset, cekblokir, ajukan). Pesan dinamis dikirim baru supaya tidak
/// menimpa pesan menu; hemat mengedit pesan menu agar label tombol berubah.
#[allow(clippy::too_many_arguments)] // handler teloxide: banyak konteks wajib
async fn handle_menu_action(
    bot: &Bot,
    state: &Arc<AppState>,
    qid: teloxide::types::CallbackQueryId,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    action: &str,
    lang: Lang,
) -> ResponseResult<()> {
    match action {
        "ping" => {
            answer_callback_safe(bot, qid, None, false).await;
            send_ping(bot, chat, state, lang).await?;
        }
        // v41: kartu identitas bot (tanpa info api-key apa pun).
        "botinfo" => {
            answer_callback_safe(bot, qid, None, false).await;
            send_botinfo(bot, chat, state, lang).await?;
        }
        // v41: daftar mailbox temp mail.
        "tempmail" => {
            state.clear_awaiting(uid);
            answer_callback_safe(bot, qid, None, false).await;
            tool_handlers::show_tempmail_list(bot.clone(), chat, uid, state.clone(), lang).await?;
        }
        "hemat" => {
            let now_on = toggle_hemat(state, uid);
            answer_callback_safe(
                bot,
                qid,
                Some(t(
                    lang,
                    if now_on {
                        "tool.hemat_on"
                    } else {
                        "tool.hemat_off"
                    },
                )),
                false,
            )
            .await;
            // v51: Hemat tinggal di grup Kontrol — tetap di grup itu
            // setelah toggle (dulu halaman 3, sekarang grup kontrol).
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                tf(
                    lang,
                    "menu.group_page",
                    &[menu_group_label(lang, "kontrol")],
                ),
                menu_group_kb("kontrol", 1, lang, now_on),
            )
            .await;
        }
        "share" => {
            answer_callback_safe(bot, qid, None, false).await;
            let link = share_link(state);
            bot.send_message(chat, tf(lang, "tool.share_text", &[&link]))
                .await?;
        }
        "rate" => {
            answer_callback_safe(bot, qid, None, false).await;
            send_rate_picker(bot, chat, lang).await?;
        }
        "update" => {
            answer_callback_safe(bot, qid, None, false).await;
            bot.send_message(chat, tf(lang, "tool.update_text", &[BOT_VERSION]))
                .await?;
        }
        "reset" => {
            answer_callback_safe(bot, qid, None, false).await;
            send_reset(bot, chat, state, uid, lang).await?;
        }
        "cekblokir" => {
            answer_callback_safe(bot, qid, None, false).await;
            let text = check_block_status(state, uid).await;
            bot.send_message(chat, text).await?;
        }
        "ajukan" => {
            answer_callback_safe(bot, qid, None, false).await;
            state.set_awaiting(uid, AwaitMode::AjukanReason);
            prompt_for_input(bot, chat, AwaitMode::AjukanReason, lang).await?;
        }
        _ => {
            answer_callback_safe(bot, qid, Some(t(lang, "common.unknown_button")), false).await;
        }
    }
    Ok(())
}

/// Status blokir diri sendiri (v36, no. 150): via endpoint sesi anggota —
/// 403 `member_blacklisted` = diblokir, 404 `member_not_found` = tidak
/// diblokir (bukan member), sukses = tidak diblokir. Error lain / API
/// tidak dikonfigurasi → pesan "tidak dapat diperiksa".
async fn check_block_status(state: &Arc<AppState>, uid: u64) -> String {
    let lang = state.lang(uid);
    if !state.tiiezhu.has_url() {
        return t(lang, "tool.cekblokir_noapi").to_string();
    }
    let cancel = CancellationToken::new();
    match tokio::time::timeout(
        Duration::from_secs(15),
        state.tiiezhu.issue_member_session(uid as i64, &cancel),
    )
    .await
    {
        Ok(Ok(_)) => t(lang, "tool.cekblokir_ok").to_string(),
        Ok(Err(e)) => {
            if let Some(te) = e.downcast_ref::<tiiezhu::TiiezhuClientError>() {
                let code = te.code.as_deref().unwrap_or("");
                if te.status == 403 && code == "member_blacklisted" {
                    return t(lang, "tool.cekblokir_blocked").to_string();
                }
                if te.status == 404 && code == "member_not_found" {
                    return t(lang, "tool.cekblokir_ok").to_string();
                }
            }
            t(lang, "tool.cekblokir_unknown").to_string()
        }
        Err(_) => t(lang, "tool.cekblokir_unknown").to_string(),
    }
}

async fn prompt_for_input(
    bot: &Bot,
    chat: ChatId,
    mode: AwaitMode,
    lang: Lang,
) -> ResponseResult<()> {
    bot.send_message(chat, prompt_text(lang, mode.clone()))
        .reply_markup(mode_back_kb(mode, lang))
        .await?;
    Ok(())
}

/// Registers a job (enforcing public-mode per-user concurrency & cooldown limits),
/// sends the initial queue message, and returns `Some((JobCtx, CancellationToken, JobGuard))`.
/// Returns `Ok(None)` if blocked by per-user active job limit or cooldown (after notifying user).
pub(crate) async fn begin_job(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    label: String,
    initial_text: &str,
    state: Arc<AppState>,
) -> ResponseResult<Option<(JobCtx, CancellationToken, JobGuard)>> {
    let lang = state.lang(uid);
    let (job_id, cancel) = match state.try_add_job(uid, label) {
        Ok(pair) => pair,
        Err(JobGuardBlock::ActiveJobLimit) => {
            bot.send_message(chat, t(lang, "job.active_limit"))
                .reply_markup(back_kb(lang))
                .await?;
            return Ok(None);
        }
        Err(JobGuardBlock::DailyQuota { limit }) => {
            // v29: Guest → minta / daftar Member; Member → minta / donasi.
            let is_member = crate::lock_or_recover(&state.social).is_member(uid);
            bot.send_message(chat, social_ui::exhausted_text(lang, limit, is_member))
                .reply_markup(social_ui::exhausted_kb(lang, is_member))
                .await?;
            return Ok(None);
        }
        Err(JobGuardBlock::Cooldown { remaining_secs }) => {
            bot.send_message(
                chat,
                tf(lang, "job.cooldown", &[&remaining_secs.to_string()]),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(None);
        }
    };
    let guard = JobGuard::new(state.clone(), uid, job_id);
    let msg = bot
        .send_message(
            chat,
            tf(lang, "job.waiting", &[&job_id.to_string(), initial_text]),
        )
        .await?;
    let ctx = JobCtx {
        bot,
        chat,
        msg_id: msg.id,
        uid,
        job_id,
        state,
    };
    Ok(Some((ctx, cancel, guard)))
}

pub(crate) fn unique_temp_dir(base: &Path, prefix: &str, job_id: u64) -> PathBuf {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    base.join(format!("{prefix}_{job_id}_{ms}"))
}

fn cancel_list(state: &AppState, uid: u64, lang: Lang) -> (String, InlineKeyboardMarkup) {
    let map = crate::lock_or_recover(&state.jobs);
    let Some(list) = map.get(&uid).filter(|l| !l.is_empty()) else {
        return (t(lang, "cancel.none").into(), back_kb(lang));
    };
    let rows: Vec<String> = list
        .iter()
        .map(|j| {
            format!(
                "- #{} | {} | {}",
                j.id,
                stage_text(lang, &j.stage),
                truncate(&j.label, 50)
            )
        })
        .collect();
    let mut kb_rows: Vec<Vec<InlineKeyboardButton>> = list
        .iter()
        .map(|j| {
            vec![InlineKeyboardButton::callback(
                tf(lang, "cancel.btn", &[&j.id.to_string()]),
                format!("cancel:{}", j.id),
            )]
        })
        .collect();
    kb_rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.home"),
        "menu:main",
    )]);
    (
        tf(lang, "cancel.pick", &[&rows.join("\n")]),
        InlineKeyboardMarkup::new(kb_rows),
    )
}

async fn start_info(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    // v36: validasi ulang SSRF (DNS) di sini — URL bisa datang dari
    // callback/pending/retry, bukan hanya dari pesan yang lolos guard.
    let url = match ssrf::validate_public_url(raw).await {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "common.invalid_url",
                    &[&crate::errsafe::safe_err(&e).to_string()],
                ),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(());
        }
    };
    let status = bot.send_message(chat, t(lang, "job.fetching_info")).await?;
    tokio::spawn(async move {
        if ucdrive::is_ucdrive_url(&url) {
            let cancel = CancellationToken::new();
            match ucdrive::resolve_share(&url, &cancel).await {
                Ok(share) => {
                    let videos = ucdrive::select_video_files(&share.files);
                    if videos.is_empty() {
                        let _ = bot
                            .edit_message_text(chat, status.id, t(lang, "ucdrive.err_no_video"))
                            .reply_markup(stream::stream_result_kb(
                                lang,
                                Some(&share.target.share_url),
                            ))
                            .await;
                        return;
                    }
                    if hemat_on(&state, uid) {
                        let _ = bot.delete_message(chat, status.id).await;
                        let _ = start_dl(
                            bot,
                            chat,
                            uid,
                            &url,
                            DlReq {
                                quality: Some(360),
                                audio_only: false,
                            },
                            state,
                        )
                        .await;
                        return;
                    }
                    let cid = ucdrive::put_cached_share(share.clone(), videos.clone(), uid);
                    let _ = bot.delete_message(chat, status.id).await;
                    if videos.len() == 1 {
                        let f = &videos[0];
                        let info = MediaInfo {
                            url: share.target.share_url.clone(),
                            platform: "UC Drive".into(),
                            title: f.filename.clone(),
                            duration: f.duration_secs as f64,
                            uploader: share.title.clone(),
                            media_type: Some("video".into()),
                            format_count: 1,
                            thumbnail_url: f.thumbnail_url.clone(),
                            file_size_bytes: (f.size_bytes > 0).then_some(f.size_bytes),
                        };
                        let kb = ucdrive_single_info_kb(lang, &cid, &share.target.share_url);
                        let _ = bot
                            .send_message(chat, fmt_info(&info, state.config.max_file_mb, lang))
                            .reply_markup(kb)
                            .await;
                    } else {
                        let (text, kb) = format_ucdrive_info_picker(
                            lang,
                            &cid,
                            &share,
                            &videos,
                            state.config.max_file_bytes(),
                        );
                        let _ = bot.send_message(chat, text).reply_markup(kb).await;
                    }
                }
                Err(e) => {
                    let retry_id = state.put_failed_job(FailedJob::Info { url: url.clone() }, uid);
                    let _ = bot
                        .edit_message_text(
                            chat,
                            status.id,
                            tf(lang, "job.info_failed", &[&ucdrive::localize_err(lang, &e)]),
                        )
                        .reply_markup(retry_kb(lang, &retry_id))
                        .await;
                }
            }
            return;
        }

        let info_res = match omniget::run_info(&state.config.omniget_bin, &url).await {
            Ok(info) => Ok(info),
            Err(omniget_err) => {
                let cancel = CancellationToken::new();
                let api_info = if state.tiiezhu.is_configured() {
                    state
                        .tiiezhu
                        .download_info(&url, &cancel)
                        .await
                        .ok()
                        .map(|dl| {
                            let est_size = dl.formats.iter().filter_map(|f| f.filesize_bytes).max();
                            MediaInfo {
                                url: url.clone(),
                                platform: dl.extractor.unwrap_or_else(|| "Media".into()),
                                title: dl.title,
                                duration: dl.duration_seconds.unwrap_or(0) as f64,
                                uploader: dl.uploader.or(dl.channel).unwrap_or_else(|| "-".into()),
                                media_type: None,
                                format_count: dl
                                    .formats_count
                                    .max(usize::from(dl.direct_url.is_some())),
                                thumbnail_url: None,
                                file_size_bytes: est_size,
                            }
                        })
                } else {
                    None
                };
                if let Some(info) = api_info {
                    Ok(info)
                } else if let Ok(probe) = generic_video::probe_page(&url, &cancel).await {
                    Ok(MediaInfo {
                        url: url.clone(),
                        platform: "Web".into(),
                        title: probe.title,
                        duration: 0.0,
                        uploader: "-".into(),
                        media_type: Some("video".into()),
                        format_count: 1,
                        thumbnail_url: None,
                        file_size_bytes: None,
                    })
                } else {
                    Err(omniget_err)
                }
            }
        };
        match info_res {
            Ok(info) => {
                // v36 no. 87: mode hemat → langsung unduh 360p, tanpa
                // layar pilih resolusi.
                if hemat_on(&state, uid) {
                    let _ = bot.delete_message(chat, status.id).await;
                    let _ = start_dl(
                        bot,
                        chat,
                        uid,
                        &url,
                        DlReq {
                            quality: Some(360),
                            audio_only: false,
                        },
                        state,
                    )
                    .await;
                    return;
                }
                let id = state.put_pending(url, uid);
                let kb = InlineKeyboardMarkup::new(vec![
                    vec![
                        InlineKeyboardButton::callback("144p", format!("dl:144:{id}")),
                        InlineKeyboardButton::callback("240p", format!("dl:240:{id}")),
                        InlineKeyboardButton::callback("360p", format!("dl:360:{id}")),
                        InlineKeyboardButton::callback("480p", format!("dl:480:{id}")),
                    ],
                    vec![
                        InlineKeyboardButton::callback("720p", format!("dl:720:{id}")),
                        InlineKeyboardButton::callback("1080p", format!("dl:1080:{id}")),
                        InlineKeyboardButton::callback("1440p", format!("dl:1440:{id}")),
                        InlineKeyboardButton::callback("2160p 4K", format!("dl:2160:{id}")),
                    ],
                    vec![InlineKeyboardButton::callback(
                        t(lang, "job.info_audio_only"),
                        format!("dl:audio:{id}"),
                    )],
                    vec![InlineKeyboardButton::callback(
                        t(lang, "menu.btn.home"),
                        "menu:main",
                    )],
                ]);
                let _ = bot.delete_message(chat, status.id).await;
                let _ = bot
                    .send_message(chat, fmt_info(&info, state.config.max_file_mb, lang))
                    .reply_markup(kb)
                    .await;
            }
            Err(e) => {
                // v42 no. 130 (audit): info lookup gagal total (lokal +
                // fallback API) — laporkan ke owner, seperti kegagalan
                // unduhan di run_job. User tetap mendapat pesan + retry.
                state.report_error_to_owner(&bot, "info", &e).await;
                let msg = if matches!(
                    e.downcast_ref::<OmnigetError>(),
                    Some(OmnigetError::Timeout)
                ) {
                    t(lang, "job.info_timeout").into()
                } else {
                    tf(
                        lang,
                        "job.info_failed",
                        &[&crate::errsafe::safe_err(&e).to_string()],
                    )
                };
                // v32 no. 61: simpan tugas gagal → tombol "Coba lagi".
                let retry_id = state.put_failed_job(FailedJob::Info { url: url.clone() }, uid);
                let _ = bot
                    .edit_message_text(chat, status.id, msg)
                    .reply_markup(retry_kb(lang, &retry_id))
                    .await;
            }
        }
    });
    Ok(())
}

async fn start_thumbnail(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let url = match omniget::validate_url(raw) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "common.invalid_url",
                    &[&crate::errsafe::safe_err(&e).to_string()],
                ),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(());
        }
    };
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, url.clone(), "Thumbnail", state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let id = ctx.job_id;
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        ctx.stage(None, "Mengambil thumbnail");
        ctx.edit(&tf(lang, "job.thumb_fetch", &[&id.to_string()]))
            .await;
        let thumb_dir = unique_temp_dir(&ctx.state.config.download_dir, "thumb", id);
        let thumb_res = if ucdrive::is_ucdrive_url(&url) {
            fetch_ucdrive_thumbnail(&ctx, &url, &thumb_dir, &cancel).await
        } else {
            omniget::run_thumbnail(
                &ctx.state.config.ytdlp_bin,
                &ctx.state.config.ffmpeg_bin,
                &url,
                &thumb_dir,
                cancel,
            )
            .await
        };
        match thumb_res {
            Ok(path) => {
                let size = tokio::fs::metadata(&path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                if size == 0 {
                    ctx.edit_with_kb(
                        &tf(lang, "job.thumb_empty", &[&id.to_string()]),
                        back_kb(lang),
                    )
                    .await;
                } else if size > ctx.state.config.max_file_bytes() {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.thumb_too_big",
                            &[
                                &id.to_string(),
                                &format!("{:.1}", size as f64 / 1_048_576.0),
                                &ctx.state.config.max_file_mb.to_string(),
                            ],
                        ),
                        back_kb(lang),
                    )
                    .await;
                } else {
                    let caption = truncate(&format!("🖼️ Thumbnail\n{url}"), 1020);
                    let send = if size <= TELEGRAM_PHOTO_MAX_BYTES {
                        ctx.bot
                            .send_photo(ctx.chat, InputFile::file(&path))
                            .caption(caption)
                            .await
                    } else {
                        ctx.bot
                            .send_document(ctx.chat, InputFile::file(&path))
                            .caption(caption)
                            .await
                    };
                    match send {
                        Ok(_) => {
                            ctx.edit_with_kb(
                                &tf(lang, "job.thumb_sent", &[&id.to_string(), &fmt_bytes(size)]),
                                back_kb(lang),
                            )
                            .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.thumb_send_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
                                ),
                                back_kb(lang),
                            )
                            .await;
                        }
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), back_kb(lang))
                    .await;
            }
        }
        cleanup(None, &thumb_dir).await;
    });
    Ok(())
}

async fn start_photo(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let url = match omniget::validate_url(raw) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "common.invalid_url",
                    &[&crate::errsafe::safe_err(&e).to_string()],
                ),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(());
        }
    };
    let Some((ctx, cancel, guard)) = begin_job(bot, chat, uid, url.clone(), "Foto", state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, "Mengunduh foto");
        ctx.edit(&tf(lang, "job.photo_fetch", &[&id.to_string()]))
            .await;
        let photo_dir = unique_temp_dir(&cfg.download_dir, "photo", id);

        // Jika URL berasal dari Pinterest dan Tiiezhu API aktif, gunakan /v1/pinterest lebih dulu.
        let lower_url = url.to_ascii_lowercase();
        let is_pinterest = lower_url.contains("pin.it/") || lower_url.contains("pinterest.");
        if is_pinterest && ctx.state.tiiezhu.is_configured() {
            if let Ok(pin) = ctx.state.tiiezhu.resolve_pinterest(&url, &cancel).await {
                if let Some(img_url) = pin
                    .original_image_url
                    .as_deref()
                    .or(pin.image_url.as_deref())
                {
                    let cap = cfg.max_file_bytes().min(TELEGRAM_PHOTO_MAX_BYTES);
                    if let Ok(img) = ctx
                        .state
                        .tiiezhu
                        .download_image_bytes(img_url, cap, &cancel)
                        .await
                    {
                        let sz = fmt_bytes(img.bytes.len() as u64);
                        let fname = format!("pinterest.{}", img.ext);
                        let caption = truncate(&format!("🖼️ {}", pin.title), 1020);
                        match ctx
                            .bot
                            .send_photo(ctx.chat, InputFile::memory(img.bytes).file_name(fname))
                            .caption(caption)
                            .await
                        {
                            Ok(_) => {
                                ctx.edit_with_kb(
                                    &tf(lang, "job.photo_pin_done", &[&id.to_string(), &sz]),
                                    back_kb(lang),
                                )
                                .await;
                                cleanup(None, &photo_dir).await;
                                return;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %errsafe::safe_err(&e),
                                    "Gagal kirim foto Pinterest dari Tiiezhu API, fallback ke tools lokal"
                                );
                            }
                        }
                    }
                }
            }
        }

        match tools::download_photos(
            &ctx.state.http,
            &cfg.omniget_bin,
            &cfg.ytdlp_bin,
            &cfg.ffmpeg_bin,
            &url,
            &photo_dir,
            cfg.max_file_bytes(),
            &cancel,
        )
        .await
        {
            Ok(batch) => {
                let count = batch.files.len();
                ctx.stage(Some(batch.title.clone()), "Mengirim foto");
                ctx.edit(&tf(
                    lang,
                    "job.photo_send_count",
                    &[&id.to_string(), &count.to_string()],
                ))
                .await;
                let caption = truncate(&format!("🖼️ {}", batch.title), 1020);
                let send_res = if count == 1 {
                    let path = &batch.files[0];
                    let sz = tokio::fs::metadata(path)
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0);
                    if sz <= TELEGRAM_PHOTO_MAX_BYTES {
                        ctx.bot
                            .send_photo(ctx.chat, InputFile::file(path))
                            .caption(caption)
                            .await
                            .map(|_| ())
                    } else {
                        ctx.bot
                            .send_document(ctx.chat, InputFile::file(path))
                            .caption(caption)
                            .await
                            .map(|_| ())
                    }
                } else {
                    let media: Vec<InputMedia> = batch
                        .files
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            let mut photo = InputMediaPhoto::new(InputFile::file(p));
                            if i == 0 {
                                photo = photo.caption(caption.clone());
                            }
                            InputMedia::Photo(photo)
                        })
                        .collect();
                    ctx.bot.send_media_group(ctx.chat, media).await.map(|_| ())
                };

                match send_res {
                    Ok(()) => {
                        let extra = if batch.truncated {
                            t(lang, "job.photo_truncated")
                        } else {
                            ""
                        };
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "job.photo_done_count",
                                &[&id.to_string(), &count.to_string(), extra],
                            ),
                            back_kb(lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "job.photo_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
                            ),
                            back_kb(lang),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(&fmt_job_err(id, &e, 120, lang), back_kb(lang))
                    .await;
            }
        }
        cleanup(None, &photo_dir).await;
    });
    Ok(())
}

async fn start_capcut(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw: &str,
    audio_only: bool,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let url = match omniget::validate_url(raw) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "common.invalid_url",
                    &[&crate::errsafe::safe_err(&e).to_string()],
                ),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(());
        }
    };
    let mode_label = if audio_only {
        "CapCut Audio"
    } else {
        "CapCut Video"
    };
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, url.clone(), mode_label, state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, "Mengunduh CapCut");
        ctx.edit(&tf(lang, "job.capcut_process", &[&id.to_string()]))
            .await;
        let cc_dir = unique_temp_dir(&cfg.download_dir, "capcut", id);
        let throttle = Arc::new(Mutex::new((Instant::now(), 0.0f64, String::new())));

        let mut api_capcut_res: Option<anyhow::Result<tools::CapCutResult>> = None;
        if ctx.state.tiiezhu.is_configured() {
            match ctx.state.tiiezhu.resolve_capcut(&url, &cancel).await {
                Ok(cc) => {
                    if let Ok((vid_path, vid_size, _)) = ctx
                        .state
                        .tiiezhu
                        .download_media_to_dir(
                            &cc.video_url,
                            &cc_dir,
                            &cc.title,
                            "mp4",
                            cfg.max_file_bytes(),
                            cfg.job_timeout_secs,
                            &cancel,
                        )
                        .await
                    {
                        if audio_only {
                            let mp3_path = cc_dir.join("capcut_audio.mp3");
                            if omniget::extract_audio_mp3(
                                &cfg.ffmpeg_bin,
                                &vid_path,
                                &mp3_path,
                                cfg.job_timeout_secs,
                                &cancel,
                            )
                            .await
                            .is_ok()
                            {
                                let sz = tokio::fs::metadata(&mp3_path)
                                    .await
                                    .map(|m| m.len())
                                    .unwrap_or(0);
                                if sz > 0 {
                                    api_capcut_res = Some(Ok(tools::CapCutResult {
                                        title: cc.title,
                                        file_path: mp3_path,
                                        size: sz,
                                        preview_only: cc.preview_only,
                                    }));
                                }
                            }
                        } else {
                            api_capcut_res = Some(Ok(tools::CapCutResult {
                                title: cc.title,
                                file_path: vid_path,
                                size: vid_size,
                                preview_only: cc.preview_only,
                            }));
                        }
                    }
                }
                Err(e) if !tiiezhu::can_fallback_after_api_err(&e) => {
                    api_capcut_res = Some(Err(e));
                }
                Err(_) => {}
            }
        }

        let capcut_res = match api_capcut_res {
            Some(r) => r,
            None => {
                tools::download_capcut(
                    &ctx.state.http,
                    &cfg.ytdlp_bin,
                    &cfg.ffmpeg_bin,
                    &url,
                    audio_only,
                    &cc_dir,
                    cfg.max_file_bytes(),
                    cfg.job_timeout_secs,
                    &cancel,
                    |p| {
                        let (ctx, throttle) = (ctx.clone(), throttle.clone());
                        async move { on_progress(&ctx, "CapCut", p, &throttle).await }
                    },
                )
                .await
            }
        };

        match capcut_res {
            Ok(res) => {
                if res.size > cfg.max_file_bytes() {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.capcut_too_big",
                            &[
                                &id.to_string(),
                                &format!("{:.1}", res.size as f64 / 1_048_576.0),
                                &cfg.max_file_mb.to_string(),
                            ],
                        ),
                        back_kb(lang),
                    )
                    .await;
                } else {
                    let sz = fmt_bytes(res.size);
                    ctx.stage(Some(res.title.clone()), "Mengirim file");
                    ctx.edit(&tf(lang, "job.capcut_send", &[&id.to_string(), &sz]))
                        .await;
                    // v44: hasil API `/v1/download/capcut` adalah video
                    // PREVIEW template — beri tahu user secara jujur.
                    let mut caption = format!("✂️ {}\nUkuran: {sz}", res.title);
                    if res.preview_only {
                        caption.push_str(&format!("\n{}", t(lang, "job.capcut_preview_note")));
                    }
                    let caption = truncate(&caption, 1020);
                    match send_media(&ctx.bot, ctx.chat, &res.file_path, &caption).await {
                        Ok(()) => {
                            let kb = if audio_only {
                                back_kb(lang)
                            } else {
                                let pid = ctx.state.put_pending(url.clone(), ctx.uid);
                                InlineKeyboardMarkup::new(vec![
                                    vec![InlineKeyboardButton::callback(
                                        t(lang, "job.capcut_audio_btn"),
                                        format!("cc_audio:{pid}"),
                                    )],
                                    vec![InlineKeyboardButton::callback(
                                        "⬅️ Menu Utama",
                                        "menu:main",
                                    )],
                                ])
                            };
                            ctx.edit_with_kb(&tf(lang, "job.done", &[&id.to_string(), &sz]), kb)
                                .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.capcut_send_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
                                ),
                                back_kb(lang),
                            )
                            .await;
                        }
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    back_kb(lang),
                )
                .await;
            }
        }
        cleanup(None, &cc_dir).await;
    });
    Ok(())
}

async fn fetch_mediafire_via_api_or_local(
    state: &AppState,
    url: &str,
    cancel: &CancellationToken,
) -> anyhow::Result<tools::MediaFireInfo> {
    if state.tiiezhu.is_configured() {
        match state.tiiezhu.resolve_mediafire(url, cancel).await {
            Ok(mf) => {
                return Ok(tools::MediaFireInfo {
                    quick_key: mf.quick_key,
                    filename: mf.filename,
                    size_bytes: mf.size_bytes,
                    size_text: mf.size_human,
                    file_type: mf.file_type,
                    direct_url: mf.direct_url,
                });
            }
            Err(e) if !tiiezhu::can_fallback_after_api_err(&e) => return Err(e),
            Err(_) => {}
        }
    }
    tools::fetch_mediafire_info(&state.http, url, cancel).await
}

async fn start_mediafire_info(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let url = match omniget::validate_url(raw) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "common.invalid_url",
                    &[&crate::errsafe::safe_err(&e).to_string()],
                ),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(());
        }
    };
    let status = bot
        .send_message(chat, t(lang, "job.mf_fetching_info"))
        .await?;
    tokio::spawn(async move {
        let cancel = CancellationToken::new();
        match fetch_mediafire_via_api_or_local(&state, &url, &cancel).await {
            Ok(info) => {
                let id = state.put_pending(url, uid);
                let over_limit = info
                    .size_bytes
                    .is_some_and(|s| s > state.config.max_file_bytes());
                let mut rows = Vec::new();
                if !over_limit {
                    rows.push(vec![InlineKeyboardButton::callback(
                        t(lang, "job.mf_download_btn"),
                        format!("mf:{id}"),
                    )]);
                }
                rows.push(vec![InlineKeyboardButton::callback(
                    "⬅️ Menu Utama",
                    "menu:main",
                )]);
                let note = if over_limit {
                    tf(
                        lang,
                        "job.mf_over_limit",
                        &[&state.config.max_file_mb.to_string()],
                    )
                } else {
                    String::new()
                };
                let text = tf(
                    lang,
                    "job.mf_info",
                    &[
                        &truncate(&info.filename, 180),
                        &info.size_text,
                        &info.file_type,
                        &info.quick_key,
                        &note,
                    ],
                );
                let _ = bot
                    .edit_message_text(chat, status.id, text)
                    .reply_markup(InlineKeyboardMarkup::new(rows))
                    .await;
            }
            Err(e) => {
                let _ = bot
                    .edit_message_text(
                        chat,
                        status.id,
                        tf(
                            lang,
                            "job.mf_info_failed",
                            &[&crate::errsafe::safe_err(&e).to_string()],
                        ),
                    )
                    .reply_markup(back_kb(lang))
                    .await;
            }
        }
    });
    Ok(())
}

async fn start_mediafire_download(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let url = match omniget::validate_url(raw) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "common.invalid_url",
                    &[&crate::errsafe::safe_err(&e).to_string()],
                ),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(());
        }
    };
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, url.clone(), "MediaFire", state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, "Memeriksa MediaFire");
        ctx.edit(&tf(lang, "job.mf_check", &[&id.to_string()]))
            .await;
        let info = match fetch_mediafire_via_api_or_local(&ctx.state, &url, &cancel).await {
            Ok(i) => i,
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    back_kb(lang),
                )
                .await;
                return;
            }
        };

        ctx.stage(Some(info.filename.clone()), "Mengunduh MediaFire");
        ctx.edit(&tf(
            lang,
            "job.mf_downloading",
            &[
                &id.to_string(),
                &truncate(&info.filename, 70),
                &info.size_text,
            ],
        ))
        .await;

        let mf_dir = unique_temp_dir(&cfg.download_dir, "mf", id);
        let throttle = Arc::new(Mutex::new((Instant::now(), 0.0f64, String::new())));
        match tools::download_mediafire(
            &ctx.state.http,
            &info,
            &mf_dir,
            cfg.max_file_bytes(),
            cfg.job_timeout_secs,
            &cancel,
            |p| {
                let (ctx, title, throttle) = (ctx.clone(), info.filename.clone(), throttle.clone());
                async move { on_progress(&ctx, &title, p, &throttle).await }
            },
        )
        .await
        {
            Ok((path, size)) => {
                let sz = fmt_bytes(size);
                ctx.stage(None, "Mengirim file");
                ctx.edit(&tf(lang, "job.send_file", &[&id.to_string(), &sz]))
                    .await;
                let caption = truncate(
                    &tf(
                        lang,
                        "job.mf_caption",
                        &[&info.filename, &info.file_type, &sz],
                    ),
                    1020,
                );
                match send_media(&ctx.bot, ctx.chat, &path, &caption).await {
                    Ok(()) => {
                        ctx.edit_with_kb(
                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                            back_kb(lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "job.mf_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
                            ),
                            back_kb(lang),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    back_kb(lang),
                )
                .await;
            }
        }
        cleanup(None, &mf_dir).await;
    });
    Ok(())
}

async fn start_music(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw: &str,
    source: MusicSource,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let url = match omniget::validate_url(raw) {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "common.invalid_url",
                    &[&crate::errsafe::safe_err(&e).to_string()],
                ),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(());
        }
    };
    let label = match source {
        MusicSource::Spotify => "Spotify MP3",
        MusicSource::AppleMusic => "Apple Music MP3",
    };
    let Some((ctx, cancel, guard)) = begin_job(bot, chat, uid, url.clone(), label, state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, "Mengambil metadata lagu");
        ctx.edit(&tf(lang, "job.music_meta", &[&id.to_string(), label]))
            .await;
        let track = match source {
            MusicSource::Spotify => {
                let mut api_track = None;
                if ctx.state.tiiezhu.is_configured() {
                    match ctx
                        .state
                        .tiiezhu
                        .resolve_spotify(&url, false, &cancel)
                        .await
                    {
                        Ok(sp) => {
                            api_track = Some(Ok(tools::MusicTrackInfo {
                                platform: "Spotify",
                                title: sp.title,
                                artist: sp.artist_display,
                            }));
                        }
                        Err(e) if !tiiezhu::can_fallback_after_api_err(&e) => {
                            api_track = Some(Err(e));
                        }
                        Err(_) => {}
                    }
                }
                match api_track {
                    Some(r) => r,
                    None => tools::resolve_spotify_track(&ctx.state.http, &url, &cancel).await,
                }
            }
            MusicSource::AppleMusic => {
                let mut api_track = None;
                if ctx.state.tiiezhu.is_configured() {
                    match ctx
                        .state
                        .tiiezhu
                        .resolve_apple_music(&url, false, &cancel)
                        .await
                    {
                        Ok(am) => {
                            api_track = Some(Ok(tools::MusicTrackInfo {
                                platform: "Apple Music",
                                title: am.title,
                                artist: am.artist,
                            }));
                        }
                        Err(e) if !tiiezhu::can_fallback_after_api_err(&e) => {
                            api_track = Some(Err(e));
                        }
                        Err(_) => {}
                    }
                }
                match api_track {
                    Some(r) => r,
                    None => tools::resolve_apple_music_track(&ctx.state.http, &url, &cancel).await,
                }
            }
        };
        let track = match track {
            Ok(t) => t,
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    back_kb(lang),
                )
                .await;
                return;
            }
        };

        let display = if track.artist.is_empty() {
            track.title.clone()
        } else {
            format!("{} - {}", track.artist, track.title)
        };
        ctx.stage(Some(display.clone()), "Mengunduh MP3");
        ctx.edit(&tf(
            lang,
            "job.music_dl",
            &[&id.to_string(), &truncate(&display, 80)],
        ))
        .await;

        let music_dir = unique_temp_dir(&cfg.download_dir, "music", id);
        let query = if track.artist.is_empty() {
            format!("{} audio", track.title)
        } else {
            format!("{} - {} official audio", track.artist, track.title)
        };
        match omniget::run_ytdlp_audio_search(
            &cfg.ytdlp_bin,
            &cfg.ffmpeg_bin,
            &query,
            &music_dir,
            cfg.job_timeout_secs,
            &cancel,
        )
        .await
        {
            Ok(path) => {
                let size = tokio::fs::metadata(&path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                if size == 0 {
                    ctx.edit_with_kb(
                        &tf(lang, "job.music_audio_empty", &[&id.to_string()]),
                        back_kb(lang),
                    )
                    .await;
                } else if size > cfg.max_file_bytes() {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.file_too_big",
                            &[
                                &id.to_string(),
                                &format!("{:.1}", size as f64 / 1_048_576.0),
                                &cfg.max_file_mb.to_string(),
                            ],
                        ),
                        back_kb(lang),
                    )
                    .await;
                } else {
                    let sz = fmt_bytes(size);
                    ctx.stage(None, "Mengirim MP3");
                    ctx.edit(&tf(lang, "job.music_send_audio", &[&id.to_string(), &sz]))
                        .await;
                    let caption = truncate(
                        &tf(lang, "job.music_caption", &[&display, track.platform, &sz]),
                        1020,
                    );
                    let mut req = ctx
                        .bot
                        .send_audio(ctx.chat, InputFile::file(&path))
                        .title(track.title.clone())
                        .caption(caption);
                    if !track.artist.is_empty() {
                        req = req.performer(track.artist.clone());
                    }
                    match req.await {
                        Ok(_) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.music_done",
                                    &[&id.to_string(), &truncate(&display, 60), &sz],
                                ),
                                back_kb(lang),
                            )
                            .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.music_send_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
                                ),
                                back_kb(lang),
                            )
                            .await;
                        }
                    }
                }
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    back_kb(lang),
                )
                .await;
            }
        }
        cleanup(None, &music_dir).await;
    });
    Ok(())
}

/// v45: `/dl <url-instagram>` — coba API `GET /v1/download/instagram` dulu;
/// bila gagal transien (`can_fallback_after_api_err`), jatuh ke `run_job` lokal.
async fn start_instagram_v131(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    url: String,
    req: DlReq,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, url.clone(), "Instagram", state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, "Mengambil info");
        ctx.edit(&tf(lang, "v45.ig_dl_checking", &[&id.to_string()]))
            .await;

        let ig = match ctx
            .state
            .tiiezhu
            .download_instagram_v131(&url, &cancel)
            .await
        {
            Ok(res) => res,
            Err(e) if tiiezhu::can_fallback_after_api_err(&e) => {
                tracing::warn!(
                    job_id = id,
                    error = %crate::errsafe::safe_err(&e),
                    "API /v1/download/instagram gagal transien, fallback ke jalur lokal"
                );
                drop(permit);
                run_job(&ctx, &url, req, cancel).await;
                return;
            }
            Err(e) => {
                let kb = failed_dl_kb(
                    &ctx.state,
                    FailedJob::Dl {
                        url: url.clone(),
                        req,
                    },
                    ctx.uid,
                    lang,
                );
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &tool_handlers::map_v131_err(lang, &e)],
                    ),
                    kb,
                )
                .await;
                return;
            }
        };

        let ig_dir = unique_temp_dir(&cfg.download_dir, "ig-v45", id);
        let title = ig
            .title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Instagram");
        let mut sent = 0usize;
        let mut total_bytes = 0u64;
        for (idx, item) in ig.medias.iter().take(10).enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            let ext = if item.is_video { "mp4" } else { "jpg" };
            if let Ok((path, size, _)) = ctx
                .state
                .tiiezhu
                .download_media_to_dir(
                    &item.url,
                    &ig_dir,
                    &format!("ig_{id}_{}", idx + 1),
                    ext,
                    cfg.max_file_bytes(),
                    cfg.job_timeout_secs,
                    &cancel,
                )
                .await
            {
                if size <= cfg.max_file_bytes() {
                    let sz = fmt_bytes(size);
                    let caption = truncate(&format!("📸 {title}\nUkuran: {sz}"), 1020);
                    if send_media(&ctx.bot, ctx.chat, &path, &caption)
                        .await
                        .is_ok()
                    {
                        forward_result_to_channel(&ctx, &path, &caption).await;
                        sent += 1;
                        total_bytes = total_bytes.saturating_add(size);
                    }
                }
            }
        }
        cleanup(None, &ig_dir).await;

        if sent > 0 {
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "v45.ig_dl_done",
                    &[&id.to_string(), &sent.to_string(), &fmt_bytes(total_bytes)],
                ),
                back_kb(lang),
            )
            .await;
        } else {
            drop(permit);
            run_job(&ctx, &url, req, cancel).await;
        }
    });
    Ok(())
}

/// v44: `/dl <url-tiktok> mp3` — MP3 langsung via API
/// `/v1/download/tiktok-mp3` (TikWM + fallback yt-dlp di server).
/// Tanpa fallback lokal (API sudah punya fallback sendiri); bila API
/// gagal, tampilkan error + tombol "Coba lagi" (`FailedJob::Dl`).
async fn start_tiktok_mp3(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    url: String,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, url.clone(), "TikTok MP3", state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let (id, cfg) = (ctx.job_id, &ctx.state.config);
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };

        ctx.stage(None, "Mengambil MP3 TikTok");
        ctx.edit(&tf(lang, "job.tiktok_mp3_process", &[&id.to_string()]))
            .await;
        let mp3_dir = unique_temp_dir(&cfg.download_dir, "tiktok-mp3", id);
        let res: anyhow::Result<(PathBuf, u64, String)> = async {
            let mp3 = ctx.state.tiiezhu.resolve_tiktok_mp3(&url, &cancel).await?;
            let (path, size, _) = ctx
                .state
                .tiiezhu
                .download_media_to_dir(
                    &mp3.audio_url,
                    &mp3_dir,
                    &mp3.title,
                    "mp3",
                    cfg.max_file_bytes(),
                    cfg.job_timeout_secs,
                    &cancel,
                )
                .await?;
            Ok((path, size, mp3.title))
        }
        .await;
        match res {
            Ok((path, size, title)) => {
                if size > cfg.max_file_bytes() {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.tiktok_mp3_too_big",
                            &[
                                &id.to_string(),
                                &format!("{:.1}", size as f64 / 1_048_576.0),
                                &cfg.max_file_mb.to_string(),
                            ],
                        ),
                        back_kb(lang),
                    )
                    .await;
                } else {
                    let sz = fmt_bytes(size);
                    ctx.stage(Some(title.clone()), "Mengirim file");
                    ctx.edit(&tf(lang, "job.tiktok_mp3_send", &[&id.to_string(), &sz]))
                        .await;
                    let caption = truncate(&format!("🎵 {}\nUkuran: {sz}", title), 1020);
                    match send_media(&ctx.bot, ctx.chat, &path, &caption).await {
                        Ok(()) => {
                            forward_result_to_channel(&ctx, &path, &caption).await;
                            ctx.edit_with_kb(
                                &tf(lang, "job.done", &[&id.to_string(), &sz]),
                                back_kb(lang),
                            )
                            .await;
                        }
                        Err(e) => {
                            ctx.edit_with_kb(
                                &tf(
                                    lang,
                                    "job.tiktok_mp3_send_failed",
                                    &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
                                ),
                                back_kb(lang),
                            )
                            .await;
                        }
                    }
                }
            }
            Err(e) => {
                // v32 no. 61: simpan tugas gagal → tombol "Coba lagi".
                let kb = failed_dl_kb(
                    &ctx.state,
                    FailedJob::Dl {
                        url: url.clone(),
                        req: DlReq {
                            quality: None,
                            audio_only: true,
                        },
                    },
                    ctx.uid,
                    lang,
                );
                ctx.edit_with_kb(&fmt_job_err(id, &e, cfg.job_timeout_secs, lang), kb)
                    .await;
            }
        }
        cleanup(None, &mp3_dir).await;
    });
    Ok(())
}

pub(crate) async fn start_dl(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    raw: &str,
    req: DlReq,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    // v36: validasi ulang SSRF (DNS) — URL bisa datang dari
    // callback/pending/retry/antrean, bukan hanya dari pesan yang lolos guard.
    let url = match ssrf::validate_public_url(raw).await {
        Ok(u) => u,
        Err(e) => {
            bot.send_message(
                chat,
                tf(
                    lang,
                    "common.invalid_url",
                    &[&crate::errsafe::safe_err(&e).to_string()],
                ),
            )
            .reply_markup(back_kb(lang))
            .await?;
            return Ok(());
        }
    };
    // v36 no. 87: mode hemat → /dl tanpa kualitas eksplisit memakai 360p.
    let req = if !req.audio_only && req.quality.is_none() && hemat_on(&state, uid) {
        DlReq {
            quality: Some(360),
            audio_only: false,
        }
    } else {
        req
    };
    // v44: `/dl <url-tiktok> mp3` → MP3 langsung via API
    // `/v1/download/tiktok-mp3` (bukan lewat omniget yang mengambil video
    // lalu mengekstrak audio). Hanya bila API dikonfigurasi; bila tidak,
    // jatuh ke jalur omniget biasa di bawah.
    if req.audio_only && tiiezhu::is_tiktok_video_url(&url) && state.tiiezhu.is_configured() {
        return start_tiktok_mp3(bot, chat, uid, url, state).await;
    }
    // v45: `/dl <url-instagram>` → coba API `/v1/download/instagram` dulu,
    // lalu fallback ke jalur omniget lokal bila API gangguan transien.
    if !req.audio_only && tiiezhu_v14::is_instagram_post_url(&url) && state.tiiezhu.is_configured()
    {
        return start_instagram_v131(bot, chat, uid, url, req, state).await;
    }
    let mode = if req.audio_only {
        t(lang, "job.mode_audio_only").into()
    } else {
        req.quality
            .map_or_else(|| t(lang, "job.mode_auto").into(), |q| format!("{q}p"))
    };
    let Some((ctx, cancel, guard)) = begin_job(bot, chat, uid, url.clone(), &mode, state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        run_job(&ctx, &url, req, cancel).await;
    });
    Ok(())
}

async fn run_job(ctx: &JobCtx, url: &str, req: DlReq, cancel: CancellationToken) {
    let lang = ctx.state.lang(ctx.uid);
    let (id, cfg) = (ctx.job_id, &ctx.state.config);
    let _permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
            return;
        }
        p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
    };

    let job_dir = unique_temp_dir(&cfg.download_dir, "job", id);
    let mut downloaded: Option<PathBuf> = None;

    if ucdrive::is_ucdrive_url(url) {
        ctx.stage(None, t(lang, "ucdrive.stage_check"));
        ctx.edit(&tf(lang, "job.dl_checking", &[&id.to_string()]))
            .await;
        match ucdrive::resolve_share(url, &cancel).await {
            Ok(share) => {
                let videos = ucdrive::select_video_files(&share.files);
                if let Some(picked) = ucdrive::pick_default_video(&videos, cfg.max_file_bytes()) {
                    deliver_ucdrive_dl_file(
                        ctx,
                        &job_dir,
                        &share,
                        &picked,
                        videos.len(),
                        req.audio_only,
                        Some(FailedJob::Dl {
                            url: url.to_string(),
                            req,
                        }),
                        &cancel,
                    )
                    .await;
                } else {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.failed",
                            &[&id.to_string(), t(lang, "ucdrive.err_no_video")],
                        ),
                        back_kb(lang),
                    )
                    .await;
                }
            }
            Err(e) => {
                let is_cancelled = matches!(
                    e.downcast_ref::<OmnigetError>(),
                    Some(OmnigetError::Cancelled)
                );
                let kb = if is_cancelled {
                    back_kb(lang)
                } else {
                    failed_dl_kb(
                        &ctx.state,
                        FailedJob::Dl {
                            url: url.to_string(),
                            req,
                        },
                        ctx.uid,
                        lang,
                    )
                };
                let msg = if e.downcast_ref::<OmnigetError>().is_some() {
                    fmt_job_err(id, &e, cfg.job_timeout_secs, lang)
                } else {
                    tf(
                        lang,
                        "job.failed",
                        &[&id.to_string(), &ucdrive::localize_err(lang, &e)],
                    )
                };
                ctx.edit_with_kb(&msg, kb).await;
            }
        }
        cleanup(None, &job_dir).await;
        return;
    }

    ctx.stage(None, "Mengambil info");
    ctx.edit(&tf(lang, "job.dl_checking", &[&id.to_string()]))
        .await;
    let info_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
            cleanup(None, &job_dir).await;
            return;
        }
        r = omniget::run_info(&cfg.omniget_bin, url) => r,
    };

    let (title, dl) = match info_res {
        Ok(info) => {
            let title = non_empty(&info.title, "Media").to_string();
            let is_audio = info
                .media_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("audio"));
            // Only pre-abort on the default-format size estimate when the user did NOT pick a specific
            // lower quality (or when only a single format exists). Otherwise a 360p request would be
            // falsely rejected by a 1080p/4K estimate.
            let estimate_applies =
                (req.quality.is_none() || info.format_count <= 1) && (!req.audio_only || is_audio);
            if estimate_applies {
                if let Some(est) = info.file_size_bytes.filter(|&b| b > cfg.max_file_bytes()) {
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.dl_est_too_big",
                            &[
                                &id.to_string(),
                                &format!("{:.1}", est as f64 / 1_048_576.0),
                                &cfg.max_file_mb.to_string(),
                            ],
                        ),
                        back_kb(lang),
                    )
                    .await;
                    cleanup(None, &job_dir).await;
                    return;
                }
            }

            ctx.stage(Some(title.clone()), "Mengunduh");
            ctx.edit(&tf(
                lang,
                "job.dl_downloading",
                &[&id.to_string(), &truncate(&title, 80)],
            ))
            .await;

            let throttle = Arc::new(Mutex::new((Instant::now(), 0.0f64, String::new())));
            let dl_res = omniget::run_download(
                &cfg.omniget_bin,
                url,
                req.quality,
                req.audio_only,
                &job_dir,
                cfg.job_timeout_secs,
                |p| {
                    let (ctx, title, throttle) = (ctx.clone(), title.clone(), throttle.clone());
                    async move { on_progress(&ctx, &title, p, &throttle).await }
                },
                cancel.clone(),
            )
            .await;

            match dl_res {
                Ok(res) => (title, Ok(res)),
                Err(e) if e.downcast_ref::<OmnigetError>().is_some() => (title, Err(e)),
                Err(orig_err) => {
                    match try_generic_dl_fallback(ctx, url, req.audio_only, &job_dir, &cancel).await
                    {
                        Ok((gen_title, res)) => {
                            let final_title = if title == "Media" { gen_title } else { title };
                            (final_title, Ok(res))
                        }
                        Err(ge)
                            if ge.downcast_ref::<OmnigetError>().is_some()
                                || ge.to_string().contains("melebihi batas") =>
                        {
                            (title, Err(ge))
                        }
                        Err(ge) => {
                            tracing::warn!(
                                job_id = id,
                                error = %crate::errsafe::safe_err(&ge),
                                "fallback ekstraktor generik dl gagal"
                            );
                            (title, Err(orig_err))
                        }
                    }
                }
            }
        }
        Err(info_err) => {
            if info_err.downcast_ref::<OmnigetError>().is_some() {
                let kb = failed_dl_kb(
                    &ctx.state,
                    FailedJob::Dl {
                        url: url.to_string(),
                        req,
                    },
                    ctx.uid,
                    lang,
                );
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.dl_info_failed",
                        &[
                            &id.to_string(),
                            &crate::errsafe::safe_err(&info_err).to_string(),
                        ],
                    ),
                    kb,
                )
                .await;
                cleanup(None, &job_dir).await;
                return;
            }
            match try_generic_dl_fallback(ctx, url, req.audio_only, &job_dir, &cancel).await {
                Ok((gen_title, res)) => (gen_title, Ok(res)),
                Err(ge)
                    if ge.downcast_ref::<OmnigetError>().is_some()
                        || ge.to_string().contains("melebihi batas") =>
                {
                    ("Media".to_string(), Err(ge))
                }
                Err(ge) => {
                    tracing::warn!(
                        job_id = id,
                        error = %crate::errsafe::safe_err(&ge),
                        "fallback ekstraktor generik dl gagal setelah info gagal"
                    );
                    let kb = failed_dl_kb(
                        &ctx.state,
                        FailedJob::Dl {
                            url: url.to_string(),
                            req,
                        },
                        ctx.uid,
                        lang,
                    );
                    ctx.edit_with_kb(
                        &tf(
                            lang,
                            "job.dl_info_failed",
                            &[
                                &id.to_string(),
                                &crate::errsafe::safe_err(&info_err).to_string(),
                            ],
                        ),
                        kb,
                    )
                    .await;
                    cleanup(None, &job_dir).await;
                    return;
                }
            }
        }
    };

    match dl {
        Ok(res) => {
            downloaded = Some(res.file_path.clone());
            if res.size > cfg.max_file_bytes() {
                ctx.edit_with_kb(
                    &tf(
                        lang,
                        "job.dl_file_too_big",
                        &[
                            &id.to_string(),
                            &format!("{:.1}", res.size as f64 / 1_048_576.0),
                            &cfg.max_file_mb.to_string(),
                        ],
                    ),
                    back_kb(lang),
                )
                .await;
            } else {
                let sz = fmt_bytes(res.size);
                ctx.stage(None, "Mengirim file");
                ctx.edit(&tf(lang, "job.send_file", &[&id.to_string(), &sz]))
                    .await;
                let caption = truncate(&format!("{title}\nUkuran: {sz}"), 1020);
                match send_media(&ctx.bot, ctx.chat, &res.file_path, &caption).await {
                    Ok(()) => {
                        tracing::info!(job_id = id, platform = %res.platform, size = res.size, "File terkirim");
                        // v42 no. 85: salinan hasil ke tujuan /saluran user (bila ada).
                        forward_result_to_channel(ctx, &res.file_path, &caption).await;
                        ctx.edit_with_kb(
                            &tf(lang, "job.done", &[&id.to_string(), &sz]),
                            back_kb(lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        ctx.state
                            .report_error_kind_to_owner(&ctx.bot, "dl", "send_failed")
                            .await;
                        tracing::error!(job_id = id, error = %crate::errsafe::safe_err(&e), "Gagal mengirim file");
                        // v32 no. 61: simpan tugas gagal → tombol "Coba lagi".
                        let kb = failed_dl_kb(
                            &ctx.state,
                            FailedJob::Dl {
                                url: url.to_string(),
                                req,
                            },
                            ctx.uid,
                            lang,
                        );
                        ctx.edit_with_kb(
                            &tf(
                                lang,
                                "job.dl_send_failed",
                                &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
                            ),
                            kb,
                        )
                        .await;
                    }
                }
            }
        }
        Err(e) => {
            if e.downcast_ref::<OmnigetError>().is_none() {
                ctx.state.report_error_to_owner(&ctx.bot, "dl", &e).await;
                tracing::warn!(job_id = id, error = %crate::errsafe::safe_err(&e), "Unduhan gagal");
            }
            // v32 no. 61: tombol "Coba lagi" untuk gagal/timeout; tugas yang
            // dibatalkan user tetap tanpa retry.
            let is_cancelled = matches!(
                e.downcast_ref::<OmnigetError>(),
                Some(OmnigetError::Cancelled)
            );
            let kb = if is_cancelled {
                back_kb(lang)
            } else {
                failed_dl_kb(
                    &ctx.state,
                    FailedJob::Dl {
                        url: url.to_string(),
                        req,
                    },
                    ctx.uid,
                    lang,
                )
            };
            ctx.edit_with_kb(&fmt_job_err(id, &e, cfg.job_timeout_secs, lang), kb)
                .await;
        }
    }
    cleanup(downloaded.as_deref(), &job_dir).await;
}

async fn try_generic_dl_fallback(
    ctx: &JobCtx,
    url: &str,
    audio_only: bool,
    job_dir: &Path,
    cancel: &CancellationToken,
) -> Result<(String, omniget::DownloadResult)> {
    let cfg = &ctx.state.config;
    let max_bytes = cfg.max_file_bytes();
    let cap = if audio_only {
        max_bytes.saturating_mul(3)
    } else {
        max_bytes
    };
    let res = generic_video::download_generic_video(
        &cfg.ffmpeg_bin,
        url,
        job_dir,
        cap,
        cfg.job_timeout_secs,
        cancel,
    )
    .await?;

    if audio_only {
        let mp3_path = job_dir.join("generic_audio.mp3");
        omniget::extract_audio_mp3(
            &cfg.ffmpeg_bin,
            &res.file_path,
            &mp3_path,
            cfg.job_timeout_secs,
            cancel,
        )
        .await?;
        let _ = tokio::fs::remove_file(&res.file_path).await;
        let meta = tokio::fs::metadata(&mp3_path).await?;
        return Ok((
            res.title,
            omniget::DownloadResult {
                platform: "web".into(),
                file_path: mp3_path,
                size: meta.len(),
                duration: None,
            },
        ));
    }

    Ok((
        res.title,
        omniget::DownloadResult {
            platform: "web".into(),
            file_path: res.file_path,
            size: res.size,
            duration: None,
        },
    ))
}

fn ucdrive_single_info_kb(lang: Lang, cid: &str, share_url: &str) -> InlineKeyboardMarkup {
    let mut rows = vec![vec![
        InlineKeyboardButton::callback(t(lang, "ucdrive.btn_dl_video"), format!("ucd:v:{cid}:0")),
        InlineKeyboardButton::callback(t(lang, "job.info_audio_only"), format!("ucd:a:{cid}:0")),
    ]];
    let mut row2 = vec![InlineKeyboardButton::callback(
        t(lang, "ucdrive.btn_stream"),
        format!("ucd:s:{cid}:0"),
    )];
    if let Ok(u) = reqwest::Url::parse(share_url) {
        if matches!(u.scheme(), "http" | "https") {
            row2.push(InlineKeyboardButton::url(
                t(lang, "tool.play_browser_btn"),
                u,
            ));
        }
    }
    rows.push(row2);
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.home"),
        "menu:main",
    )]);
    InlineKeyboardMarkup::new(rows)
}

fn format_ucdrive_info_picker(
    lang: Lang,
    cid: &str,
    share: &ucdrive::UcDriveShare,
    videos: &[ucdrive::UcDriveFile],
    max_bytes: u64,
) -> (String, InlineKeyboardMarkup) {
    let max_mb = (max_bytes / 1_048_576).max(1);
    let mut lines = vec![tf(
        lang,
        "ucdrive.info_picker",
        &[
            &truncate(&share.title, 60),
            &videos.len().to_string(),
            &max_mb.to_string(),
        ],
    )];
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    for (idx, f) in videos.iter().take(12).enumerate() {
        let sz = fmt_bytes(f.size_bytes);
        let dur = if f.duration_secs > 0 {
            format!(" | {}", fmt_dur(f.duration_secs as f64))
        } else {
            String::new()
        };
        lines.push(format!("{}. 🎬 {} ({sz}{dur})", idx + 1, f.filename));
        rows.push(vec![
            InlineKeyboardButton::callback(
                format!("{}. {} ({sz})", idx + 1, truncate(&f.filename, 22)),
                format!("ucd:v:{cid}:{idx}"),
            ),
            InlineKeyboardButton::callback("🎵 MP3", format!("ucd:a:{cid}:{idx}")),
        ]);
    }
    if let Ok(u) = reqwest::Url::parse(&share.target.share_url) {
        if matches!(u.scheme(), "http" | "https") {
            rows.push(vec![InlineKeyboardButton::url(
                t(lang, "tool.play_browser_btn"),
                u,
            )]);
        }
    }
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "menu.btn.home"),
        "menu:main",
    )]);
    (
        truncate(&lines.join("\n"), tiiezhu::TELEGRAM_MAX_TEXT_CHARS - 16),
        InlineKeyboardMarkup::new(rows),
    )
}

async fn fetch_ucdrive_thumbnail(
    ctx: &JobCtx,
    url: &str,
    thumb_dir: &Path,
    cancel: &CancellationToken,
) -> anyhow::Result<PathBuf> {
    let share = ucdrive::resolve_share(url, cancel).await?;
    let videos = ucdrive::select_video_files(&share.files);
    let thumb_url = videos
        .iter()
        .find_map(|f| f.thumbnail_url.as_deref())
        .ok_or_else(|| anyhow::anyhow!("Thumbnail UC Drive tidak tersedia."))?;
    let clean_thumb = ssrf::validate_public_url(thumb_url).await?;
    let (path, _, _) = ctx
        .state
        .tiiezhu
        .download_media_to_dir(
            &clean_thumb,
            thumb_dir,
            "ucdrive_thumb",
            "jpg",
            ctx.state.config.max_file_bytes(),
            120,
            cancel,
        )
        .await?;
    Ok(path)
}

#[allow(clippy::too_many_arguments)]
async fn start_ucdrive_dl_file(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    share: ucdrive::UcDriveShare,
    videos: Vec<ucdrive::UcDriveFile>,
    file_idx: usize,
    audio_only: bool,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some(file) = videos.get(file_idx).cloned() else {
        bot.send_message(chat, t(lang, "ucdrive.file_not_found"))
            .reply_markup(back_kb(lang))
            .await?;
        return Ok(());
    };
    let mode = if audio_only {
        t(lang, "job.mode_audio_only")
    } else {
        t(lang, "job.mode_auto")
    };
    let Some((ctx, cancel, guard)) =
        begin_job(bot, chat, uid, file.filename.clone(), mode, state).await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let _guard = guard;
        let id = ctx.job_id;
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ctx.edit_with_kb(&tf(lang, "job.cancelled", &[&id.to_string()]), back_kb(lang)).await;
                return;
            }
            p = ctx.state.semaphore.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
        };
        let job_dir = unique_temp_dir(&ctx.state.config.download_dir, "job_uc", id);
        deliver_ucdrive_dl_file(&ctx, &job_dir, &share, &file, 1, audio_only, None, &cancel).await;
        cleanup(None, &job_dir).await;
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn deliver_ucdrive_dl_file(
    ctx: &JobCtx,
    job_dir: &Path,
    share: &ucdrive::UcDriveShare,
    file: &ucdrive::UcDriveFile,
    total_videos: usize,
    audio_only: bool,
    retry_job: Option<FailedJob>,
    cancel: &CancellationToken,
) {
    let lang = ctx.state.lang(ctx.uid);
    let (id, cfg) = (ctx.job_id, &ctx.state.config);
    let max_bytes = cfg.max_file_bytes();
    let dl_cap = if audio_only {
        max_bytes.saturating_mul(3)
    } else {
        max_bytes
    };

    ctx.stage(Some(file.filename.clone()), "Mengunduh");
    ctx.edit(&tf(
        lang,
        "job.dl_downloading",
        &[&id.to_string(), &truncate(&file.filename, 80)],
    ))
    .await;

    let dl = match ucdrive::download_video_file(
        share,
        file,
        job_dir,
        dl_cap,
        cfg.job_timeout_secs,
        cancel,
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            if e.downcast_ref::<OmnigetError>().is_none() {
                ctx.state.report_error_to_owner(&ctx.bot, "dl", &e).await;
            }
            let kb = match retry_job {
                Some(fj)
                    if !matches!(
                        e.downcast_ref::<OmnigetError>(),
                        Some(OmnigetError::Cancelled)
                    ) =>
                {
                    failed_dl_kb(&ctx.state, fj, ctx.uid, lang)
                }
                _ => back_kb(lang),
            };
            let msg = if e.downcast_ref::<OmnigetError>().is_some() {
                fmt_job_err(id, &e, cfg.job_timeout_secs, lang)
            } else {
                tf(
                    lang,
                    "job.failed",
                    &[&id.to_string(), &ucdrive::localize_err(lang, &e)],
                )
            };
            ctx.edit_with_kb(&msg, kb).await;
            return;
        }
    };

    let (final_path, final_size) = if audio_only {
        let mp3_path = job_dir.join("ucdrive_audio.mp3");
        match omniget::extract_audio_mp3(
            &cfg.ffmpeg_bin,
            &dl.file_path,
            &mp3_path,
            cfg.job_timeout_secs,
            cancel,
        )
        .await
        {
            Ok(()) => {
                let _ = tokio::fs::remove_file(&dl.file_path).await;
                let sz = tokio::fs::metadata(&mp3_path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                (mp3_path, sz)
            }
            Err(e) => {
                ctx.edit_with_kb(
                    &fmt_job_err(id, &e, cfg.job_timeout_secs, lang),
                    back_kb(lang),
                )
                .await;
                return;
            }
        }
    } else {
        (dl.file_path.clone(), dl.size)
    };

    if final_size == 0 || final_size > max_bytes {
        ctx.edit_with_kb(
            &tf(
                lang,
                "job.dl_file_too_big",
                &[
                    &id.to_string(),
                    &format!("{:.1}", final_size as f64 / 1_048_576.0),
                    &cfg.max_file_mb.to_string(),
                ],
            ),
            back_kb(lang),
        )
        .await;
        return;
    }

    let sz = fmt_bytes(final_size);
    ctx.stage(None, "Mengirim file");
    ctx.edit(&tf(lang, "job.send_file", &[&id.to_string(), &sz]))
        .await;
    let preview_note = ucdrive::preview_note(lang, dl.duration_secs, dl.is_preview_truncated);
    let caption = truncate(&format!("{}\nUkuran: {sz}{preview_note}", dl.title), 1020);
    match send_media(&ctx.bot, ctx.chat, &final_path, &caption).await {
        Ok(()) => {
            forward_result_to_channel(ctx, &final_path, &caption).await;
            let mut done_msg = tf(lang, "job.done", &[&id.to_string(), &sz]);
            if total_videos > 1 {
                done_msg.push_str(&tf(
                    lang,
                    "ucdrive.multi_hint",
                    &[&truncate(&dl.title, 40), &total_videos.to_string()],
                ));
            }
            ctx.edit_with_kb(&done_msg, back_kb(lang)).await;
        }
        Err(e) => {
            ctx.state
                .report_error_kind_to_owner(&ctx.bot, "dl", "send_failed")
                .await;
            let kb = retry_job
                .map(|fj| failed_dl_kb(&ctx.state, fj, ctx.uid, lang))
                .unwrap_or_else(|| back_kb(lang));
            ctx.edit_with_kb(
                &tf(
                    lang,
                    "job.dl_send_failed",
                    &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
                ),
                kb,
            )
            .await;
        }
    }
}

pub(crate) fn fmt_job_err(id: u64, e: &anyhow::Error, timeout_secs: u64, lang: Lang) -> String {
    match e.downcast_ref::<OmnigetError>() {
        Some(OmnigetError::Cancelled) => tf(lang, "job.cancelled", &[&id.to_string()]),
        Some(OmnigetError::Timeout) => tf(
            lang,
            "job.timeout",
            &[&id.to_string(), &timeout_secs.to_string()],
        ),
        None => tf(
            lang,
            "job.failed",
            &[&id.to_string(), &crate::errsafe::safe_err(&e).to_string()],
        ),
    }
}

/// Label tahap job untuk tampilan /status & /cancel (tahap disimpan apa adanya).
fn stage_text(lang: Lang, stage: &str) -> String {
    let key = match stage {
        "Menunggu antrean" => Some("stage.waiting"),
        "Mengambil thumbnail" => Some("stage.thumb"),
        "Mengunduh foto" => Some("stage.photo_dl"),
        "Mengirim foto" => Some("stage.photo_send"),
        "Mengunduh CapCut" => Some("stage.capcut_dl"),
        "Mengirim file" => Some("stage.send_file"),
        "Memeriksa MediaFire" => Some("stage.mf_check"),
        "Mengunduh MediaFire" => Some("stage.mf_dl"),
        "Mengambil metadata lagu" => Some("stage.music_meta"),
        "Mengunduh MP3" => Some("stage.music_dl"),
        "Mengirim MP3" => Some("stage.music_send"),
        "Mengambil info" => Some("stage.info"),
        "Mengunduh" => Some("stage.downloading"),
        _ => None,
    };
    match key {
        Some(k) => t(lang, k).to_string(),
        None => {
            if let Some(pct) = stage
                .strip_prefix("Mengunduh ")
                .and_then(|r| r.strip_suffix('%'))
            {
                if pct.trim().parse::<f64>().is_ok() {
                    return tf(lang, "job.downloading_pct", &[pct.trim()]);
                }
            }
            stage.to_string()
        }
    }
}

async fn on_progress(
    ctx: &JobCtx,
    title: &str,
    p: DownloadProgress,
    throttle: &Arc<Mutex<(Instant, f64, String)>>,
) {
    let lang = ctx.state.lang(ctx.uid);
    if !p.percent.is_finite() || p.percent < 0.0 {
        return;
    }
    let pct = p.percent.clamp(0.0, 100.0);
    ctx.stage(None, &format!("Mengunduh {pct:.0}%"));

    let mut parts = vec![format!("{pct:.0}%")];
    if let Some(dl) = p.downloaded_bytes {
        parts.push(match p.total_bytes.filter(|&t| t > 0) {
            Some(tot) => format!("{} / {}", fmt_bytes(dl), fmt_bytes(tot)),
            None => fmt_bytes(dl),
        });
    }
    if let Some(spd) = p.speed_bps.filter(|&s| s.is_finite() && s > 0.0) {
        parts.push(format!("{}/s", fmt_bytes(spd as u64)));
    }
    if let Some(eta) = p.eta_seconds {
        parts.push(format!("ETA {}", fmt_dur(eta as f64)));
    }
    let text = tf(
        lang,
        "job.progress",
        &[
            &ctx.job_id.to_string(),
            &truncate(title, 80),
            &parts.join(" | "),
        ],
    );
    let should_edit = {
        let mut g = crate::lock_or_recover(throttle);
        let now = Instant::now();
        let elapsed = now.duration_since(g.0);
        let due = elapsed >= Duration::from_secs(5)
            || ((pct - g.1).abs() >= 5.0 && elapsed >= Duration::from_secs(3));
        if due && text != g.2 {
            *g = (now, pct, text.clone());
            true
        } else {
            false
        }
    };
    if should_edit {
        ctx.edit(&text).await;
    }
}

pub(crate) async fn send_media(
    bot: &Bot,
    chat: ChatId,
    path: &Path,
    caption: &str,
) -> ResponseResult<()> {
    send_media_to(bot, Recipient::Id(chat), path, caption).await
}

/// Varian `send_media` ke tujuan apa pun (v42, no. 85): tujuan /saluran
/// dialamatkan lewat `Recipient` (ID numerik yang sudah terverifikasi admin).
pub(crate) async fn send_media_to(
    bot: &Bot,
    dest: Recipient,
    path: &Path,
    caption: &str,
) -> ResponseResult<()> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let file = InputFile::file(path);
    match ext.as_deref() {
        Some("mp4" | "mkv" | "webm" | "mov") => {
            bot.send_video(dest, file).caption(caption).await?;
        }
        Some("mp3" | "m4a" | "opus" | "ogg" | "aac" | "flac") => {
            bot.send_audio(dest, file).caption(caption).await?;
        }
        _ => {
            bot.send_document(dest, file).caption(caption).await?;
        }
    }
    Ok(())
}

/// Teruskan salinan hasil unduhan ke tujuan /saluran milik user (v42,
/// no. 85). Dipanggil setelah file berhasil terkirim ke chat asal. Bila
/// pengiriman ke tujuan gagal (bot dikeluarkan / bukan admin lagi): tujuan
/// dimatikan dan user diberi tahu SEKALI lewat DM (bukan di grup — tujuan
/// itu data pribadi user). Gagal kirim DM diabaikan.
async fn forward_result_to_channel(ctx: &JobCtx, path: &Path, caption: &str) {
    let lang = ctx.state.lang(ctx.uid);
    let Some(dest) = crate::lock_or_recover(&ctx.state.channel).active(ctx.uid) else {
        return;
    };
    if send_media_to(&ctx.bot, Recipient::Id(ChatId(dest.chat_id)), path, caption)
        .await
        .is_err()
    {
        ctx.state
            .channel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_enabled(ctx.uid, false);
        let _ = ctx
            .bot
            .send_message(
                ChatId(ctx.uid as i64),
                tf(lang, "saluran.send_failed", &[&dest.label]),
            )
            .await;
    }
}

pub(crate) async fn cleanup(file: Option<&Path>, dir: &Path) {
    if let Some(p) = file {
        if let Err(e) = tokio::fs::remove_file(p).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %p.display(), error = %e, "Gagal menghapus file");
            }
        }
    }
    if let Err(e) = tokio::fs::remove_dir_all(dir).await {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(dir = %dir.display(), error = %e, "Gagal menghapus folder sementara");
        }
    }
}

fn format_status(state: &AppState, uid: u64, lang: Lang) -> String {
    let now = Instant::now();
    let map = crate::lock_or_recover(&state.jobs);
    let Some(list) = map.get(&uid).filter(|l| !l.is_empty()) else {
        return t(lang, "status.no_active").into();
    };
    let rows: Vec<String> = list
        .iter()
        .map(|j| {
            format!(
                "- #{} | {} | {} ({})",
                j.id,
                stage_text(lang, &j.stage),
                truncate(&j.label, 60),
                fmt_dur(now.duration_since(j.started).as_secs_f64())
            )
        })
        .collect();
    tf(lang, "status.active_title", &[&rows.join("\n")])
}

fn startup_tiiezhu_notice(has_url: bool, has_key: bool) -> (bool, String) {
    match (has_url, has_key) {
        (true, true) => (
            false,
            "Layanan API: TIIEZHU_API_URL=terisi, TIIEZHU_API_KEY=terisi (nilai key disembunyikan). Mode API-first aktif dengan cadangan lokal.".into(),
        ),
        (true, false) => (
            true,
            "PERINGATAN: TIIEZHU_API_URL=terisi, tetapi TIIEZHU_API_KEY=KOSONG. Fitur API tidak aktif (bot memakai cadangan lokal). Isi TIIEZHU_API_KEY di panel .env (atau gunakan /daftar).".into(),
        ),
        (false, true) => (
            true,
            "PERINGATAN: TIIEZHU_API_KEY=terisi, tetapi TIIEZHU_API_URL=KOSONG. Fitur API belum aktif. Isi TIIEZHU_API_URL di panel .env.".into(),
        ),
        (false, false) => (
            true,
            "PERINGATAN: TIIEZHU_API_URL=KOSONG dan TIIEZHU_API_KEY=KOSONG. Fitur API tidak aktif (bot memakai cadangan lokal). Isi kedua variabel tersebut di panel .env.".into(),
        ),
    }
}

fn startup_poof_notice(has_poof_key: bool) -> (bool, String) {
    if has_poof_key {
        (
            false,
            "Hapus Latar: POOF_API_KEY=terisi (nilai key disembunyikan). Jalur utama aktif dengan cadangan otomatis."
                .into(),
        )
    } else {
        (
            true,
            "PERINGATAN: POOF_API_KEY=KOSONG. /removebg memakai jalur cadangan otomatis; isi POOF_API_KEY di panel .env untuk jalur utama."
                .into(),
        )
    }
}

fn scope_enabled(scopes: &[String], target: &str) -> bool {
    scopes
        .iter()
        .any(|s| s.eq_ignore_ascii_case("all") || s.eq_ignore_ascii_case(target))
}

fn format_api_feature_matrix(
    lang: Lang,
    key_active: bool,
    scopes: Option<&[String]>,
) -> Vec<String> {
    let mut rows = vec![t(lang, "status.feature_matrix_title").to_string()];
    if !key_active {
        rows.push(t(lang, "status.feature_no_key").into());
        rows.push(t(lang, "status.feature_dead_no_key").into());
        rows.push(t(lang, "status.feature_alive_no_key").into());
        return rows;
    }

    let groups: [(&str, &str, &str); 5] = [
        (
            "download",
            t(lang, "status.group_download"),
            "/facebook, /twitter, /soundcloud, /terabox, /bypass, /dl",
        ),
        (
            "media",
            t(lang, "status.group_media"),
            "/gdrive, /capcut, /mediafire, /pin, /qr, /ss, /sticker, /ampreset, /findpreset",
        ),
        (
            "stalk",
            t(lang, "status.group_stalk"),
            "/stalk youtube|spotify|telegram(/phone,/id)|tiktok|ig|x|github|discord, /stalkgame",
        ),
        (
            "music",
            t(lang, "status.group_music"),
            "/spotify, /apple, /playlist, /lirik, /sfx",
        ),
        (
            "all",
            t(lang, "status.group_member"),
            "/daftar & /start reg_<KODE> (konfirmasi Dashboard Anggota)",
        ),
    ];

    match scopes {
        Some(list) if !list.is_empty() => {
            for (scope, title, cmds) in groups {
                if scope_enabled(list, scope) {
                    rows.push(tf(lang, "status.matrix_active", &[title, scope, cmds]));
                } else {
                    rows.push(tf(lang, "status.matrix_inactive", &[title, scope, cmds]));
                }
            }
        }
        _ => {
            for (scope, title, cmds) in groups {
                rows.push(tf(lang, "status.matrix_noscope", &[title, scope, cmds]));
            }
        }
    }
    rows
}

async fn format_status_with_api(state: &AppState, uid: u64, lang: Lang) -> String {
    let mut text = format_status(state, uid, lang);
    let is_owner = state.config.is_admin(uid);
    let has_url = state.tiiezhu.has_url();
    let has_key = state.tiiezhu.has_key();
    let cancel = CancellationToken::new();

    if !is_owner {
        // Non-owner HANYA melihat pemakaian DIRINYA SENDIRI, batas pribadinya, dan info publik.
        let used_today = state.daily_jobs_used(uid);
        let max_mb = state.config.max_file_mb;
        let mut lines = vec![String::new(), t(lang, "status.usage_title").to_string()];
        match state.config.daily_job_limit() {
            Some(limit) => {
                let rem = limit.saturating_sub(used_today);
                lines.push(tf(
                    lang,
                    "status.jobs_today_limited",
                    &[
                        &used_today.to_string(),
                        &limit.to_string(),
                        &rem.to_string(),
                    ],
                ));
            }
            None => {
                lines.push(tf(
                    lang,
                    "status.jobs_today_unlimited",
                    &[&used_today.to_string()],
                ));
            }
        }
        if state.config.public_mode {
            lines.push(tf(
                lang,
                "status.limits_public",
                &[
                    &PUBLIC_MAX_ACTIVE_JOBS_PER_USER.to_string(),
                    &max_mb.to_string(),
                ],
            ));
        } else {
            lines.push(tf(lang, "status.limits_file", &[&max_mb.to_string()]));
        }
        // Saldo hadiah + status pengguna (v29). Hadiah tidak kedaluwarsa;
        // dipakai otomatis (terkecil dulu) saat jatah harian habis.
        let (gift_friend, gift_owner) = crate::lock_or_recover(&state.social).gift_balances(uid);
        let is_member = crate::lock_or_recover(&state.social).is_member(uid);
        lines.push(tf(lang, "status.gift_friend", &[&gift_friend.to_string()]));
        lines.push(tf(lang, "status.gift_owner", &[&gift_owner.to_string()]));
        lines.push(tf(
            lang,
            "status.user_status",
            &[if is_member {
                t(lang, "status.user_member")
            } else {
                t(lang, "status.user_guest")
            }],
        ));

        lines.push(String::new());
        lines.push(tf(
            lang,
            "status.service_info",
            &[&format!("{BOT_NAME} {BOT_VERSION}")],
        ));
        if has_url {
            match tokio::time::timeout(Duration::from_secs(3), state.tiiezhu.health(&cancel)).await
            {
                Ok(Ok(h)) => {
                    lines.push(tf(
                        lang,
                        "status.api_ok",
                        &[&h.status, &h.service, &h.version],
                    ));
                }
                Ok(Err(_)) => {
                    lines.push(t(lang, "status.api_down").into());
                }
                Err(_) => {
                    lines.push(t(lang, "status.api_slow").into());
                }
            }
        } else {
            lines.push(t(lang, "status.api_standalone").into());
        }

        // v37 no. 167: batas platform dari GET /v1/public-info (publik).
        // Gagal/timeout → lewati diam-diam, /status tetap jalan dengan info
        // yang ada (jangan gagal total karena satu GET).
        if has_url {
            if let Ok(Ok(info)) =
                tokio::time::timeout(Duration::from_secs(3), state.tiiezhu.public_info(&cancel))
                    .await
            {
                lines.extend(format_public_info_lines(lang, &info));
            }
        }

        // v29: deskripsi ketersediaan fitur dihapus untuk non-owner.
        // Tombol Minta/Kirim/Redeem/Lapor ada di keyboard /status.
        text.push('\n');
        text.push_str(&lines.join("\n"));
        return text;
    }

    // Owner (ALLOWED_USER_IDS) melihat tampilan diagnostik LENGKAP.
    let has_poof = state.config.poof_api_key.is_some();
    let has_scraperapi = state.config.scraperapi_to_key.is_some();
    let has_saucenao = state.config.saucenao_api_key.is_some();

    let url_badge = if has_url {
        t(lang, "status.badge_set")
    } else {
        t(lang, "status.badge_not_set")
    };
    let key_badge = if has_key {
        t(lang, "status.badge_installed")
    } else {
        t(lang, "status.badge_not_installed")
    };
    let poof_badge = if has_poof {
        t(lang, "status.badge_set")
    } else {
        t(lang, "status.badge_poof_empty")
    };
    let scraperapi_badge = if has_scraperapi {
        t(lang, "status.badge_scraper_set")
    } else {
        t(lang, "status.badge_scraper_empty")
    };
    let saucenao_badge = if has_saucenao {
        t(lang, "status.badge_saucenao_set")
    } else {
        t(lang, "status.badge_saucenao_empty")
    };

    let mut diag = vec![
        String::new(),
        tf(
            lang,
            "status.diag_title",
            &[&format!("{BOT_NAME} {BOT_VERSION}")],
        ),
        format!("• TIIEZHU_API_URL: {url_badge}"),
        format!("• TIIEZHU_API_KEY: {key_badge}"),
        format!("• POOF_API_KEY: {poof_badge}"),
        format!("• SCRAPERAPI_TO_KEY: {scraperapi_badge}"),
        format!("• SAUCENAO_API_KEY: {saucenao_badge}"),
        t(lang, "status.removebg_backup").into(),
    ];
    // Ringkasan sosial v29 (owner saja).
    {
        let (users, new_reports, blacklisted) =
            crate::lock_or_recover(&state.social).summary_counts();
        diag.push(tf(
            lang,
            "status.social_summary",
            &[
                &users.to_string(),
                &new_reports.to_string(),
                &blacklisted.to_string(),
            ],
        ));
    }

    if has_url {
        match tokio::time::timeout(Duration::from_secs(3), state.tiiezhu.health(&cancel)).await {
            Ok(Ok(h)) => {
                diag.push(tf(
                    lang,
                    "status.api_health_ok",
                    &[&h.status, &h.service, &h.version],
                ));
            }
            Ok(Err(e)) => {
                diag.push(tf(
                    lang,
                    "status.api_health_err",
                    &[&errsafe::safe_err(&e).to_string()],
                ));
            }
            Err(_) => {
                diag.push(t(lang, "status.api_health_timeout").into());
            }
        }
    } else {
        diag.push(t(lang, "status.api_health_skipped").into());
    }

    let mut key_active = false;
    let mut detected_scopes: Option<Vec<String>> = None;

    if has_url && has_key {
        match tokio::time::timeout(Duration::from_secs(3), state.tiiezhu.usage_me(&cancel)).await {
            Ok(Ok(u)) => {
                key_active = !u.key.revoked;
                let status_key = if u.key.revoked {
                    t(lang, "status.key_revoked")
                } else {
                    t(lang, "status.key_active")
                };
                diag.push(tf(
                    lang,
                    "status.key_line",
                    &[&u.key.name, &u.key.masked_key, status_key],
                ));
                if !u.key.scopes.is_empty() {
                    diag.push(tf(lang, "status.scopes", &[&u.key.scopes.join(", ")]));
                    detected_scopes = Some(u.key.scopes.clone());
                } else {
                    diag.push(t(lang, "status.scopes_missing").into());
                }
                if let Some(ref exp) = u.key.expires_at_wib {
                    diag.push(tf(lang, "status.key_expiry", &[exp]));
                }
                let is_owner_key = u
                    .key
                    .kind
                    .as_deref()
                    .is_some_and(|k| k.eq_ignore_ascii_case("owner"));
                let is_total_mode = u
                    .quota
                    .quota_mode
                    .as_deref()
                    .or(u.key.quota_mode.as_deref())
                    .is_some_and(|m| m.eq_ignore_ascii_case("total"));
                if is_owner_key {
                    diag.push(tf(
                        lang,
                        "status.quota_owner",
                        &[&u.quota.date_wib, &u.quota.requests_today.to_string()],
                    ));
                } else if is_total_mode {
                    let t_used = u.quota.total_used.or(u.key.total_used).unwrap_or(0);
                    let t_limit = u.quota.total_limit.or(u.key.total_limit).unwrap_or(0);
                    let t_rem = u
                        .quota
                        .total_remaining
                        .or(u.key.total_remaining)
                        .unwrap_or(t_limit.saturating_sub(t_used));
                    diag.push(tf(
                        lang,
                        "status.quota_total",
                        &[
                            &t_used.to_string(),
                            &t_limit.to_string(),
                            &t_rem.to_string(),
                        ],
                    ));
                } else {
                    diag.push(tf(
                        lang,
                        "status.quota_daily",
                        &[
                            &u.quota.date_wib,
                            &u.quota.requests_today.to_string(),
                            &u.quota.daily_limit.to_string(),
                            &u.quota.remaining_today.to_string(),
                        ],
                    ));
                }
                diag.push(tf(
                    lang,
                    "status.burst",
                    &[
                        &u.quota.burst_used_last_minute.to_string(),
                        &u.quota.burst_limit_per_minute.to_string(),
                        &u.total_requests.to_string(),
                    ],
                ));
                diag.push(tf(lang, "status.reset", &[&u.quota.reset_at_wib]));
            }
            Ok(Err(e)) => {
                diag.push(tf(
                    lang,
                    "status.usage_err",
                    &[&errsafe::safe_err(&e).to_string()],
                ));
            }
            Err(_) => {
                diag.push(t(lang, "status.usage_timeout").into());
            }
        }
    } else if has_url {
        diag.push(t(lang, "status.usage_no_key").into());
    } else if has_key {
        diag.push(t(lang, "status.usage_no_url").into());
    }

    // v37 no. 167: batas platform publik (sama seperti non-owner; gagal →
    // lewati diam-diam).
    if has_url {
        if let Ok(Ok(info)) =
            tokio::time::timeout(Duration::from_secs(3), state.tiiezhu.public_info(&cancel)).await
        {
            diag.extend(format_public_info_lines(lang, &info));
        }
    }

    diag.extend(format_api_feature_matrix(
        lang,
        key_active,
        detected_scopes.as_deref(),
    ));

    text.push('\n');
    text.push_str(&diag.join("\n"));
    text
}

/// Frame spinner untuk animasi /status (v43): 8 frame Braille.
const STATUS_SPINNER_FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

/// Teks satu frame spinner /status (v43): "🔄 Memeriksa status… ⠋".
pub(crate) fn spinner_status_text(lang: Lang, frame: usize) -> String {
    let frame = STATUS_SPINNER_FRAMES[frame % STATUS_SPINNER_FRAMES.len()];
    format!("{} {}", t(lang, "status.checking"), frame)
}

/// Kirim /status dengan animasi singkat (v43): tampilkan dulu pesan
/// "memeriksa…" yang berputar lewat edit pesan (4 frame × 400 ms ≈
/// 1,6 dtk, bersamaan dengan pengumpulan status), lalu edit jadi status
/// final + indikator live (🟢 + uptime). Bila edit gagal / kirim awal
/// gagal, jatuh kembali ke status statis (jangan gagalkan perintah).
/// `edit_msg`: pesan yang diedit (tombol menu Status) atau `None`
/// (perintah /status → kirim pesan baru).
async fn send_status_animated(
    bot: &Bot,
    chat: ChatId,
    state: &Arc<AppState>,
    uid: u64,
    lang: Lang,
    edit_msg: Option<MessageId>,
) -> ResponseResult<()> {
    let kb = social_ui::social_status_kb(lang, state.config.is_admin(uid));
    let status_fut = format_status_with_api(state, uid, lang);
    let msg_id = match edit_msg {
        Some(id) => {
            let _ = bot
                .edit_message_text(chat, id, spinner_status_text(lang, 0))
                .await;
            Some(id)
        }
        None => match bot.send_message(chat, spinner_status_text(lang, 0)).await {
            Ok(m) => Some(m.id),
            Err(_) => None,
        },
    };
    // Animasi (maks ~1,6 dtk) berjalan bersamaan dengan pengumpulan status.
    let anim_fut = async {
        if let Some(id) = msg_id {
            for frame in 1..STATUS_SPINNER_FRAMES.len().min(5) {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let _ = bot
                    .edit_message_text(chat, id, spinner_status_text(lang, frame))
                    .await;
            }
        }
    };
    let (status_text, _) = tokio::join!(status_fut, anim_fut);
    let uptime = fmt_dur(state.started_at.elapsed().as_secs_f64());
    let final_text = format!(
        "{}\n\n{}",
        tf(lang, "status.live_line", &[&uptime]),
        status_text
    );
    match msg_id {
        Some(id) => {
            if bot
                .edit_message_text(chat, id, final_text.clone())
                .reply_markup(kb.clone())
                .await
                .is_err()
            {
                bot.send_message(chat, final_text).reply_markup(kb).await?;
            }
        }
        None => {
            bot.send_message(chat, final_text).reply_markup(kb).await?;
        }
    }
    Ok(())
}

/// Baris batas platform dari `GET /v1/public-info` (v37 no. 167).
/// Hanya field yang terisi yang ditampilkan; angka diambil apa adanya dari
/// server (jangan hardcode default config — env server bisa mengubahnya).
fn format_public_info_lines(lang: Lang, info: &PublicInfoResponse) -> Vec<String> {
    let mut lines = vec![String::new(), t(lang, "status.public_title").to_string()];
    if let Some(n) = info.public_daily_limit {
        lines.push(tf(lang, "status.public_daily", &[&n.to_string()]));
    }
    if let Some(n) = info.public_max_keys_per_ip_day {
        lines.push(tf(lang, "status.public_keys_day", &[&n.to_string()]));
    }
    if let Some(n) = info.public_max_active_keys_per_ip {
        lines.push(tf(lang, "status.public_keys_active", &[&n.to_string()]));
    }
    if let Some(n) = info.public_max_daily_limit {
        lines.push(tf(lang, "status.public_max_daily", &[&n.to_string()]));
    }
    if let Some(n) = info.member_daily_limit {
        lines.push(tf(lang, "status.member_daily", &[&n.to_string()]));
    }
    if let Some(n) = info.member_max_keys_per_day {
        lines.push(tf(lang, "status.member_keys_day", &[&n.to_string()]));
    }
    if let Some(n) = info.member_max_active_keys {
        lines.push(tf(lang, "status.member_keys_active", &[&n.to_string()]));
    }
    if let Some(r) = &info.quota_reset_at_wib {
        lines.push(tf(lang, "status.public_reset", &[r]));
    }
    lines
}

fn cancel_msg(state: &AppState, uid: u64, target: Option<u64>, lang: Lang) -> String {
    match state.cancel_job(uid, target) {
        Some(id) => tf(lang, "cancel.sent", &[&id.to_string()]),
        None => t(lang, "cancel.no_job").into(),
    }
}

/// Parse argumen `/convert` (format + lebar) dari perintah/caption.
/// `Err(msg)` = pesan ramah yang sudah jadi untuk dikirim ke user.
fn parse_convert_cmd(
    format_raw: Option<&str>,
    width_raw: Option<&str>,
    lang: Lang,
) -> Result<tool_handlers::MediaToolKind, String> {
    let format = tool_handlers::parse_convert_format(format_raw).map_err(|()| {
        tf(
            lang,
            "media.convert_bad_format",
            &[format_raw.unwrap_or("")],
        )
    })?;
    let width = tool_handlers::parse_convert_width(width_raw)
        .map_err(|()| tf(lang, "media.convert_bad_width", &[width_raw.unwrap_or("")]))?;
    Ok(tool_handlers::MediaToolKind::Convert { format, width })
}

fn parse_quality(arg: Option<&str>, lang: Lang) -> std::result::Result<DlReq, String> {
    let Some(raw) = arg else {
        return Ok(DlReq {
            quality: None,
            audio_only: false,
        });
    };
    let lower = raw.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "audio" | "audio-only" | "mp3") {
        return Ok(DlReq {
            quality: None,
            audio_only: true,
        });
    }
    match lower.strip_suffix('p').unwrap_or(&lower).parse::<u32>() {
        Ok(q) if (144..=4320).contains(&q) => Ok(DlReq {
            quality: Some(q),
            audio_only: false,
        }),
        _ => Err(t(lang, "job.invalid_quality").into()),
    }
}

fn fmt_info(info: &MediaInfo, max_mb: u64, lang: Lang) -> String {
    let size = info
        .file_size_bytes
        .map_or_else(|| t(lang, "job.size_unknown").into(), fmt_bytes);
    let dur = if info.duration.is_finite() && info.duration > 0.0 {
        fmt_dur(info.duration)
    } else {
        "-".into()
    };
    tf(
        lang,
        "job.info_text",
        &[
            &truncate(non_empty(&info.title, "-"), 200),
            non_empty(&info.platform, "-"),
            non_empty(&info.uploader, "-"),
            &dur,
            &size,
            &info.format_count.to_string(),
            &max_mb.to_string(),
        ],
    )
}

fn non_empty<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    let t = s.trim();
    if t.is_empty() {
        fallback
    } else {
        t
    }
}

pub(crate) fn fmt_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1_073_741_824.0 {
        format!("{:.2} GB", b / 1_073_741_824.0)
    } else if b >= 1_048_576.0 {
        format!("{:.1} MB", b / 1_048_576.0)
    } else if b >= 1024.0 {
        format!("{:.0} KB", b / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn fmt_dur(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".into();
    }
    let t = secs.round() as u64;
    let (h, m, s) = (t / 3600, (t % 3600) / 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.into()
    } else {
        format!("{}...", s.chars().take(max).collect::<String>())
    }
}

fn parse_hd_resolution(
    arg: Option<&str>,
    lang: Lang,
) -> std::result::Result<Option<u8>, &'static str> {
    let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match raw.trim_end_matches(['x', 'X']) {
        "2" => Ok(Some(2)),
        "4" => Ok(Some(4)),
        _ => Err(t(lang, "tool.hd_invalid_res")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fmt_dur_handles_nan_and_inf() {
        assert_eq!(fmt_dur(f64::NAN), "0:00");
        assert_eq!(fmt_dur(f64::INFINITY), "0:00");
        assert_eq!(fmt_dur(-5.0), "0:00");
        assert_eq!(fmt_dur(65.0), "1:05");
        assert_eq!(fmt_dur(3661.0), "1:01:01");
    }

    #[test]
    fn test_parse_quality() {
        assert!(parse_quality(None, Lang::Id).unwrap().quality.is_none());
        assert!(parse_quality(Some("audio"), Lang::Id).unwrap().audio_only);
        assert!(parse_quality(Some("MP3"), Lang::Id).unwrap().audio_only);
        assert_eq!(
            parse_quality(Some("720p"), Lang::Id).unwrap().quality,
            Some(720)
        );
        assert_eq!(
            parse_quality(Some("2160"), Lang::Id).unwrap().quality,
            Some(2160)
        );
        assert!(parse_quality(Some("50"), Lang::Id).is_err());
        assert!(parse_quality(Some("abc"), Lang::Id).is_err());
        // Pesan error mengikuti bahasa.
        assert!(parse_quality(Some("abc"), Lang::En)
            .unwrap_err()
            .contains("Invalid quality"));
        assert!(parse_quality(Some("abc"), Lang::Id)
            .unwrap_err()
            .contains("tidak valid"));
    }

    #[test]
    fn test_parse_hd_resolution() {
        assert_eq!(parse_hd_resolution(None, Lang::Id).unwrap(), None);
        assert_eq!(parse_hd_resolution(Some("2"), Lang::Id).unwrap(), Some(2));
        assert_eq!(parse_hd_resolution(Some("4x"), Lang::Id).unwrap(), Some(4));
        assert!(parse_hd_resolution(Some("8"), Lang::Id).is_err());
        assert!(parse_hd_resolution(Some("abc"), Lang::Id).is_err());
        assert_eq!(
            parse_hd_resolution(Some("8"), Lang::En).unwrap_err(),
            "Invalid HD resolution. Use /hd, /hd 2, or /hd 4."
        );
    }

    #[test]
    fn test_menus_and_help_limits() {
        let pages: Vec<InlineKeyboardMarkup> = (1..=MENU_PAGE_COUNT)
            .map(|p| menu_page_kb(p, Lang::Id, false))
            .collect();
        let sg_kb = tool_handlers::stalk_game_picker_kb(Lang::Id);
        let ssoc_kb = tool_handlers::stalk_social_picker_kb(Lang::Id);
        let cnv_kb = tool_handlers::canvas_picker_kb(Lang::Id);
        let fp_kb = tool_handlers::findpreset_prompt_kb(Lang::Id);
        assert_eq!(pages.len(), 1);
        for kb in pages.iter().chain([&sg_kb, &ssoc_kb, &cnv_kb, &fp_kb]) {
            for row in &kb.inline_keyboard {
                for btn in row {
                    if let teloxide::types::InlineKeyboardButtonKind::CallbackData(data) = &btn.kind
                    {
                        assert!(!data.is_empty());
                        assert!(
                            data.len() <= 64,
                            "callback_data terlalu panjang ({} bytes): {data}",
                            data.len()
                        );
                    }
                }
            }
        }
        let max = tiiezhu::TELEGRAM_MAX_TEXT_CHARS;
        let user = Some("FreeToolsBot");
        // v36: /help dikirim 2 pesan — tiap bagian harus < batas Telegram.
        for (lang, pub_mode) in [(Lang::Id, false), (Lang::Id, true), (Lang::En, true)] {
            let (a, b) = help_text_parts(lang, 50, pub_mode, Some(30), None);
            assert!(
                a.chars().count() < max,
                "help bagian 1 ({lang:?}, publik={pub_mode}) {} karakter >= {max}",
                a.chars().count()
            );
            assert!(
                b.chars().count() < max,
                "help bagian 2 ({lang:?}, publik={pub_mode}) {} karakter >= {max}",
                b.chars().count()
            );
        }
        assert!(menu_page_text(1, Lang::Id, 50, false, user).chars().count() < max);
        assert!(menu_page_text(1, Lang::Id, 50, true, None).chars().count() < max);
        assert!(
            start_text(Lang::Id, 50, true, Some(30), user)
                .chars()
                .count()
                < max
        );
        assert!(start_text(Lang::Id, 50, false, None, None).chars().count() < max);
        assert!(
            start_text(Lang::En, 50, true, Some(30), user)
                .chars()
                .count()
                < max
        );
        assert!(!start_text(Lang::Id, 50, true, Some(30), user).contains("Tiiezhu Downloader"));
        assert!(
            start_text(Lang::Id, 50, true, Some(30), user).contains("✅ Bot resmi: @FreeToolsBot")
        );
        assert!(menu_page_text(1, Lang::Id, 50, true, user).contains("✅ Bot resmi: @FreeToolsBot"));
        assert!(start_text(Lang::Id, 50, true, Some(30), user).contains("oleh Tiiezhu"));
        assert!(help_text(Lang::Id, 50, true, Some(30), None).contains("/daftar"));
        assert!(help_text(Lang::Id, 50, true, Some(30), None).contains("/language"));
        assert!(help_text(Lang::Id, 50, true, Some(30), None).contains("/privacy"));
        assert!(!help_text(Lang::Id, 50, true, Some(30), None).contains("/jpg2xml"));
        assert!(!help_text(Lang::Id, 50, true, Some(30), None).contains("/verify"));
        assert!(!help_text(Lang::Id, 50, true, Some(30), None).contains("/llm"));
        assert!(!start_text(Lang::Id, 50, true, Some(30), user).contains("/llm"));
        assert!(!start_text(Lang::Id, 50, true, Some(30), user).contains("/jpg2xml"));
        for p in 1..=MENU_PAGE_COUNT {
            assert!(menu_page_text(p, Lang::Id, 50, false, user).chars().count() < max);
            assert!(menu_page_text(p, Lang::En, 50, false, user).chars().count() < max);
        }
    }

    #[test]
    fn test_parse_start_register_code_and_bypass_menu_mode() {
        assert_eq!(parse_start_register_code("reg_Ab12Cd34"), Some("Ab12Cd34"));
        assert_eq!(
            parse_start_register_code("  reg_XYZ98765  "),
            Some("XYZ98765")
        );
        assert_eq!(parse_start_register_code("reg_"), Some(""));
        assert_eq!(parse_start_register_code("hello"), None);
        assert_eq!(parse_start_register_code(""), None);
        assert_eq!(menu_callback_mode("menu:bypass"), Some(AwaitMode::Bypass));
    }

    #[test]
    fn test_rebrand_no_nexa_in_user_facing_texts() {
        let user = Some("FreeToolsBot");
        let mut texts = vec![
            start_text(Lang::Id, 50, false, None, user),
            start_text(Lang::Id, 50, true, Some(30), user),
            start_text(Lang::En, 50, true, Some(30), user),
            help_text(Lang::Id, 50, false, None, None),
            help_text(Lang::Id, 50, true, Some(30), None),
            help_text(Lang::En, 50, true, Some(30), None),
            menu_page_text(1, Lang::Id, 50, false, user),
            menu_page_text(1, Lang::Id, 50, true, user),
            identity::verify_text(user, Lang::Id),
            identity::verify_text(user, Lang::En),
        ];
        for p in 1..=MENU_PAGE_COUNT {
            texts.push(menu_page_text(p, Lang::Id, 50, false, user));
            texts.push(menu_page_text(p, Lang::Id, 50, true, user));
            texts.push(menu_page_text(p, Lang::En, 50, false, user));
        }
        for text in &texts {
            assert!(
                !text.to_ascii_lowercase().contains("nexa"),
                "Teks user-facing tidak boleh menyebut Nexa: {text}"
            );
            assert!(
                !text.contains("NEXA_API_KEY")
                    && !text.contains("TIIEZHU_API_KEY")
                    && !text.contains("TIIEZHU_API_URL")
                    && !text.contains("tz_live_"),
                "Teks user-facing tidak boleh membocorkan nama variabel env API atau prefix key: {text}"
            );
        }
        let modes = [
            AwaitMode::RemoveBg,
            AwaitMode::Hd(None),
            AwaitMode::Hd(Some(4)),
            AwaitMode::Bypass,
            AwaitMode::StalkSocial(SocialPlatform::TikTok),
            AwaitMode::StalkSocial(SocialPlatform::Instagram),
            AwaitMode::StalkSocial(SocialPlatform::Discord),
            AwaitMode::Stream,
            AwaitMode::AmGen,
        ];
        for mode in modes {
            let p = prompt_text(Lang::Id, mode.clone());
            let p_en = prompt_text(Lang::En, mode);
            assert!(
                !p_en.to_ascii_lowercase().contains("nexa"),
                "Prompt EN tidak boleh menyebut Nexa: {p_en}"
            );
            assert!(
                !p.to_ascii_lowercase().contains("nexa"),
                "Prompt tidak boleh menyebut Nexa: {p}"
            );
            assert!(
                !p.contains("clooud.my.id &"),
                "Prompt privasi tidak boleh menyebut penyedia spesifik: {p}"
            );
        }
    }

    #[test]
    fn test_halaman_rename_replaces_alat_v11() {
        let mut all_kbs: Vec<InlineKeyboardMarkup> = (1..=MENU_PAGE_COUNT)
            .map(|p| menu_page_kb(p, Lang::Id, false))
            .collect();
        all_kbs.extend([
            tool_handlers::page_back_kb(3, Lang::Id),
            tool_handlers::findpreset_prompt_kb(Lang::Id),
            tool_handlers::stalk_game_picker_kb(Lang::Id),
            tool_handlers::stalk_social_picker_kb(Lang::Id),
            tool_handlers::canvas_picker_kb(Lang::Id),
        ]);
        for kb in &all_kbs {
            for row in &kb.inline_keyboard {
                for btn in row {
                    assert!(
                        !btn.text.contains("Alat v"),
                        "Label tombol tidak boleh menyebut 'Alat v*': {}",
                        btn.text
                    );
                }
            }
        }
        for p in 1..=MENU_PAGE_COUNT {
            let txt = menu_page_text(p, Lang::Id, 50, false, None);
            assert!(txt.contains("Menu Utama"));
            assert!(!txt.contains("Alat v"));
            assert!(!txt.contains("Halaman 2/3") && !txt.contains("Halaman 3/3"));
            let txt_en = menu_page_text(p, Lang::En, 50, false, None);
            assert!(txt_en.contains("Main Menu"));
        }
        let help = help_text(Lang::Id, 50, false, None, None);
        // v51: /help tidak lagi memakai judul "HALAMAN N" (menu kini grup).
        assert!(!help.contains("HALAMAN 1"));
        assert!(!help.contains("HALAMAN 2"));
        assert!(!help.contains("HALAMAN 3"));
        assert!(!help.contains("ALAT LANJUTAN (Hal 3)"));
    }

    #[test]
    fn test_start_verify_gate_and_verify_run_callback() {
        // /start harus menampilkan HANYA satu tombol Verifikasi Bot (verify:run), bukan menu langsung.
        let skb = start_verify_kb(Lang::Id);
        assert_eq!(skb.inline_keyboard.len(), 1);
        assert_eq!(skb.inline_keyboard[0].len(), 1);
        assert_eq!(skb.inline_keyboard[0][0].text, "✅ Verifikasi Bot");
        assert_eq!(
            skb.inline_keyboard[0][0].kind,
            teloxide::types::InlineKeyboardButtonKind::CallbackData("verify:run".into())
        );

        // verify:run lolos (expected cocok) -> tampilkan hasil verify_text + tombol "📋 Buka Menu" ("menu:main").
        let (ok_text, ok_kb) =
            evaluate_verify_run(Lang::Id, Some("@FreeToolsBot"), Some("freetoolsbot"));
        assert!(ok_text.contains("@freetoolsbot"));
        let ok_kb = ok_kb.expect("verifikasi lolos harus menyertakan tombol Buka Menu");
        assert_eq!(ok_kb.inline_keyboard.len(), 1);
        assert_eq!(ok_kb.inline_keyboard[0].len(), 1);
        assert_eq!(ok_kb.inline_keyboard[0][0].text, "📋 Buka Menu");
        assert_eq!(
            ok_kb.inline_keyboard[0][0].kind,
            teloxide::types::InlineKeyboardButtonKind::CallbackData("menu:main".into())
        );

        // verify:run lolos saat expected kosong -> tetap mengarah ke menu.
        let (_ok2_text, ok2_kb) = evaluate_verify_run(Lang::Id, None, Some("FreeToolsBot"));
        assert!(ok2_kb.is_some());

        // verify:run GAGAL (username tidak cocok) -> tampilkan peringatan dan JANGAN tampilkan tombol menu.
        let (fail_text, fail_kb) =
            evaluate_verify_run(Lang::Id, Some("FreeToolsBot"), Some("FakeCloneBot"));
        assert!(fail_text.contains("GAGAL") || fail_text.contains("tidak cocok"));
        assert!(
            fail_kb.is_none(),
            "verifikasi gagal TIDAK boleh menampilkan tombol menu"
        );

        // verify:run GAGAL (actual None saat expected diset) -> tanpa tombol menu.
        let (_fail2_text, fail2_kb) = evaluate_verify_run(Lang::Id, Some("FreeToolsBot"), None);
        assert!(fail2_kb.is_none());
    }

    #[test]
    fn test_stream_url_classification_over_limit_and_menu_routing() {
        use crate::stream::{
            classify_stream_url, decide_stream_delivery, format_browser_only_text,
            format_terabox_stream_picker, parse_ytdlp_stream_json, stream_result_kb,
            StreamDeliveryPlan, StreamSourceKind,
        };

        // 1. Klasifikasi URL: Terabox / video langsung / web video / tidak didukung & SSRF.
        assert_eq!(
            classify_stream_url(Lang::Id, "https://1024terabox.com/s/1AbCdEfGh")
                .unwrap()
                .1,
            StreamSourceKind::Terabox
        );
        assert_eq!(
            classify_stream_url(Lang::Id, "https://www.terabox.com/sharing/link?surl=1XyZ99")
                .unwrap()
                .1,
            StreamSourceKind::Terabox
        );
        for direct in [
            "https://cdn.example.com/video/sample.mp4",
            "https://cdn.example.com/clip.WEBM?sig=abc",
            "https://cdn.example.com/movie.mov#t=10",
            "https://cdn.example.com/film.mkv",
        ] {
            assert_eq!(
                classify_stream_url(Lang::Id, direct).unwrap().1,
                StreamSourceKind::DirectVideo,
                "Harus terdeteksi sebagai DirectVideo: {direct}"
            );
        }
        assert_eq!(
            classify_stream_url(Lang::Id, "https://www.youtube.com/watch?v=dQw4w9WgXcQ")
                .unwrap()
                .1,
            StreamSourceKind::WebVideo
        );
        assert_eq!(
            classify_stream_url(Lang::Id, "https://ucvideo.example.com/v/98765")
                .unwrap()
                .1,
            StreamSourceKind::WebVideo
        );
        for bad in [
            "",
            "bukan-url",
            "ftp://example.com/video.mp4",
            "http://127.0.0.1/video.mp4",
            "http://localhost:8080/video.mp4",
            "http://192.168.1.10/video.mp4",
            "http://169.254.169.254/latest/meta-data/",
            "https://example.com/photo.jpg",
            "https://example.com/document.pdf",
            "https://example.com/archive.zip",
            "https://1024terabox.com/tanpa-kode-share",
        ] {
            assert!(
                classify_stream_url(Lang::Id, bad).is_err(),
                "URL harus ditolak: {bad}"
            );
        }

        // 2. Cabang > 50 MB: JANGAN unduh, arahkan ke browser dengan tombol URL.
        let max_bytes = 50 * 1024 * 1024;
        let over_plan = decide_stream_delivery(
            Some(65 * 1024 * 1024),
            max_bytes,
            Some("https://cdn.example.com/big.mp4"),
            "https://share.example.com/big",
        );
        assert_eq!(
            over_plan,
            StreamDeliveryPlan::BrowserOnly {
                browser_url: "https://cdn.example.com/big.mp4".into(),
                size_bytes: 65 * 1024 * 1024,
                max_mb: 50,
            }
        );
        let over_text = format_browser_only_text(Lang::Id, "film_besar.mp4", 65 * 1024 * 1024, 50);
        assert!(over_text.contains("50 MB"));
        assert!(over_text.contains("film_besar.mp4"));

        let ok_plan = decide_stream_delivery(
            Some(20 * 1024 * 1024),
            max_bytes,
            Some("https://cdn.example.com/small.mp4"),
            "https://share.example.com/small",
        );
        assert_eq!(
            ok_plan,
            StreamDeliveryPlan::DownloadAndSend {
                browser_url: Some("https://cdn.example.com/small.mp4".into()),
            }
        );

        let kb = stream_result_kb(Lang::Id, Some("https://cdn.example.com/big.mp4"));
        let has_browser_btn = kb.inline_keyboard.iter().flatten().any(|b| {
            b.text == "▶️ Putar di browser"
                && matches!(b.kind, teloxide::types::InlineKeyboardButtonKind::Url(_))
        });
        assert!(
            has_browser_btn,
            "Harus ada tombol URL '▶️ Putar di browser'"
        );

        // 3. Multi-file Terabox picker.
        let tb_info = tiiezhu::TeraboxInfo {
            share_url: "https://1024terabox.com/s/1multi".into(),
            surl: "1multi".into(),
            files: vec![
                tiiezhu::TeraboxFile {
                    filename: "ep1.mp4".into(),
                    size_bytes: 12 * 1024 * 1024,
                    is_dir: false,
                    dlink: Some("https://d.terabox.example/ep1.mp4".into()),
                },
                tiiezhu::TeraboxFile {
                    filename: "ep2.mp4".into(),
                    size_bytes: 80 * 1024 * 1024,
                    is_dir: false,
                    dlink: Some("https://d.terabox.example/ep2.mp4".into()),
                },
            ],
        };
        let (picker_text, picker_kb) =
            format_terabox_stream_picker(Lang::Id, "abcd1234", &tb_info, max_bytes);
        assert!(picker_text.contains("ep1.mp4"));
        assert!(picker_text.contains("ep2.mp4"));
        let has_pick_0 = picker_kb.inline_keyboard.iter().flatten().any(|b| {
            b.kind
                == teloxide::types::InlineKeyboardButtonKind::CallbackData("sttb:abcd1234:0".into())
        });
        assert!(
            has_pick_0,
            "Harus ada tombol pilih file Terabox sttb:abcd1234:0"
        );

        // 4. Parser metadata yt-dlp JSON.
        let ytdlp_sample = serde_json::json!({
            "title": "Contoh Video",
            "ext": "mp4",
            "url": "https://rr1.googlevideo.com/videoplayback?id=1",
            "filesize": 15_000_000u64,
        });
        let parsed = parse_ytdlp_stream_json(&ytdlp_sample).unwrap();
        assert_eq!(parsed.title, "Contoh Video");
        assert_eq!(parsed.filesize, Some(15_000_000));
        assert_eq!(
            parsed.direct_url.as_deref(),
            Some("https://rr1.googlevideo.com/videoplayback?id=1")
        );

        // 5. Routing callback tombol menu & dokumentasi /start + /help.
        let dl_kb = menu_group_kb("download", 1, Lang::Id, false);
        let has_stream_btn = dl_kb.inline_keyboard.iter().flatten().any(|b| {
            b.text == "▶️ Streaming Video"
                && b.kind
                    == teloxide::types::InlineKeyboardButtonKind::CallbackData("menu:stream".into())
        });
        assert!(
            has_stream_btn,
            "Tombol '▶️ Streaming Video' harus ada di grup Download"
        );
        assert_eq!(menu_callback_mode("menu:stream"), Some(AwaitMode::Stream));
        assert_eq!(menu_group_for_mode(AwaitMode::Stream), "download");
        assert!(help_text(Lang::Id, 50, false, None, None).contains("/stream"));
        assert!(start_text(Lang::Id, 50, false, None, Some("FreeToolsBot")).contains("/stream"));
    }

    #[test]
    fn test_public_guard_active_job_limit_and_cooldown() {
        let mut guard = UserRateGuard::default();
        let t0 = Instant::now();

        // Private mode allows concurrent jobs without cooldown.
        assert!(guard.check_and_mark_job_start(1, 1, false, t0).is_ok());

        // Public mode: first job allowed.
        assert!(guard.check_and_mark_job_start(10, 0, true, t0).is_ok());
        // Public mode: second active job for same user blocked immediately.
        assert_eq!(
            guard.check_and_mark_job_start(10, 1, true, t0 + Duration::from_secs(1)),
            Err(JobGuardBlock::ActiveJobLimit)
        );
        // Public mode: even after job finishes (active=0), 10s cooldown blocks until >= 10s.
        assert_eq!(
            guard.check_and_mark_job_start(10, 0, true, t0 + Duration::from_secs(4)),
            Err(JobGuardBlock::Cooldown { remaining_secs: 6 })
        );
        // Different user is unaffected.
        assert!(guard
            .check_and_mark_job_start(20, 0, true, t0 + Duration::from_secs(4))
            .is_ok());
        // After 10s elapsed, original user is allowed again.
        assert!(guard
            .check_and_mark_job_start(10, 0, true, t0 + Duration::from_secs(10))
            .is_ok());
    }

    #[test]
    fn test_wib_day_rolls_over_at_midnight_wib() {
        // 2026-11-30 16:59:59 UTC = 23:59:59 WIB; 17:00:00 UTC = 00:00:00 WIB hari berikutnya.
        let base = 1_796_057_999; // 2026-11-30 23:59:59 WIB
        assert_eq!(wib_day(base + 1), wib_day(base) + 1);
        assert_eq!(wib_day(base), wib_day(base - 3600));
    }

    #[test]
    fn test_daily_quota_limit_and_reset() {
        let mut g = UserRateGuard::default();
        let day = 20_000;
        for _ in 0..3 {
            assert!(g.check_daily_quota(5, Some(3), day).is_ok());
            g.record_daily_job(5, day);
        }
        assert_eq!(
            g.check_daily_quota(5, Some(3), day),
            Err(JobGuardBlock::DailyQuota { limit: 3 })
        );
        // User lain tidak terpengaruh.
        assert!(g.check_daily_quota(6, Some(3), day).is_ok());
        // Hari berikutnya (WIB) kuota reset.
        assert!(g.check_daily_quota(5, Some(3), day + 1).is_ok());
        g.record_daily_job(5, day + 1);
        assert!(g.check_daily_quota(5, Some(3), day + 1).is_ok());
        // Tanpa batas (0) tidak pernah menolak.
        for _ in 0..100 {
            g.record_daily_job(9, day);
        }
        assert!(g.check_daily_quota(9, None, day).is_ok());
    }

    #[test]
    fn test_anti_flood_identical_commands_window() {
        let mut guard = UserRateGuard::default();
        let t0 = Instant::now();

        for i in 0..4 {
            assert_eq!(
                guard.check_flood(7, "/status", t0 + Duration::from_millis(i * 200)),
                FloodVerdict::Allow
            );
        }
        // 5th identical command within 3s triggers single notification + block.
        assert_eq!(
            guard.check_flood(7, "/status", t0 + Duration::from_millis(900)),
            FloodVerdict::BlockAndNotify
        );
        // 6th identical command within same window is silently ignored.
        assert_eq!(
            guard.check_flood(7, "/status", t0 + Duration::from_millis(1200)),
            FloodVerdict::BlockSilent
        );
        // Different command resets identical-command flood counter.
        assert_eq!(
            guard.check_flood(7, "/help", t0 + Duration::from_millis(1300)),
            FloodVerdict::Allow
        );
        // After 3s window passes, same command allowed again.
        assert_eq!(
            guard.check_flood(7, "/status", t0 + Duration::from_secs(5)),
            FloodVerdict::Allow
        );
    }

    #[test]
    fn test_v36_help_parts_join_to_full_text() {
        for lang in [Lang::Id, Lang::En] {
            for pub_mode in [false, true] {
                let full = help_text(lang, 50, pub_mode, Some(30), Some("FreeToolsBot"));
                let (a, b) = help_text_parts(lang, 50, pub_mode, Some(30), Some("FreeToolsBot"));
                assert_eq!(format!("{a}\n\n{b}"), full);
                assert!(a.contains("/info"), "bagian 1 harus memuat hal.1");
                assert!(a.contains("/igstory"), "bagian 1 harus memuat hal.2");
                assert!(b.contains("/ajukan"), "bagian 2 harus memuat hal.3");
                assert!(b.contains("/privacy"), "bagian 2 harus memuat privasi");
            }
        }
    }

    #[test]
    fn test_v37_public_info_lines_show_only_filled_fields() {
        use crate::tiiezhu::PublicInfoResponse;
        let full = PublicInfoResponse {
            service: "tiiezhu-api".into(),
            version: "1.32.0".into(),
            owner_telegram_username: None,
            bot_username: Some("FreeToolsBot".into()),
            public_daily_limit: Some(25),
            public_max_keys_per_ip_day: Some(25),
            public_max_active_keys_per_ip: Some(25),
            public_max_daily_limit: Some(100),
            member_daily_limit: Some(50),
            member_max_keys_per_day: Some(10),
            member_max_active_keys: Some(25),
            default_scope: Some("all".into()),
            quota_reset_at_wib: Some("2026-12-06T00:00:00+07:00".into()),
        };
        let lines = format_public_info_lines(Lang::Id, &full).join("\n");
        assert!(lines.contains("25"), "{lines}");
        assert!(lines.contains("100"), "{lines}");
        assert!(lines.contains("50"), "{lines}");
        assert!(lines.contains("2026-12-06"), "{lines}");
        let lines_en = format_public_info_lines(Lang::En, &full).join("\n");
        assert!(lines_en.contains("25"), "{lines_en}");

        // Semua opsional kosong → hanya judul yang tampil (tanpa angka karangan).
        let empty = PublicInfoResponse {
            service: "tiiezhu-api".into(),
            version: "1.32.0".into(),
            owner_telegram_username: None,
            bot_username: None,
            public_daily_limit: None,
            public_max_keys_per_ip_day: None,
            public_max_active_keys_per_ip: None,
            public_max_daily_limit: None,
            member_daily_limit: None,
            member_max_keys_per_day: None,
            member_max_active_keys: None,
            default_scope: None,
            quota_reset_at_wib: None,
        };
        let lines = format_public_info_lines(Lang::Id, &empty);
        assert_eq!(lines.len(), 2, "{lines:?}");
        // Parse tahan server lama tanpa field public_* (serde default).
        let parsed: PublicInfoResponse =
            serde_json::from_str(r#"{"service":"tiiezhu-api","version":"1.26.1"}"#).unwrap();
        assert!(parsed.public_daily_limit.is_none());
    }

    #[test]
    fn test_anti_flood_total_messages_window() {
        let mut guard = UserRateGuard::default();
        let t0 = Instant::now();

        // 20 perintah berbeda dalam 10 detik masih diizinkan.
        for i in 0..20 {
            assert_eq!(
                guard.check_flood(7, &format!("/cmd{i}"), t0 + Duration::from_millis(i * 200)),
                FloodVerdict::Allow,
                "pesan ke-{} harus Allow",
                i + 1
            );
        }
        // Pesan ke-21 (perintah berbeda lagi) -> blokir + notifikasi.
        assert_eq!(
            guard.check_flood(7, "/cmd20", t0 + Duration::from_millis(4100)),
            FloodVerdict::BlockAndNotify
        );
        // Pesan ke-22 -> blokir diam (notifikasi sekali per jendela).
        assert_eq!(
            guard.check_flood(7, "/cmd21", t0 + Duration::from_millis(4300)),
            FloodVerdict::BlockSilent
        );
        // Setelah jendela 10 detik lewat, diizinkan lagi.
        assert_eq!(
            guard.check_flood(7, "/cmd22", t0 + Duration::from_secs(11)),
            FloodVerdict::Allow
        );
    }

    #[test]
    fn test_v36_crypto_short_id_unique_hex() {
        let a = crypto_short_id();
        let b = crypto_short_id();
        assert_eq!(a.len(), 16, "{a}");
        assert_eq!(b.len(), 16, "{b}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "dua id acak harus berbeda");
    }

    // --- v41: /botinfo ------------------------------------------------------

    fn botinfo_test_params() -> BotInfoParams<'static> {
        BotInfoParams {
            bot_name: BOT_NAME,
            username: Some("freetools_app_bot"),
            bot_id: Some(1234567890),
            total_features: CANONICAL_COMMANDS.len(),
            uptime: "2j 15m".to_string(),
            maintenance_on: false,
        }
    }

    #[test]
    fn botinfo_card_shows_all_fields_and_no_key_info() {
        for lang in [Lang::Id, Lang::En] {
            let card = format_botinfo_card(lang, &botinfo_test_params());
            // Semua field yang diminta user ada.
            assert!(card.contains("Free Tools"), "{card}");
            assert!(card.contains("freetools_app_bot"), "{card}");
            assert!(card.contains("1234567890"), "{card}");
            assert!(card.contains("Tiiezhu"), "{card}");
            assert!(card.contains("89"), "{card}");
            assert!(card.contains("https://tiiezhu.my.id"), "{card}");
            assert!(card.contains("v78"), "{card}");
            assert!(card.contains("2j 15m"), "{card}");
            // v43: ping API + versi API TIDAK dibawa di kartu ini.
            let lower = card.to_ascii_lowercase();
            for gone in ["ping api", "api ping", "versi api", "api version"] {
                assert!(
                    !lower.contains(gone),
                    "kartu /botinfo masih memuat '{gone}': {card}"
                );
            }
            // TANPA info api-key apa pun (nama key, sisa kuota, ID key,
            // batas key). Label "API Key" pada baris website BOLEH ada —
            // itu nama situs yang diminta user, bukan info key.
            for bad in [
                "testing",
                "remaining",
                "daily_limit",
                "kuota",
                "quota",
                "key id",
                "id key",
                "masked",
                "tz_live",
            ] {
                assert!(
                    !lower.contains(bad),
                    "kartu /botinfo memuat info key '{bad}': {card}"
                );
            }
        }
    }

    #[test]
    fn botinfo_card_without_id_is_honest() {
        let mut p = botinfo_test_params();
        p.bot_id = None;
        p.username = None;
        p.maintenance_on = true;
        for lang in [Lang::Id, Lang::En] {
            let card = format_botinfo_card(lang, &p);
            // Tanpa ID: baris ID tidak ada (jangan klaim ID yang tidak diketahui).
            assert!(!card.contains("1234567890"), "{card}");
            assert!(
                !card.to_ascii_lowercase().contains("id bot:"),
                "kartu tanpa ID tetap menampilkan baris ID: {card}"
            );
            assert!(
                !card.to_ascii_lowercase().contains("bot id:"),
                "kartu tanpa ID tetap menampilkan baris ID: {card}"
            );
            // Username fallback tetap tampil.
            assert!(card.contains("freetools_app_bot"), "{card}");
        }
    }

    #[test]
    fn botinfo_total_features_equals_canonical_count() {
        assert_eq!(CANONICAL_COMMANDS.len(), 91);
        let card = format_botinfo_card(Lang::Id, &botinfo_test_params());
        assert!(
            card.contains("91 perintah"),
            "total fitur harus 91 (dihitung dari kanonis): {card}"
        );
        let card_en = format_botinfo_card(Lang::En, &botinfo_test_params());
        assert!(
            card_en.contains("91 commands"),
            "total fitur EN harus 91: {card_en}"
        );
    }

    #[test]
    fn botinfo_keyboard_website_only() {
        // v60: tombol Owner dihapus; kartu /botinfo hanya punya tombol
        // Website (URL https://tiiezhu.my.id) di kedua bahasa.
        for lang in [Lang::Id, Lang::En] {
            let kb = botinfo_kb(lang);
            let flat: Vec<_> = kb.inline_keyboard.iter().flatten().collect();
            assert_eq!(flat.len(), 1, "kartu /botinfo harus punya 1 tombol");
            assert!(
                !flat.iter().any(|b| b.text.contains("Owner")),
                "tombol Owner harus sudah hilang"
            );
            let website = &flat[0];
            assert!(website.text.contains("Website"));
            match &website.kind {
                teloxide::types::InlineKeyboardButtonKind::Url(u) => {
                    assert_eq!(u.as_str(), "https://tiiezhu.my.id/");
                }
                other => panic!("tombol Website harus URL, dapat {other:?}"),
            }
        }
        // Callback tombol Owner lama tidak lagi dirutekan.
        assert_eq!(route_callback("botinfo:owner"), None);
    }

    #[test]
    fn rate_picker_and_skip_keyboards() {
        // Pemilih bintang: 5 tombol ⭐1–⭐5 dengan callback rate:1..rate:5.
        let kb = rate_picker_kb(Lang::Id);
        let mut cbs: Vec<String> = Vec::new();
        for row in &kb.inline_keyboard {
            for btn in row {
                assert!(
                    btn.text.starts_with('⭐'),
                    "label tombol rate: {}",
                    btn.text
                );
                if let teloxide::types::InlineKeyboardButtonKind::CallbackData(d) = &btn.kind {
                    cbs.push(d.clone());
                } else {
                    panic!("tombol rate harus callback, bukan URL");
                }
            }
        }
        assert_eq!(cbs, ["rate:1", "rate:2", "rate:3", "rate:4", "rate:5"]);
        // Tombol Lewati: callback rate:skip.
        let skip = rate_skip_kb(Lang::En);
        let btn = &skip.inline_keyboard[0][0];
        assert!(
            btn.text.contains("Skip"),
            "label tombol lewati: {}",
            btn.text
        );
        match &btn.kind {
            teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => {
                assert_eq!(d, "rate:skip");
            }
            other => panic!("tombol Lewati harus callback, dapat {other:?}"),
        }
        // Routing callback rate.
        assert_eq!(route_callback("rate:3"), Some(CallbackRoute::Rate("3")));
        assert_eq!(
            route_callback("rate:skip"),
            Some(CallbackRoute::Rate("skip"))
        );
        assert!(!route_callback("rate:3").unwrap().starts_job());
        // Prompt pendapat: bintang ikut disebut, tombol Lewati tersedia.
        let ask = tf(Lang::Id, "tool.rate_note_ask", &["5"]);
        assert!(ask.contains("5/5"), "{ask}");
        assert!(ask.contains("Lewati"), "{ask}");
    }

    #[test]
    fn public_texts_carry_no_provider_names() {
        // v43: deskripsi/prompt/help/privasi tidak boleh membawa nama
        // penyedia pihak ketiga (aturan i18n.rs:10).
        const BAD: [&str; 8] = [
            "sauceNAO",
            "yandex",
            "urlscan",
            "google safe browsing",
            "zapi",
            "jere",
            "com1",
            "isan",
        ];
        for lang in [Lang::Id, Lang::En] {
            let texts = [
                t(lang, "prompt.cekgambar").to_string(),
                t(lang, "prompt.cekaman").to_string(),
                t(lang, "privacy.text").to_string(),
                t(lang, "tool.cekgambar_unavailable").to_string(),
                t(lang, "tool.cekgambar_fallback").to_string(),
                t(lang, "tool.cekaman_unconfigured").to_string(),
                tf(lang, "tool.update_text", &[BOT_VERSION]),
                help_text(lang, 50, false, None, None),
            ];
            for text in &texts {
                let lower = text.to_ascii_lowercase();
                for bad in BAD {
                    assert!(
                        !lower.contains(&bad.to_ascii_lowercase()),
                        "teks publik memuat nama penyedia '{bad}': {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn status_spinner_frames_are_distinct_and_live_line_has_uptime() {
        // 8 frame spinner berbeda-beda.
        let mut seen = std::collections::HashSet::new();
        for i in 0..STATUS_SPINNER_FRAMES.len() {
            let text = spinner_status_text(Lang::Id, i);
            assert!(text.contains("Memeriksa status"), "{text}");
            assert!(seen.insert(text), "frame spinner duplikat pada indeks {i}");
        }
        // Frame di luar jangkauan membungkus (tidak panic).
        let _ = spinner_status_text(Lang::En, 100);
        // Baris live memuat uptime.
        let live = tf(Lang::Id, "status.live_line", &["2j 15m"]);
        assert!(live.contains('🟢'), "{live}");
        assert!(live.contains("2j 15m"), "{live}");
    }

    #[test]
    fn test_stalk_discord_routing_and_card_formatting() {
        let ssoc_kb = tool_handlers::stalk_social_picker_kb(Lang::Id);
        let has_discord_btn = ssoc_kb.inline_keyboard.iter().flatten().any(|btn| {
            btn.text.contains("Discord")
                && matches!(
                    &btn.kind,
                    teloxide::types::InlineKeyboardButtonKind::CallbackData(d) if d == "ssoc:discord"
                )
        });
        assert!(
            has_discord_btn,
            "stalk_social_picker_kb harus punya tombol Discord dengan callback ssoc:discord"
        );

        assert_eq!(
            menu_group_for_mode(AwaitMode::StalkSocial(SocialPlatform::Discord)),
            "game"
        );
        let dc_prompt = prompt_text(Lang::Id, AwaitMode::StalkSocial(SocialPlatform::Discord));
        assert!(dc_prompt.contains("Discord"));
        assert!(!dc_prompt.to_ascii_lowercase().contains("nexa"));

        let help = help_text(Lang::Id, 50, false, None, None);
        assert!(help.contains("/stalkdiscord"));
        assert!(help.contains("Cek profil publik medsos"));

        let prof = tiiezhu::PublicProfile {
            platform_label: "TikTok".into(),
            display_name: "TikTok".into(),
            username: Some("tiktok".into()),
            id: Some("107955".into()),
            bio: Some("Bio singkat".into()),
            avatar_url: Some("https://example.com/a.jpg".into()),
            avatar_hd_url: Some("https://example.com/a_hd.jpg".into()),
            banner_url: None,
            profile_url: Some("https://www.tiktok.com/@tiktok".into()),
            is_private: false,
            fields: vec![("Jumlah Video".into(), "1.520".into())],
            media_items: vec![tiiezhu::ProfileMediaItem {
                title: "Video Keren".into(),
                url: "https://www.tiktok.com/@tiktok/video/123".into(),
                meta: Some("0:18".into()),
                downloadable: true,
            }],
            ml_source: None,
            media_note: None,
        };
        let card = tool_handlers::format_profile_card(Lang::Id, "🎵", &prof);
        assert!(card.contains("Video Keren"));
        assert!(card.contains("1.520"));
    }

    #[test]
    fn test_no_quran_doa_ayat_in_start_and_help_texts() {
        let user = Some("FreeToolsBot");
        let texts = [
            start_text(Lang::Id, 50, false, None, user),
            start_text(Lang::Id, 50, true, Some(30), user),
            start_text(Lang::En, 50, true, Some(30), user),
            help_text(Lang::Id, 50, false, None, None),
            help_text(Lang::Id, 50, true, Some(30), None),
            help_text(Lang::En, 50, true, Some(30), None),
        ];
        for text in &texts {
            let lower = text.to_ascii_lowercase();
            for forbidden in ["/quran", "/doa", "/ayat", "quran", "qur'an", "doa", "ayat"] {
                assert!(
                    !lower.contains(forbidden),
                    "Teks /start atau /help tidak boleh mengandung '{forbidden}':\n{text}"
                );
            }
        }
    }

    #[test]
    fn test_v51_group_menu_structure_navigation_and_uniqueness() {
        use std::collections::HashMap;
        use teloxide::types::InlineKeyboardButtonKind;

        assert_eq!(MENU_PAGE_COUNT, 1);

        let callbacks_of = |kb: &InlineKeyboardMarkup| -> Vec<String> {
            kb.inline_keyboard
                .iter()
                .flatten()
                .filter_map(|b| match &b.kind {
                    InlineKeyboardButtonKind::CallbackData(cb) => Some(cb.clone()),
                    _ => None,
                })
                .collect()
        };

        // Callback halaman lama dialihkan dengan ramah ke halaman utama (1) —
        // tombol lama di pesan yang sudah terkirim tetap berfungsi.
        for old in [
            "menu:p2",
            "menu:more",
            "menu:p3",
            "menu:p4",
            "menu:p5",
            "menu:p6",
            "menu:v10",
        ] {
            assert_eq!(resolve_menu_callback(old), Some(1), "{old}");
        }
        assert_eq!(resolve_menu_callback("menu:p1"), Some(1));
        assert_eq!(resolve_menu_callback("menu:main"), Some(1));
        for invalid in ["menu:p0", "menu:p7", "menu:download", "menu:quran", ""] {
            assert_eq!(resolve_menu_callback(invalid), None);
        }

        // Halaman utama HANYA berisi 6 tombol grup (diurutkan abjad) + nav + home.
        let main_kb = menu_page_kb(1, Lang::Id, false);
        let rows = &main_kb.inline_keyboard;
        let group_rows = &rows[..rows.len() - 2];
        let mut main_cbs: Vec<String> = Vec::new();
        for row in group_rows {
            assert!((1..=2).contains(&row.len()), "baris grup harus 1–2 kolom");
            for btn in row {
                let InlineKeyboardButtonKind::CallbackData(ref cb) = btn.kind else {
                    panic!("Tombol grup harus berupa CallbackData: {}", btn.text);
                };
                assert!(
                    cb.starts_with("menu:g:"),
                    "halaman utama hanya boleh berisi tombol grup, ditemukan {cb}"
                );
                main_cbs.push(cb.clone());
            }
        }
        assert_eq!(main_cbs.len(), 6, "harus tepat 6 grup");
        // Urutan abjad (tanpa emoji): Download, Foto & Desain, Game & Profil,
        // Kontrol, Musik, Telegram Checker.
        let labels: Vec<String> = group_rows
            .iter()
            .flatten()
            .map(|b| menu_sort_key(&b.text))
            .collect();
        let mut sorted = labels.clone();
        sorted.sort();
        assert_eq!(labels, sorted, "tombol grup harus urut abjad: {labels:?}");
        assert!(labels[0].starts_with("download"));
        assert!(labels[5].starts_with("telegram checker"));
        // Baris navigasi (1 halaman) + home.
        let nav_row = &rows[rows.len() - 2];
        assert_eq!(nav_row.len(), 3);
        assert_eq!(nav_row[0].text, "◀️");
        assert_eq!(nav_row[1].text, "• 1 •");
        assert_eq!(nav_row[2].text, "▶️");
        let home_row = rows.last().unwrap();
        assert_eq!(home_row.len(), 1);
        assert_eq!(home_row[0].text, "🏠 Menu Utama");
        assert_eq!(
            home_row[0].kind,
            InlineKeyboardButtonKind::CallbackData("menu:p1".into())
        );

        // Teks halaman utama: menyebut grup + OSINT merah, tanpa nomor halaman lama.
        let txt = menu_page_text(1, Lang::Id, 50, false, None);
        assert!(txt.contains("Menu Utama"));
        assert!(txt.contains("🔴 Telegram Checker"));
        assert!(!txt.contains("Halaman 2/3") && !txt.contains("Halaman 3/3"));
        assert_eq!(
            main_menu_kb(Lang::Id, false),
            menu_page_kb(1, Lang::Id, false)
        );

        // Semua fitur lama tetap bisa dicapai dari halaman utama dalam
        // MAKSIMAL 2 ketuk (grup → fitur); tiap callback tepat 1 kali.
        // 65 callback lama + menu:igstory (baru masuk grup Game & Profil).
        let expected_tools: [&str; 68] = [
            "menu:download",
            "menu:audio",
            "menu:photo",
            "menu:thumb",
            "menu:capcut",
            "menu:mediafire",
            "menu:file",
            "menu:info",
            "menu:spotify",
            "menu:apple",
            "menu:play",
            "menu:cari",
            "menu:playlist",
            "menu:lirik",
            "menu:sfx",
            "menu:tomp3",
            "menu:lagu",
            "menu:voicefx",
            "menu:removebg",
            "menu:hd",
            "menu:sticker",
            "menu:pin",
            "menu:ss",
            "menu:qr",
            "menu:bypass",
            "menu:cleanexif",
            "menu:findcreator",
            "menu:topdf",
            "menu:cekgambar",
            "menu:cekaman",
            "menu:tempmail",
            "menu:cekaislop",
            "menu:google",
            "menu:obflua",
            "menu:tools",
            "menu:timpateks",
            "menu:welcome",
            "menu:audiosticker",
            "menu:stalkgame",
            "menu:stalk",
            "menu:ampreset",
            "menu:amgen",
            "menu:findpreset",
            "menu:canvas",
            "menu:facebook",
            "menu:twitter",
            "menu:soundcloud",
            "menu:gdrive",
            "menu:stream",
            "menu:terabox",
            "menu:upload",
            "menu:status",
            "menu:cancel",
            "menu:ping",
            "menu:hemat",
            "menu:share",
            "menu:rate",
            "menu:update",
            "menu:reset",
            "menu:cekblokir",
            "menu:ajukan",
            "menu:help",
            "menu:daftar",
            "menu:member",
            "menu:email",
            "menu:language",
            "menu:botinfo",
            "menu:igstory",
        ];
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (group, features) in MENU_GROUP_FEATURES {
            let total_pages = features.len().div_ceil(14);
            for sub in 1..=total_pages as u8 {
                let kb = menu_group_kb(group, sub, Lang::Id, false);
                let rows = &kb.inline_keyboard;
                // Baris terakhir = kembali ke Menu Utama.
                let home_row = rows.last().unwrap();
                assert_eq!(home_row.len(), 1);
                assert_eq!(home_row[0].text, "🏠 Menu Utama");
                assert_eq!(
                    home_row[0].kind,
                    InlineKeyboardButtonKind::CallbackData("menu:p1".into())
                );
                for row in &rows[..rows.len() - 1] {
                    // Baris navigasi sub-halaman (hanya Foto) dilewati.
                    if row.iter().any(|b| {
                        matches!(&b.kind, InlineKeyboardButtonKind::CallbackData(cb)
                            if cb.starts_with("menu:g:"))
                    }) {
                        continue;
                    }
                    let mut page_labels = Vec::new();
                    for btn in row {
                        assert!(
                            (1..=2).contains(&row.len()),
                            "Grup {group}: baris fitur harus 1–2 kolom"
                        );
                        let InlineKeyboardButtonKind::CallbackData(ref cb) = btn.kind else {
                            panic!("Tombol fitur harus berupa CallbackData: {}", btn.text);
                        };
                        assert!(!cb.is_empty() && cb.len() <= 64);
                        let combined = format!("{} {}", btn.text, cb).to_ascii_lowercase();
                        for forbidden in ["quran", "qur'an", "doa", "ayat"] {
                            assert!(
                                !combined.contains(forbidden),
                                "Tombol tidak boleh berisi '{forbidden}': {} ({cb})",
                                btn.text
                            );
                        }
                        page_labels.push(menu_sort_key(&btn.text));
                        *seen.entry(cb.clone()).or_insert(0) += 1;
                    }
                    let mut sorted_labels = page_labels.clone();
                    sorted_labels.sort();
                    assert_eq!(
                        page_labels, sorted_labels,
                        "Grup {group} hal. {sub}: tombol harus urut abjad: {page_labels:?}"
                    );
                }
            }
        }
        assert_eq!(
            seen.len(),
            expected_tools.len(),
            "jumlah tool unik harus tepat {}",
            expected_tools.len()
        );
        for tool in expected_tools {
            assert_eq!(
                seen.get(tool).copied(),
                Some(1),
                "Tool '{tool}' harus muncul tepat 1 kali di semua halaman grup"
            );
        }
        // Foto & Desain dipecah 2 halaman dengan navigasi antar-halaman.
        let foto_p1 = menu_group_kb("foto", 1, Lang::Id, false);
        let foto_p2 = menu_group_kb("foto", 2, Lang::Id, false);
        assert_ne!(foto_p1.inline_keyboard, foto_p2.inline_keyboard);
        assert!(
            callbacks_of(&foto_p1).iter().any(|c| c == "menu:g:foto:2"),
            "hal. 1 Foto harus punya tombol ke hal. 2"
        );
        assert!(
            callbacks_of(&foto_p2).iter().any(|c| c == "menu:g:foto:1"),
            "hal. 2 Foto harus punya tombol ke hal. 1"
        );
        // Grup tak dikenal → halaman utama (bukan tombol mati).
        assert_eq!(
            menu_group_kb("tidak-ada", 1, Lang::Id, false),
            menu_page_kb(1, Lang::Id, false)
        );
        // Grup checker ada di halaman utama, dan pemilih checker (stub publik)
        // memuat tautan bot resmi + /cekid + kembali ke Menu Utama.
        assert!(main_cbs.iter().any(|c| c == "menu:g:checker"));
        let checker = tool_handlers::telegram_checker_picker_kb(Lang::Id, true);
        let checker_cbs = callbacks_of(&checker);
        assert!(
            checker_cbs.iter().any(|c| c == "menu:cekid"),
            "pemilih checker (grup) harus memuat menu:cekid"
        );
        assert!(
            !checker_cbs.iter().any(|c| c == "menu:jejak"),
            "pemilih checker publik tidak boleh memuat menu:jejak"
        );
        assert!(
            !checker_cbs.iter().any(|c| c == "menu:stalk"),
            "pemilih checker (grup) tidak boleh kembali ke Cek Profil"
        );
        assert!(
            checker_cbs.iter().any(|c| c == "menu:p1"),
            "pemilih checker (grup) harus kembali ke Menu Utama"
        );
        // Semua callback grup ter-route.
        for cb in main_cbs.iter().chain(seen.keys()) {
            assert!(
                is_handled_callback(cb),
                "callback grup '{cb}' tidak punya handler!"
            );
        }
        assert!(is_handled_callback("menu:g:download"));
        assert!(is_handled_callback("menu:g:foto:2"));
        // Grup tak dikenal tetap ter-route (handler mengembalikan halaman
        // utama), jadi callback-nya tidak mati.
        assert!(is_handled_callback("menu:g:tidak-ada"));
        // EN: grup Kontrol memuat tombol bahasa; urutan abjad EN juga benar.
        let kontrol_en = menu_group_kb("kontrol", 1, Lang::En, false);
        assert!(
            callbacks_of(&kontrol_en)
                .iter()
                .any(|c| c == "menu:language"),
            "grup Kontrol EN harus memuat tombol menu:language"
        );
        let main_en = menu_page_kb(1, Lang::En, false);
        let labels_en: Vec<String> = main_en
            .inline_keyboard
            .iter()
            .flatten()
            .take(6)
            .map(|b| menu_sort_key(&b.text))
            .collect();
        let mut sorted_en = labels_en.clone();
        sorted_en.sort();
        assert_eq!(
            labels_en, sorted_en,
            "tombol grup EN harus urut abjad: {labels_en:?}"
        );
        assert!(labels_en[0].starts_with("controls"));
        assert!(labels_en[5].starts_with("telegram checker"));

        // Pastikan tombol stalker baru (YouTube, Spotify, Telegram) & perintah baru ada di picker + /help.
        let ssoc = tool_handlers::stalk_social_picker_kb(Lang::Id);
        for cb in [
            "ssoc:youtube",
            "ssoc:spotify",
            "ssoc:telegram",
            "ssoc:github",
            "ssoc:x",
        ] {
            assert!(
                ssoc.inline_keyboard
                    .iter()
                    .flatten()
                    .any(|b| { b.kind == InlineKeyboardButtonKind::CallbackData(cb.into()) }),
                "stalk_social_picker_kb harus memuat {cb}"
            );
        }
        let help = help_text(Lang::Id, 50, false, None, None);
        for cmd in [
            "/facebook",
            "/twitter",
            "/soundcloud",
            "/gdrive",
            "youtube",
            "spotify",
            "telegram",
            "/language",
            "/privacy",
        ] {
            assert!(help.contains(cmd), "/help harus menyebut {cmd}");
        }
        let help_en = help_text(Lang::En, 50, false, None, None);
        for cmd in ["/language", "/privacy", "/minta", "/redeem", "/lapor"] {
            assert!(help_en.contains(cmd), "/help EN harus menyebut {cmd}");
        }
    }

    #[test]
    fn test_v51_command_mention_to_other_bot_is_ignored() {
        // Tanpa mention → untuk bot ini. Mention ke username sendiri
        // (case-insensitive) → untuk bot ini.
        assert!(!command_for_other_bot("/dl", Some("freetools_app_bot")));
        assert!(!command_for_other_bot(
            "/dl@freetools_app_bot",
            Some("freetools_app_bot")
        ));
        assert!(!command_for_other_bot(
            "/dl@FreeTools_App_Bot",
            Some("freetools_app_bot")
        ));
        // Mention ke bot lain → bukan untuk bot ini.
        assert!(command_for_other_bot(
            "/dl@botlain",
            Some("freetools_app_bot")
        ));
        assert!(command_for_other_bot(
            "/start@botlain",
            Some("freetools_app_bot")
        ));
        // Username sendiri belum diketahui (getMe gagal) → terima seperti dulu.
        assert!(!command_for_other_bot("/dl@botlain", None));
    }

    #[tokio::test]
    async fn test_status_diagnostics_reports_env_health_and_quota_without_leaking_key() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let secret_key = "tz_test_statusdiagsecret0123456789ab";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("GET /health") {
                        r#"{"status":"ok","service":"tiiezhu-api","version":"1.14.0","time_wib":"2026-12-01T12:00:00+07:00"}"#
                    } else if first.contains("x-test-no-scopes") {
                        r#"{"key":{"name":"bot-old","masked_key":"tz_test_stat...","revoked":false},"quota":{"date_wib":"2026-12-01","daily_limit":30,"requests_today":2,"remaining_today":28,"reset_at_wib":"2026-12-02T00:00:00+07:00","burst_limit_per_minute":10,"burst_used_last_minute":1},"total_requests":2}"#
                    } else {
                        r#"{"key":{"name":"bot-freetools","masked_key":"tz_test_stat...","scopes":["download","stalk"],"revoked":false,"expires_at_wib":"2026-12-31T12:00:00+07:00"},"quota":{"date_wib":"2026-12-01","daily_limit":30,"requests_today":4,"remaining_today":26,"reset_at_wib":"2026-12-02T00:00:00+07:00","burst_limit_per_minute":10,"burst_used_last_minute":1},"total_requests":4}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let make_state = |url: Option<String>, key: Option<String>| {
            let tiiezhu = TiiezhuApiClient::new(
                url.clone(),
                key.clone(),
                None,
                "yt-dlp".into(),
                "ffmpeg".into(),
            )
            .unwrap();
            let config = Config {
                bot_token: "12345:dummy_token_abcdefghijklmnopqrst".into(),
                expected_bot_username: None,
                allowed_user_ids: std::collections::HashSet::from([42]),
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
                job_timeout_secs: 600,
                tiiezhu_api_url: url,
                tiiezhu_api_key: key,
                discord_bot_token: None,
                poof_api_key: None,
                scraperapi_to_key: None,
                saucenao_api_key: None,
                urlscan_api_key: None,
                google_safe_browsing_api_key: None,
                social_data_path: PathBuf::from("./data/social.json"),
                owner_username: None,
                database_url: None,
                db_read_primary: false,
                uc_drive_cookie: None,
            };
            AppState {
                semaphore: Arc::new(Semaphore::new(2)),
                http: tools::build_http_client().unwrap(),
                tiiezhu,
                pending: Mutex::default(),
                search_cache: Mutex::default(),
                playlist_cache: Mutex::default(),
                preset_search_cache: Mutex::default(),
                preset_catalog_cache: Mutex::default(),
                terabox_stream_cache: Mutex::default(),
                awaiting: Mutex::default(),
                amgen_pending: Mutex::default(),
                rate_guard: Mutex::default(),
                next_id: AtomicU64::new(1),
                jobs: Mutex::default(),
                bot_username: Some("freetoolsbot".into()),
                bot_id: Some(1234567890),
                tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
                channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
                social: std::sync::Mutex::new(social::SocialStore::in_memory()),
                social_drafts: Mutex::default(),
                member_sessions: Mutex::default(),
                failed_dl: Mutex::default(),
                started_at: Instant::now(),
                error_reports: Mutex::default(),
                voicefx_pending: Mutex::default(),
                hd_pending: Mutex::default(),
                maintenance: Mutex::new(maintenance::Maintenance::off()),
                maintenance_path: std::env::temp_dir().join("omniget_maint_test.json"),
                config,
            }
        };

        // Case 1: Both URL & key missing
        let s_none = make_state(None, None);
        let out_none = format_status_with_api(&s_none, 42, Lang::Id).await;
        assert!(out_none.contains("v78"), "{out_none}");
        assert!(out_none.contains("POOF_API_KEY: ⚪ Kosong"), "{out_none}");
        assert!(
            out_none.contains("Cadangan hapus latar (/removebg): ✅ Tersedia"),
            "{out_none}"
        );
        assert!(
            out_none.contains("TIIEZHU_API_URL: ❌ Belum diisi"),
            "{out_none}"
        );
        assert!(
            out_none.contains("TIIEZHU_API_KEY: ❌ Belum terpasang"),
            "{out_none}"
        );
        assert!(out_none.contains("Status Fitur API"), "{out_none}");

        // Case 2: URL set, key missing -> /health still probed and key absence clearly diagnosed
        let base = format!("http://{addr}");
        let s_nokey = make_state(Some(base.clone()), None);
        let out_nokey = format_status_with_api(&s_nokey, 42, Lang::Id).await;
        assert!(
            out_nokey.contains("TIIEZHU_API_URL: ✅ Terisi"),
            "{out_nokey}"
        );
        assert!(
            out_nokey.contains("TIIEZHU_API_KEY: ❌ Belum terpasang"),
            "{out_nokey}"
        );
        assert!(out_nokey.contains("v1.14.0"), "{out_nokey}");
        assert!(
            out_nokey.contains("TIIEZHU_API_KEY belum diisi"),
            "{out_nokey}"
        );
        assert!(out_nokey.contains("tidak aktif"), "{out_nokey}");

        // Case 3: Both set -> /health + /v1/usage/me (with scopes + feature matrix), raw key NEVER leaked
        let s_both = make_state(Some(base), Some(secret_key.into()));
        let out_both = format_status_with_api(&s_both, 42, Lang::Id).await;
        assert!(
            out_both.contains("TIIEZHU_API_URL: ✅ Terisi"),
            "{out_both}"
        );
        assert!(
            out_both.contains("TIIEZHU_API_KEY: ✅ Terpasang"),
            "{out_both}"
        );
        assert!(out_both.contains("v1.14.0"), "{out_both}");
        assert!(out_both.contains("download, stalk"), "{out_both}");
        assert!(out_both.contains("4/30 (sisa 26)"), "{out_both}");
        assert!(out_both.contains("Downloader API"), "{out_both}");
        assert!(out_both.contains("/bypass"), "{out_both}");
        assert!(out_both.contains("/apple"), "{out_both}");
        assert!(out_both.contains("/findpreset"), "{out_both}");
        assert!(out_both.contains("Stalker API"), "{out_both}");
        assert!(out_both.contains("Media API"), "{out_both}");
        assert!(out_both.contains("Musik API"), "{out_both}");
        assert!(
            !out_both.contains(secret_key),
            "Raw API key tidak boleh bocor: {out_both}"
        );

        // Startup diagnostic warning check (key missing vs both present)
        let (warn_missing, msg_missing) = startup_tiiezhu_notice(true, false);
        assert!(warn_missing);
        assert!(msg_missing.contains("TIIEZHU_API_KEY"), "{msg_missing}");
        assert!(msg_missing.contains("/daftar"), "{msg_missing}");
        let (warn_ok, msg_ok) = startup_tiiezhu_notice(true, true);
        assert!(!warn_ok);
        assert!(msg_ok.contains("terisi"), "{msg_ok}");

        // Startup Poof notice + /status with POOF_API_KEY set (never leaks value)
        assert_eq!(BOT_VERSION, "v78");
        let (poof_warn_empty, poof_msg_empty) = startup_poof_notice(false);
        assert!(poof_warn_empty);
        assert!(poof_msg_empty.contains("POOF_API_KEY"), "{poof_msg_empty}");
        assert!(
            poof_msg_empty.contains("jalur cadangan otomatis"),
            "{poof_msg_empty}"
        );
        let (poof_warn_set, poof_msg_set) = startup_poof_notice(true);
        assert!(!poof_warn_set);
        assert!(
            poof_msg_set.contains("POOF_API_KEY=terisi"),
            "{poof_msg_set}"
        );

        let poof_secret = "poof_live_status_secret_value_012345";
        let mut s_poof = make_state(None, None);
        s_poof.config.poof_api_key = Some(poof_secret.into());
        let out_poof = format_status_with_api(&s_poof, 42, Lang::Id).await;
        assert!(out_poof.contains("v78"), "{out_poof}");
        assert!(out_poof.contains("POOF_API_KEY: ✅ Terisi"), "{out_poof}");
        assert!(
            out_poof.contains("Cadangan hapus latar (/removebg): ✅ Tersedia"),
            "{out_poof}"
        );
        assert!(
            !out_poof.contains(poof_secret),
            "POOF_API_KEY value must never appear in /status: {out_poof}"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn test_status_diagnostics_owner_and_total_quota_modes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let owner_key = "tz_test_ownerkeysecret0123456789abcd";
        let total_key = "tz_test_totalkeysecret0123456789abcd";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let owner_key_srv = owner_key.to_string();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let ok_key = owner_key_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("GET /health") {
                        r#"{"status":"ok","service":"tiiezhu-api","version":"1.14.0","time_wib":"2026-12-01T12:00:00+07:00"}"#
                    } else if req.contains(&ok_key) {
                        r#"{"key":{"name":"owner-main","masked_key":"tz_test_owne...","scopes":["all"],"revoked":false,"kind":"owner","quota_mode":"daily"},"quota":{"date_wib":"2026-12-01","daily_limit":50,"requests_today":17,"remaining_today":33,"quota_mode":"daily","reset_at_wib":"2026-12-02T00:00:00+07:00","burst_limit_per_minute":60,"burst_used_last_minute":2},"total_requests":99}"#
                    } else {
                        r#"{"key":{"name":"promo-pack","masked_key":"tz_test_tota...","scopes":["all"],"revoked":false,"kind":"normal","quota_mode":"total","total_limit":500,"total_used":120,"total_remaining":380,"expires_at_wib":"2026-12-31T23:59:59+07:00"},"quota":{"date_wib":"2026-12-01","daily_limit":50,"requests_today":5,"remaining_today":380,"quota_mode":"total","total_limit":500,"total_used":120,"total_remaining":380,"reset_at_wib":"2026-12-31T23:59:59+07:00","burst_limit_per_minute":10,"burst_used_last_minute":1},"total_requests":120}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let make_state = |key: &str| {
            let base = format!("http://{addr}");
            let tiiezhu = TiiezhuApiClient::new(
                Some(base.clone()),
                Some(key.to_string()),
                None,
                "yt-dlp".into(),
                "ffmpeg".into(),
            )
            .unwrap();
            let config = Config {
                bot_token: "12345:dummy_token_abcdefghijklmnopqrst".into(),
                expected_bot_username: None,
                allowed_user_ids: std::collections::HashSet::from([42]),
                public_mode: true,
                omniget_bin: "omniget".into(),
                ytdlp_bin: "yt-dlp".into(),
                ffmpeg_bin: "ffmpeg".into(),
                upscaler_bin: "upscaler".into(),
                upscaler_model_dir: PathBuf::from("."),
                download_dir: PathBuf::from("./downloads"),
                max_concurrent_jobs: 2,
                max_daily_jobs_per_user: 30,
                max_file_mb: 50,
                job_timeout_secs: 600,
                tiiezhu_api_url: Some(base),
                tiiezhu_api_key: Some(key.to_string()),
                discord_bot_token: None,
                poof_api_key: None,
                scraperapi_to_key: None,
                saucenao_api_key: None,
                urlscan_api_key: None,
                google_safe_browsing_api_key: None,
                social_data_path: PathBuf::from("./data/social.json"),
                owner_username: None,
                database_url: None,
                db_read_primary: false,
                uc_drive_cookie: None,
            };
            AppState {
                semaphore: Arc::new(Semaphore::new(2)),
                http: tools::build_http_client().unwrap(),
                tiiezhu,
                pending: Mutex::default(),
                search_cache: Mutex::default(),
                playlist_cache: Mutex::default(),
                preset_search_cache: Mutex::default(),
                preset_catalog_cache: Mutex::default(),
                terabox_stream_cache: Mutex::default(),
                awaiting: Mutex::default(),
                amgen_pending: Mutex::default(),
                rate_guard: Mutex::default(),
                next_id: AtomicU64::new(1),
                jobs: Mutex::default(),
                bot_username: Some("freetoolsbot".into()),
                bot_id: Some(1234567890),
                tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
                channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
                social: std::sync::Mutex::new(social::SocialStore::in_memory()),
                social_drafts: Mutex::default(),
                member_sessions: Mutex::default(),
                failed_dl: Mutex::default(),
                started_at: Instant::now(),
                error_reports: Mutex::default(),
                voicefx_pending: Mutex::default(),
                hd_pending: Mutex::default(),
                maintenance: Mutex::new(maintenance::Maintenance::off()),
                maintenance_path: std::env::temp_dir().join("omniget_maint_test.json"),
                config,
            }
        };

        let out_owner = format_status_with_api(&make_state(owner_key), 42, Lang::Id).await;
        assert!(out_owner.contains("Unlimited (Owner Key)"), "{out_owner}");
        assert!(out_owner.contains("17 req"), "{out_owner}");
        assert!(
            out_owner.contains("Anggota API (all): ✅ Aktif"),
            "{out_owner}"
        );
        assert!(!out_owner.contains(owner_key), "{out_owner}");

        let out_total_owner = format_status_with_api(&make_state(total_key), 42, Lang::Id).await;
        assert!(
            out_total_owner.contains("Kuota total (jatah tetap): 120/500 (sisa 380)"),
            "{out_total_owner}"
        );
        assert!(out_total_owner.contains("promo-pack"), "{out_total_owner}");
        assert!(!out_total_owner.contains(total_key), "{out_total_owner}");

        let out_total_user = format_status_with_api(&make_state(total_key), 999, Lang::Id).await;
        assert!(
            !out_total_user.contains("120/500"),
            "Non-owner tidak boleh melihat kuota key bot: {out_total_user}"
        );
        assert!(!out_total_user.contains("promo-pack"), "{out_total_user}");
        assert!(!out_total_user.contains("Status Key"), "{out_total_user}");
        assert!(!out_total_user.contains(total_key), "{out_total_user}");
        assert!(
            out_total_user.contains("Job hari ini: 0/30"),
            "{out_total_user}"
        );

        srv.abort();
    }

    #[tokio::test]
    #[ignore = "live local E2E against running tiiezhu-api binary"]
    async fn live_local_api_v20_e2e() {
        let base_url = std::env::var("LIVE_LOCAL_API_URL")
            .expect("Set LIVE_LOCAL_API_URL to run live_local_api_v20_e2e");
        let api_key = std::env::var("LIVE_LOCAL_API_KEY")
            .expect("Set LIVE_LOCAL_API_KEY to run live_local_api_v20_e2e");

        let ytdlp_bin = std::env::var("YTDLP_BIN").unwrap_or_else(|_| "yt-dlp".into());
        let ffmpeg_bin = std::env::var("FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into());

        let tiiezhu = TiiezhuApiClient::new(
            Some(base_url.clone()),
            Some(api_key.clone()),
            None,
            ytdlp_bin.clone(),
            ffmpeg_bin.clone(),
        )
        .unwrap();
        let config = Config {
            bot_token: "12345:dummy_token_abcdefghijklmnopqrst".into(),
            expected_bot_username: None,
            allowed_user_ids: std::collections::HashSet::from([42]),
            public_mode: false,
            omniget_bin: "omniget".into(),
            ytdlp_bin,
            ffmpeg_bin,
            upscaler_bin: "upscaler".into(),
            upscaler_model_dir: PathBuf::from("."),
            download_dir: PathBuf::from("./downloads"),
            max_concurrent_jobs: 2,
            max_daily_jobs_per_user: 30,
            max_file_mb: 50,
            job_timeout_secs: 600,
            tiiezhu_api_url: Some(base_url),
            tiiezhu_api_key: Some(api_key.clone()),
            discord_bot_token: None,
            poof_api_key: None,
            scraperapi_to_key: None,
            saucenao_api_key: None,
            urlscan_api_key: None,
            google_safe_browsing_api_key: None,
            social_data_path: PathBuf::from("./data/social.json"),
            owner_username: None,
            database_url: None,
            db_read_primary: false,
            uc_drive_cookie: None,
        };
        let state = AppState {
            semaphore: Arc::new(Semaphore::new(2)),
            http: tools::build_http_client().unwrap(),
            tiiezhu: tiiezhu.clone(),
            pending: Mutex::default(),
            search_cache: Mutex::default(),
            playlist_cache: Mutex::default(),
            preset_search_cache: Mutex::default(),
            preset_catalog_cache: Mutex::default(),
            terabox_stream_cache: Mutex::default(),
            awaiting: Mutex::default(),
            amgen_pending: Mutex::default(),
            rate_guard: Mutex::default(),
            next_id: AtomicU64::new(1),
            jobs: Mutex::default(),
            bot_username: Some("freetoolsbot".into()),
            bot_id: Some(1234567890),
            social: std::sync::Mutex::new(social::SocialStore::in_memory()),
            tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
            channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
            social_drafts: Mutex::default(),
            member_sessions: Mutex::default(),
            failed_dl: Mutex::default(),
            started_at: Instant::now(),
            error_reports: Mutex::default(),
            voicefx_pending: Mutex::default(),
            hd_pending: Mutex::default(),
            maintenance: Mutex::new(maintenance::Maintenance::off()),
            maintenance_path: std::env::temp_dir().join("omniget_maint_test.json"),
            config,
        };

        // 1. /status live check (owner + non-owner)
        let status_out = format_status_with_api(&state, 42, Lang::Id).await;
        println!("=== /status (owner) ===\n{status_out}\n===============");
        assert!(status_out.contains("v78"), "{status_out}");
        assert!(status_out.contains("tiiezhu-api v1."), "{status_out}");
        assert!(
            status_out.contains("TIIEZHU_API_KEY: ✅ Terpasang"),
            "{status_out}"
        );
        assert!(status_out.contains("Scope key: all"), "{status_out}");
        assert!(
            !status_out.contains(&api_key),
            "Raw key must never appear in /status"
        );
        let status_user = format_status_with_api(&state, 999, Lang::Id).await;
        println!("=== /status (non-owner) ===\n{status_user}\n===============");
        assert!(status_user.contains("v78"), "{status_user}");
        assert!(status_user.contains("tiiezhu-api v1."), "{status_user}");
        assert!(status_user.contains("Job hari ini:"), "{status_user}");
        assert!(!status_user.contains("Scope key"), "{status_user}");
        assert!(!status_user.contains("TIIEZHU_API_KEY"), "{status_user}");
        assert!(!status_user.contains(&api_key), "{status_user}");

        let cancel = CancellationToken::new();

        // 2. Deterministic offline/local API endpoints (must succeed or return exact expected error)
        let pub_info = tiiezhu.public_info(&cancel).await.unwrap();
        println!(
            "LIVE /v1/public-info => OK (v{}, bot={:?}, member_daily={:?})",
            pub_info.version, pub_info.bot_username, pub_info.member_daily_limit
        );
        assert!(pub_info.version.starts_with("1."), "{}", pub_info.version);

        let reg_start_resp: serde_json::Value = reqwest::Client::new()
            .post(format!(
                "{}/v1/members/register/start",
                state
                    .config
                    .tiiezhu_api_url
                    .as_deref()
                    .unwrap()
                    .trim_end_matches('/')
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let reg_code = reg_start_resp["code"].as_str().unwrap();
        let reg_confirm = tiiezhu
            .confirm_member_register(
                reg_code,
                987654321,
                Some("testmember"),
                Some("Test"),
                &cancel,
            )
            .await
            .unwrap();
        println!(
            "LIVE /v1/members/register/confirm => OK (member_id={}, login_url_has_member={})",
            reg_confirm.member.id,
            reg_confirm.login_url.contains("/member?login=")
        );
        assert!(reg_confirm.login_url.contains("/member?login="));

        // /v1/bypass with loopback URL -> MUST be rejected deterministically offline (SSRF)
        let bp_ssrf_err = tiiezhu
            .bypass_link("http://127.0.0.1/admin", &cancel)
            .await
            .unwrap_err();
        println!("LIVE /v1/bypass (ssrf loopback) => EXPECTED REJECT: {bp_ssrf_err}");

        // /v1/bypass with Linkvertise -> 422 captcha_detected (direct DNS) or DNS fail-closed (VM proxy)
        let bp_cap_err = tiiezhu
            .bypass_link("https://linkvertise.com/12345/demo", &cancel)
            .await
            .unwrap_err();
        let bp_cap_low = bp_cap_err.to_string().to_ascii_lowercase();
        println!("LIVE /v1/bypass (linkvertise) => EXPECTED REJECT: {bp_cap_err}");
        assert!(
            bp_cap_low.contains("captcha")
                || bp_cap_low.contains("turnstile")
                || bp_cap_low.contains("dns"),
            "{bp_cap_err}"
        );

        // /v1/apple-music with invalid album-only URL -> clean validation 400
        let am_bad = tiiezhu
            .resolve_apple_music(
                "https://music.apple.com/us/album/only-album/1440857781",
                false,
                &cancel,
            )
            .await;
        println!(
            "LIVE /v1/apple-music (album-only validation) => EXPECTED 400: {}",
            am_bad.unwrap_err()
        );

        let qr = tiiezhu
            .generate_qr("https://tiiezhu.my.id", &cancel)
            .await
            .unwrap();
        println!(
            "LIVE /v1/qr => OK ({}x{}, source={})",
            qr.width, qr.height, qr.source
        );
        assert_eq!(qr.source, "tiiezhu_local_qr");

        let tb_res = tiiezhu
            .fetch_terabox_info("https://1024terabox.com/s/1AbCdEfGhIjK", &cancel)
            .await;
        let tb_err = tb_res.unwrap_err().to_string();
        println!("LIVE /v1/terabox (no cookie) => EXPECTED 503: {tb_err}");
        assert!(
            tb_err.to_ascii_lowercase().contains("cookie")
                || tb_err.to_ascii_lowercase().contains("terabox"),
            "{tb_err}"
        );

        let tg_phone_res = tiiezhu
            .stalk_social(SocialPlatform::Telegram, "+6281234567890", &cancel)
            .await;
        let tg_phone_err = tg_phone_res.unwrap_err().to_string();
        println!("LIVE /v1/stalk/telegram/phone (no MTProto) => EXPECTED 503: {tg_phone_err}");
        assert!(
            tg_phone_err.to_ascii_lowercase().contains("mtproto")
                || tg_phone_err.to_ascii_lowercase().contains("telegram"),
            "{tg_phone_err}"
        );

        let tg_id_res = tiiezhu
            .stalk_social(SocialPlatform::Telegram, "777000", &cancel)
            .await;
        let tg_id_err = tg_id_res.unwrap_err().to_string();
        println!("LIVE /v1/stalk/telegram/id (no MTProto) => EXPECTED 503: {tg_id_err}");
        assert!(
            tg_id_err.to_ascii_lowercase().contains("mtproto")
                || tg_id_err.to_ascii_lowercase().contains("telegram"),
            "{tg_id_err}"
        );

        // 3. Public network endpoints — log exact live outcome (success vs network-blocked)
        macro_rules! probe {
            ($name:expr, $expr:expr) => {
                match $expr {
                    Ok(v) => println!("LIVE {} => OK: {}", $name, v),
                    Err(e) => println!("LIVE {} => ERR: {}", $name, crate::errsafe::safe_err(&e)),
                }
            };
        }

        probe!(
            "/v1/facebook",
            tiiezhu
                .resolve_facebook(
                    "https://www.facebook.com/watch/?v=10153231379946729",
                    &cancel
                )
                .await
                .map(|r| format!("title={}, source={}", r.title, r.source))
        );
        probe!(
            "/v1/twitter",
            tiiezhu
                .resolve_twitter("https://x.com/SpaceX/status/1845442658397049011", &cancel)
                .await
                .map(|r| format!(
                    "author=@{}, videos={}, source={}",
                    r.author_username,
                    r.videos.len(),
                    r.source
                ))
        );
        probe!(
            "/v1/soundcloud",
            tiiezhu
                .resolve_soundcloud("https://soundcloud.com/forss/flickermood", &cancel)
                .await
                .map(|r| format!("title={}, source={}", r.title, r.source))
        );
        probe!(
            "/v1/gdrive",
            tiiezhu
                .resolve_gdrive(
                    "https://drive.google.com/file/d/0B6wwyazyzml-OGQ3VUo0Z2thdmc/view",
                    &cancel
                )
                .await
                .map(|r| format!("file={}, source={}", r.filename, r.source))
        );
        probe!(
            "/v1/stalk/youtube",
            tiiezhu
                .stalk_social(SocialPlatform::YouTube, "@GoogleDevelopers", &cancel)
                .await
                .map(|p| format!("name={}, videos={}", p.display_name, p.media_items.len()))
        );
        probe!(
            "/v1/stalk/spotify",
            tiiezhu
                .stalk_social(SocialPlatform::Spotify, "0OdUWJ0sBjDrqHygGUXeCF", &cancel)
                .await
                .map(|p| format!("name={}, tracks={}", p.display_name, p.media_items.len()))
        );
        probe!(
            "/v1/stalk/telegram (username)",
            tiiezhu
                .stalk_social(SocialPlatform::Telegram, "telegram", &cancel)
                .await
                .map(|p| format!("name={}", p.display_name))
        );
        probe!(
            "/v1/stalk/twitter",
            tiiezhu
                .stalk_social(SocialPlatform::Twitter, "github", &cancel)
                .await
                .map(|p| format!("name={}", p.display_name))
        );
        probe!(
            "/v1/stalk/github",
            tiiezhu
                .stalk_social(SocialPlatform::GitHub, "torvalds", &cancel)
                .await
                .map(|p| format!("name={}", p.display_name))
        );
        probe!(
            "/v1/stalk/game (roblox)",
            tiiezhu
                .stalk_game(GamePlatform::Roblox, "Roblox", &cancel)
                .await
                .map(|p| format!("name={}", p.display_name))
        );
        probe!(
            "/v1/lyrics",
            tiiezhu
                .search_lyrics("Alan Walker Faded", &cancel)
                .await
                .map(|r| format!("items={}, source={}", r.items.len(), r.source))
        );
        probe!(
            "/v1/sfx",
            tiiezhu
                .search_sfx("vine boom", &cancel)
                .await
                .map(|r| format!("items={}, source={}", r.items.len(), r.source))
        );
        probe!(
            "/v1/screenshot",
            tiiezhu
                .resolve_screenshot("https://example.com", tiiezhu::SsDevice::Desktop, &cancel)
                .await
                .map(|r| format!("source={}, {}x{}", r.source, r.width, r.height))
        );
        probe!(
            "/v1/sticker",
            tiiezhu
                .resolve_sticker_pack("https://sticker.ly/s/UGB2EM", &cancel)
                .await
                .map(|r| format!(
                    "pack={}, stickers={}, source={}",
                    r.name,
                    r.stickers.len(),
                    r.source
                ))
        );
        probe!(
            "/v1/pinterest/search",
            tiiezhu
                .search_pinterest("minimalist desk setup", &cancel)
                .await
                .map(|r| format!("items={}", r.len()))
        );
        probe!(
            "/v1/spotify/playlist",
            tiiezhu
                .fetch_playlist(
                    "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
                    &cancel
                )
                .await
                .map(|r| format!("title={}, tracks={}", r.title, r.tracks.len()))
        );
        probe!(
            "/v1/apple-music",
            tiiezhu
                .resolve_apple_music(
                    "https://music.apple.com/us/album/in-between-dreams/1440857781?i=1440857786",
                    false,
                    &cancel
                )
                .await
                .map(|r| format!(
                    "title={}, artist={}, source={:?}",
                    r.title, r.artist, r.source
                ))
        );
        probe!(
            "/v1/ampreset/search",
            tiiezhu
                .search_ampresets("jedag jedug", Some(5), &cancel)
                .await
                .map(|r| format!("total={}, matches={}", r.total_catalog, r.matches_count))
        );
        probe!(
            "/v1/bypass (bit.ly)",
            tiiezhu
                .bypass_link("https://bit.ly/3example", &cancel)
                .await
                .map(|r| format!("dest={}, method={}", r.destination_url, r.method))
        );
    }

    #[tokio::test]
    async fn test_v20_status_privacy_owner_vs_non_owner() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let secret_key = "tz_test_v20privacysecret0123456789ab";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("GET /health") {
                        r#"{"status":"ok","service":"tiiezhu-api","version":"1.14.0","time_wib":"2026-12-02T01:00:00+07:00"}"#
                    } else {
                        r#"{"key":{"name":"owner-secret-key","masked_key":"tz_test_v20p...","scopes":["download","media","stalk","music","all"],"revoked":false,"kind":"owner","quota_mode":"daily"},"quota":{"date_wib":"2026-12-02","daily_limit":50,"requests_today":17,"remaining_today":33,"quota_mode":"daily","reset_at_wib":"2026-12-03T00:00:00+07:00","burst_limit_per_minute":60,"burst_used_last_minute":2},"total_requests":999}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{addr}");
        let tiiezhu = TiiezhuApiClient::new(
            Some(base.clone()),
            Some(secret_key.to_string()),
            None,
            "yt-dlp".into(),
            "ffmpeg".into(),
        )
        .unwrap();
        let config = Config {
            bot_token: "12345:dummy_token_abcdefghijklmnopqrst".into(),
            expected_bot_username: None,
            allowed_user_ids: std::collections::HashSet::from([42]),
            public_mode: true,
            omniget_bin: "omniget".into(),
            ytdlp_bin: "yt-dlp".into(),
            ffmpeg_bin: "ffmpeg".into(),
            upscaler_bin: "upscaler".into(),
            upscaler_model_dir: PathBuf::from("."),
            download_dir: PathBuf::from("./downloads"),
            max_concurrent_jobs: 2,
            max_daily_jobs_per_user: 30,
            max_file_mb: 50,
            job_timeout_secs: 600,
            tiiezhu_api_url: Some(base.clone()),
            tiiezhu_api_key: Some(secret_key.to_string()),
            discord_bot_token: None,
            poof_api_key: Some("poof_live_hidden_secret_987654".into()),
            scraperapi_to_key: None,
            saucenao_api_key: None,
            urlscan_api_key: None,
            google_safe_browsing_api_key: None,
            social_data_path: PathBuf::from("./data/social.json"),
            owner_username: None,
            database_url: None,
            db_read_primary: false,
            uc_drive_cookie: None,
        };
        let state = AppState {
            semaphore: Arc::new(Semaphore::new(2)),
            http: tools::build_http_client().unwrap(),
            tiiezhu,
            pending: Mutex::default(),
            search_cache: Mutex::default(),
            playlist_cache: Mutex::default(),
            preset_search_cache: Mutex::default(),
            preset_catalog_cache: Mutex::default(),
            terabox_stream_cache: Mutex::default(),
            awaiting: Mutex::default(),
            amgen_pending: Mutex::default(),
            rate_guard: Mutex::default(),
            next_id: AtomicU64::new(1),
            jobs: Mutex::default(),
            bot_username: Some("freetoolsbot".into()),
            bot_id: Some(1234567890),
            tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
            channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
            social: std::sync::Mutex::new(social::SocialStore::in_memory()),
            social_drafts: Mutex::default(),
            member_sessions: Mutex::default(),
            failed_dl: Mutex::default(),
            started_at: Instant::now(),
            error_reports: Mutex::default(),
            voicefx_pending: Mutex::default(),
            hd_pending: Mutex::default(),
            maintenance: Mutex::new(maintenance::Maintenance::off()),
            maintenance_path: std::env::temp_dir().join("omniget_maint_test.json"),
            config,
        };

        // Catat 3 job harian untuk non-owner (uid 999)
        {
            let day = current_wib_day();
            let mut g = crate::lock_or_recover(&state.rate_guard);
            g.record_daily_job(999, day);
            g.record_daily_job(999, day);
            g.record_daily_job(999, day);
        }

        // 1. Owner (uid 42) melihat tampilan LENGKAP
        let owner_out = format_status_with_api(&state, 42, Lang::Id).await;
        assert!(owner_out.contains("v78"), "{owner_out}");
        assert!(
            owner_out.contains("TIIEZHU_API_URL: ✅ Terisi"),
            "{owner_out}"
        );
        assert!(
            owner_out.contains("TIIEZHU_API_KEY: ✅ Terpasang"),
            "{owner_out}"
        );
        assert!(owner_out.contains("POOF_API_KEY: ✅ Terisi"), "{owner_out}");
        assert!(owner_out.contains("owner-secret-key"), "{owner_out}");
        assert!(owner_out.contains("tz_test_v20p..."), "{owner_out}");
        assert!(owner_out.contains("Scope key:"), "{owner_out}");
        assert!(owner_out.contains("Unlimited (Owner Key)"), "{owner_out}");
        assert!(owner_out.contains("Burst/menit:"), "{owner_out}");
        assert!(!owner_out.contains(secret_key), "{owner_out}");
        assert!(
            !owner_out.contains("poof_live_hidden_secret_987654"),
            "{owner_out}"
        );

        // 2. Non-owner (uid 999) HANYA melihat pemakaian diri sendiri + info publik
        let user_out = format_status_with_api(&state, 999, Lang::Id).await;
        assert!(user_out.contains("v78"), "{user_out}");
        assert!(user_out.contains("v1.14.0"), "{user_out}");
        assert!(
            user_out.contains("3/30"),
            "Harus menampilkan pemakaian harian user sendiri: {user_out}"
        );
        assert!(
            user_out.contains("sisa 27"),
            "Harus menampilkan sisa kuota user sendiri: {user_out}"
        );
        assert!(user_out.contains("50 MB"), "{user_out}");
        // v29: status non-owner menampilkan kuota hadiah + status Guest/Member,
        // dan TIDAK lagi menampilkan daftar "Ketersediaan Fitur".
        assert!(user_out.contains("Kuota pemberian teman: 0"), "{user_out}");
        assert!(user_out.contains("Kuota pemberian hadiah: 0"), "{user_out}");
        assert!(user_out.contains("Status pengguna: Guest"), "{user_out}");
        assert!(!user_out.contains("Ketersediaan Fitur"), "{user_out}");

        for forbidden in [
            "owner-secret-key",
            "tz_test_v20p",
            "tz_test_",
            "tz_live_",
            secret_key,
            "poof_live_hidden_secret_987654",
            "TIIEZHU_API_URL",
            "TIIEZHU_API_KEY",
            "POOF_API_KEY",
            "SAUCENAO_API_KEY",
            "Scope key",
            "Unlimited (Owner Key)",
            "Burst/menit",
            "Total request",
            "999",
            "17 req",
            "Status Key",
            "127.0.0.1",
            "/v1/usage/me",
            "(download)",
            "(stalk)",
            "(all)",
        ] {
            assert!(
                !user_out.contains(forbidden),
                "Non-owner /status TIDAK BOLEH membocorkan '{forbidden}':\n{user_out}"
            );
        }

        srv.abort();
    }

    #[test]
    fn test_v29_quota_waterfall_uses_gift_then_refunds() {
        // Air terjun kuota v29: jatah harian dulu; bila habis, 1 saldo hadiah
        // (bucket terkecil) dipakai sebagai ganti; bila job batal sebelum
        // mulai, hadiah dikembalikan; tanpa hadiah → DailyQuota.
        let config = Config {
            bot_token: "x".into(),
            expected_bot_username: None,
            allowed_user_ids: std::collections::HashSet::from([42]),
            public_mode: true,
            omniget_bin: "omniget".into(),
            ytdlp_bin: "yt-dlp".into(),
            ffmpeg_bin: "ffmpeg".into(),
            upscaler_bin: "upscaler".into(),
            upscaler_model_dir: PathBuf::from("."),
            download_dir: PathBuf::from("./downloads"),
            max_concurrent_jobs: 2,
            max_daily_jobs_per_user: 1,
            max_file_mb: 50,
            job_timeout_secs: 600,
            tiiezhu_api_url: None,
            tiiezhu_api_key: None,
            discord_bot_token: None,
            poof_api_key: None,
            scraperapi_to_key: None,
            saucenao_api_key: None,
            urlscan_api_key: None,
            google_safe_browsing_api_key: None,
            social_data_path: PathBuf::from("./data/social.json"),
            owner_username: None,
            database_url: None,
            db_read_primary: false,
            uc_drive_cookie: None,
        };
        let state = AppState {
            semaphore: Arc::new(Semaphore::new(2)),
            http: tools::build_http_client().unwrap(),
            tiiezhu: TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into())
                .unwrap(),
            pending: Mutex::default(),
            search_cache: Mutex::default(),
            playlist_cache: Mutex::default(),
            preset_search_cache: Mutex::default(),
            preset_catalog_cache: Mutex::default(),
            terabox_stream_cache: Mutex::default(),
            awaiting: Mutex::default(),
            amgen_pending: Mutex::default(),
            rate_guard: Mutex::default(),
            next_id: AtomicU64::new(1),
            jobs: Mutex::default(),
            bot_username: Some("freetoolsbot".into()),
            bot_id: Some(1234567890),
            tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
            channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
            social: std::sync::Mutex::new(social::SocialStore::in_memory()),
            social_drafts: Mutex::default(),
            member_sessions: Mutex::default(),
            failed_dl: Mutex::default(),
            started_at: Instant::now(),
            error_reports: Mutex::default(),
            voicefx_pending: Mutex::default(),
            hd_pending: Mutex::default(),
            maintenance: Mutex::new(maintenance::Maintenance::off()),
            maintenance_path: std::env::temp_dir().join("omniget_maint_test.json"),
            config,
        };

        let uid = 777u64;
        let now = social::now_unix();
        // 2 hadiah owner + jatah harian (limit 1) sudah habis.
        assert_eq!(
            state
                .social
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .grant_from_owner(uid, 2, now, Lang::Id),
            Ok(2)
        );
        {
            let day = current_wib_day();
            let mut g = crate::lock_or_recover(&state.rate_guard);
            g.record_daily_job(uid, day);
        }
        let balances = || crate::lock_or_recover(&state.social).gift_balances(uid);

        // Job 1: jatah harian habis → pakai 1 hadiah, sukses.
        let (id1, _) = state.try_add_job(uid, "tes1".into()).expect("job 1");
        assert_eq!(balances(), (0, 1));

        // Job 2: masih ada job aktif → batal, hadiah yang sempat dipakai kembali.
        assert!(matches!(
            state.try_add_job(uid, "tes2".into()),
            Err(JobGuardBlock::ActiveJobLimit)
        ));
        assert_eq!(balances(), (0, 1));

        // Job 3: setelah job 1 selesai, hadiah terakhir dipakai.
        // (Cooldown 10 detik antar job — tunggu lewat sebelum mencoba lagi.)
        state.remove_job(uid, id1);
        std::thread::sleep(std::time::Duration::from_secs(11));
        let (id3, _) = state.try_add_job(uid, "tes3".into()).expect("job 3");
        assert_eq!(balances(), (0, 0));

        // Job 4: tanpa hadiah → DailyQuota.
        state.remove_job(uid, id3);
        assert!(matches!(
            state.try_add_job(uid, "tes4".into()),
            Err(JobGuardBlock::DailyQuota { limit: 1 })
        ));
    }

    #[test]
    fn test_v20_callback_robustness_and_no_dead_buttons() {
        use teloxide::types::InlineKeyboardButtonKind;

        assert_eq!(
            classify_edit_error("Api(MessageNotModified)"),
            EditErrorAction::IgnoreNotModified
        );
        assert_eq!(
            classify_edit_error("Bad Request: message is not modified: specified new message content and reply markup are exactly the same"),
            EditErrorAction::IgnoreNotModified
        );
        assert_eq!(
            classify_edit_error("Bad Request: there is no text in the message to edit"),
            EditErrorAction::SendFreshMessage
        );
        assert_eq!(
            classify_edit_error("Bad Request: message can't be edited"),
            EditErrorAction::SendFreshMessage
        );
        assert_eq!(
            classify_edit_error("Bad Request: message to edit not found"),
            EditErrorAction::SendFreshMessage
        );
        assert!(
            unknown_callback_notice(Lang::Id).contains("/menu"),
            "Fallback callback tak dikenal harus mengarahkan ke /menu"
        );
        assert!(
            unknown_callback_notice(Lang::En).contains("/menu"),
            "Fallback callback EN harus mengarahkan ke /menu"
        );

        let mut all_kbs: Vec<InlineKeyboardMarkup> = (1..=MENU_PAGE_COUNT)
            .map(|p| menu_page_kb(p, Lang::Id, false))
            .collect();
        all_kbs.extend([
            back_kb(Lang::Id),
            open_menu_kb(Lang::Id),
            start_verify_kb(Lang::Id),
            social_ui::social_status_kb(Lang::Id, false),
            social_ui::social_status_kb(Lang::Id, true),
            tool_handlers::stalk_game_picker_kb(Lang::Id),
            tool_handlers::stalk_social_picker_kb(Lang::Id),
            tool_handlers::canvas_picker_kb(Lang::Id),
            tool_handlers::findpreset_prompt_kb(Lang::Id),
            tool_handlers::page_back_kb(3, Lang::Id),
            language_kb(Lang::Id),
            // v51: semua halaman grup (termasuk hal. 2 Foto) + picker
            // Telegram Checker dari grup (back_home=true) harus punya
            // handler — tombol mati di grup sama buruknya dengan di menu.
            menu_group_kb("download", 1, Lang::Id, false),
            menu_group_kb("musik", 1, Lang::Id, false),
            menu_group_kb("foto", 1, Lang::Id, false),
            menu_group_kb("foto", 2, Lang::Id, false),
            menu_group_kb("game", 1, Lang::Id, false),
            menu_group_kb("kontrol", 1, Lang::Id, false),
            tool_handlers::telegram_checker_picker_kb(Lang::Id, true),
            tool_handlers::telegram_checker_picker_kb(Lang::Id, false),
        ]);
        for kb in &all_kbs {
            for row in &kb.inline_keyboard {
                for btn in row {
                    if let InlineKeyboardButtonKind::CallbackData(cb) = &btn.kind {
                        assert!(
                            is_handled_callback(cb),
                            "Tombol '{}' dengan callback '{}' tidak punya handler!",
                            btn.text,
                            cb
                        );
                    }
                }
            }
        }
        assert!(is_handled_callback("menu:stalk"));
        assert!(is_handled_callback("ssoc:tiktok"));
        assert!(is_handled_callback("ssoc:ig"));
        assert!(!is_handled_callback("menu:wink"));
        assert!(is_handled_callback("menu:igstory"));
        assert!(is_handled_callback("menu:cekid"));
        assert!(!is_handled_callback("sg:pubg"));
        assert!(!is_handled_callback("unknown:stale_button"));
    }

    #[test]
    fn test_v22_removed_commands_completely_gone() {
        use teloxide::types::InlineKeyboardButtonKind;

        assert_eq!(BOT_VERSION, "v78");
        assert!(GamePlatform::parse("pubg").is_err());
        assert!(GamePlatform::parse("pubgm").is_err());
        assert!(GamePlatform::parse("ff").is_ok());
        assert!(GamePlatform::parse("ml").is_ok());
        assert!(GamePlatform::parse("roblox").is_ok());

        let mut all_texts = vec![
            start_text(Lang::Id, 50, false, Some(30), Some("freetoolsbot")),
            start_text(Lang::Id, 50, true, Some(30), Some("freetoolsbot")),
            start_text(Lang::En, 50, true, Some(30), Some("freetoolsbot")),
            help_text(Lang::Id, 50, false, Some(30), None),
            help_text(Lang::Id, 50, true, Some(30), None),
            help_text(Lang::En, 50, true, Some(30), None),
        ];
        for p in 1..=MENU_PAGE_COUNT {
            all_texts.push(menu_page_text(p, Lang::Id, 50, false, Some("freetoolsbot")));
            all_texts.push(menu_page_text(p, Lang::Id, 50, true, Some("freetoolsbot")));
            all_texts.push(menu_page_text(p, Lang::En, 50, false, Some("freetoolsbot")));
        }
        for txt in &all_texts {
            let lower = txt.to_ascii_lowercase();
            // /igstory kembali di v22 (scraperapi.to), jadi tidak lagi ada di daftar yang dihapus.
            for removed in ["/wink", "/pubg", "wink ai", "pubg", "/jpg2xml", "jpg2xml"] {
                assert!(
                    !lower.contains(removed),
                    "Teks user-facing v20 masih menyebut fitur yang dihapus '{removed}':\n{txt}"
                );
            }
        }

        let mut all_kbs: Vec<InlineKeyboardMarkup> = (1..=MENU_PAGE_COUNT)
            .map(|p| menu_page_kb(p, Lang::Id, false))
            .collect();
        all_kbs.push(tool_handlers::stalk_game_picker_kb(Lang::Id));
        for kb in &all_kbs {
            for row in &kb.inline_keyboard {
                for btn in row {
                    let ltext = btn.text.to_ascii_lowercase();
                    assert!(
                        !ltext.contains("wink"),
                        "Tombol wink masih ada: {}",
                        btn.text
                    );
                    // /igstory kembali di v22, tombol "IG Story" kini memang ada.
                    assert!(
                        !ltext.contains("pubg"),
                        "Tombol pubg masih ada: {}",
                        btn.text
                    );
                    if let InlineKeyboardButtonKind::CallbackData(cb) = &btn.kind {
                        assert_ne!(cb, "menu:wink");
                        // menu:igstory kini callback yang sah (v22).
                        assert_ne!(cb, "sg:pubg");
                    }
                }
            }
        }
    }

    #[test]
    fn test_v23_callback_router_covers_every_button_and_igstory() {
        use teloxide::types::InlineKeyboardButtonKind;

        // Bukti perbaikan bug live v22: tombol 📸 IG Story (menu:igstory) harus ter-route ke SetMode(IgStory),
        // bukan jatuh ke None / unknown_callback_notice().
        assert_eq!(
            route_callback("menu:igstory"),
            Some(CallbackRoute::SetMode(AwaitMode::IgStory))
        );
        assert_eq!(
            route_callback("ssoc:ig"),
            Some(CallbackRoute::SetMode(AwaitMode::StalkSocial(
                SocialPlatform::Instagram
            )))
        );
        assert_eq!(
            route_callback("ssoc:instagram"),
            Some(CallbackRoute::SetMode(AwaitMode::StalkSocial(
                SocialPlatform::Instagram
            )))
        );

        // Semua tombol di stalk_social_picker_kb() harus valid & ter-route.
        let mut ssoc_callbacks = Vec::new();
        for row in &tool_handlers::stalk_social_picker_kb(Lang::Id).inline_keyboard {
            for btn in row {
                if let InlineKeyboardButtonKind::CallbackData(cb) = &btn.kind {
                    ssoc_callbacks.push(cb.clone());
                    let route = route_callback(cb);
                    assert!(
                        route.is_some(),
                        "Tombol stalk_social_picker_kb '{}' ({cb}) jatuh ke unknown_callback_notice!",
                        btn.text
                    );
                }
            }
        }
        assert!(ssoc_callbacks.iter().any(|c| c == "menu:igstory"));
        assert!(ssoc_callbacks.iter().any(|c| c == "ssoc:ig"));

        // Audit seluruh keyboard statis bot (menu utama + semua grup + semua
        // picker + navigasi).
        let mut all_kbs: Vec<(&str, InlineKeyboardMarkup)> =
            vec![("menu:p1", menu_page_kb(1, Lang::Id, false))];
        all_kbs.extend([
            ("back_kb", back_kb(Lang::Id)),
            ("open_menu_kb", open_menu_kb(Lang::Id)),
            ("start_verify_kb", start_verify_kb(Lang::Id)),
            ("status_kb", social_ui::social_status_kb(Lang::Id, false)),
            (
                "status_kb_admin",
                social_ui::social_status_kb(Lang::Id, true),
            ),
            (
                "stalk_game_picker_kb",
                tool_handlers::stalk_game_picker_kb(Lang::Id),
            ),
            (
                "stalk_social_picker_kb",
                tool_handlers::stalk_social_picker_kb(Lang::Id),
            ),
            (
                "telegram_checker_picker_kb",
                tool_handlers::telegram_checker_picker_kb(Lang::Id, false),
            ),
            (
                "telegram_checker_picker_kb_group",
                tool_handlers::telegram_checker_picker_kb(Lang::Id, true),
            ),
            (
                "menu_group_download",
                menu_group_kb("download", 1, Lang::Id, false),
            ),
            (
                "menu_group_musik",
                menu_group_kb("musik", 1, Lang::Id, false),
            ),
            (
                "menu_group_foto_p1",
                menu_group_kb("foto", 1, Lang::Id, false),
            ),
            (
                "menu_group_foto_p2",
                menu_group_kb("foto", 2, Lang::Id, false),
            ),
            ("menu_group_game", menu_group_kb("game", 1, Lang::Id, false)),
            (
                "menu_group_kontrol",
                menu_group_kb("kontrol", 1, Lang::Id, false),
            ),
            (
                "canvas_picker_kb",
                tool_handlers::canvas_picker_kb(Lang::Id),
            ),
            (
                "findpreset_prompt_kb",
                tool_handlers::findpreset_prompt_kb(Lang::Id),
            ),
            ("v10_back_kb", tool_handlers::page_back_kb(3, Lang::Id)),
            ("language_kb", language_kb(Lang::Id)),
        ]);

        for (kb_name, kb) in &all_kbs {
            for row in &kb.inline_keyboard {
                for btn in row {
                    if let InlineKeyboardButtonKind::CallbackData(cb) = &btn.kind {
                        let route = route_callback(cb).unwrap_or_else(|| {
                            panic!(
                                "Keyboard {kb_name}: tombol '{}' ({cb}) tidak punya route di on_callback!",
                                btn.text
                            )
                        });
                        assert!(
                            !matches!(route, CallbackRoute::LegacyExpired),
                            "Keyboard {kb_name}: tombol '{}' ({cb}) tidak boleh masuk LegacyExpired",
                            btn.text
                        );
                        if let CallbackRoute::SetMode(mode) = route {
                            assert!(
                                !prompt_text(Lang::Id, mode.clone()).trim().is_empty(),
                                "Mode {mode:?} untuk {cb} harus punya prompt_text"
                            );
                        }
                    }
                }
            }
        }

        // Prefix dinamis & legacy.
        assert_eq!(
            route_callback("cancel:42"),
            Some(CallbackRoute::Cancel("42"))
        );
        assert_eq!(
            route_callback("dl:720:abcd1234"),
            Some(CallbackRoute::Download("720:abcd1234"))
        );
        assert_eq!(
            route_callback("mf:abcd1234"),
            Some(CallbackRoute::MediaFire("abcd1234"))
        );
        assert_eq!(
            route_callback("cc_audio:abcd1234"),
            Some(CallbackRoute::CapCutAudio("abcd1234"))
        );
        assert_eq!(
            route_callback("cari:a:c1:0"),
            Some(CallbackRoute::Cari("a:c1:0"))
        );
        assert_eq!(
            route_callback("pl:pg:c1:1"),
            Some(CallbackRoute::Playlist("pg:c1:1"))
        );
        assert_eq!(route_callback("sfx:p1"), Some(CallbackRoute::Sfx("p1")));
        assert_eq!(
            route_callback("ss:mobile:p1"),
            Some(CallbackRoute::Screenshot("mobile:p1"))
        );
        assert_eq!(
            route_callback("avhd:p1"),
            Some(CallbackRoute::AvatarHd("p1"))
        );
        assert_eq!(
            route_callback("stvid:p1"),
            Some(CallbackRoute::StalkVideo("p1"))
        );
        assert_eq!(route_callback("fp:pop"), Some(CallbackRoute::FindPresetPop));
        assert_eq!(
            route_callback("fp:sel:c1:0"),
            Some(CallbackRoute::FindPreset("sel:c1:0"))
        );
        assert_eq!(
            route_callback("sttb:c1:0"),
            Some(CallbackRoute::TeraboxStream("c1:0"))
        );
        // v37 no. 153/154: rute detail MLBB & Roblox.
        assert_eq!(
            route_callback("ml:skins:12345678:2001"),
            Some(CallbackRoute::MlSkins("12345678:2001"))
        );
        // v39: callback skin membawa sumber lookup dasar (short-circuit).
        assert_eq!(
            route_callback("ml:skins:12345678:2001:zapi"),
            Some(CallbackRoute::MlSkins("12345678:2001:zapi"))
        );
        assert_eq!(
            route_callback("ml:skins:12345678:2001:mlbb-stalker"),
            Some(CallbackRoute::MlSkins("12345678:2001:mlbb-stalker"))
        );
        assert_eq!(
            route_callback("rbx:detail:builderman"),
            Some(CallbackRoute::RobloxDetail("builderman"))
        );
        // v41: rute temp mail + aksi menu botinfo/tempmail.
        assert_eq!(
            route_callback("menu:botinfo"),
            Some(CallbackRoute::MenuAction("botinfo"))
        );
        assert_eq!(
            route_callback("menu:tempmail"),
            Some(CallbackRoute::MenuAction("tempmail"))
        );
        assert_eq!(route_callback("tm:n"), Some(CallbackRoute::TempMail("n")));
        assert_eq!(
            route_callback("tm:n:temp.tiiezhu.my.id"),
            Some(CallbackRoute::TempMail("n:temp.tiiezhu.my.id"))
        );
        assert_eq!(
            route_callback("tm:n:tiiezhu.web.id"),
            Some(CallbackRoute::TempMail("n:tiiezhu.web.id"))
        );
        assert!(route_callback("tm:n:tiiezhu.web.id").unwrap().is_private());
        assert!(route_callback("tm:n:tiiezhu.web.id").unwrap().starts_job());
        assert_eq!(route_callback("tm:r"), Some(CallbackRoute::TempMail("r")));
        assert_eq!(route_callback("tm:l"), Some(CallbackRoute::TempMail("l")));
        assert_eq!(
            route_callback("tm:i:ab12cd34"),
            Some(CallbackRoute::TempMail("i:ab12cd34"))
        );
        assert_eq!(
            route_callback("tm:d:ab12cd34"),
            Some(CallbackRoute::TempMail("d:ab12cd34"))
        );
        assert_eq!(
            route_callback("tm:dc:ab12cd34"),
            Some(CallbackRoute::TempMail("dc:ab12cd34"))
        );
        assert!(route_callback("tm:i:ab12cd34").unwrap().starts_job());
        assert!(!route_callback("menu:botinfo").unwrap().starts_job());
        // v43: rute /rate tombol bintang.
        assert_eq!(route_callback("rate:1"), Some(CallbackRoute::Rate("1")));
        assert_eq!(route_callback("rate:5"), Some(CallbackRoute::Rate("5")));
        assert_eq!(
            route_callback("rate:skip"),
            Some(CallbackRoute::Rate("skip"))
        );
        assert!(!route_callback("rate:5").unwrap().starts_job());
        assert!(route_callback("ml:skins:12345678:2001")
            .unwrap()
            .starts_job());
        assert!(route_callback("rbx:detail:builderman")
            .unwrap()
            .starts_job());
        assert_eq!(
            route_callback("stk:pg:1"),
            Some(CallbackRoute::LegacyExpired)
        );
        assert_eq!(route_callback("lyr:1"), Some(CallbackRoute::LegacyExpired));

        // v30: rute bahasa.
        assert_eq!(
            route_callback("menu:language"),
            Some(CallbackRoute::LanguageMenu)
        );
        assert_eq!(
            route_callback("lang:id"),
            Some(CallbackRoute::Language("id", false))
        );
        assert_eq!(
            route_callback("lang:en"),
            Some(CallbackRoute::Language("en", false))
        );
        // v31: rute bahasa pertama kali (dari /start).
        assert_eq!(
            route_callback("lang:id:start"),
            Some(CallbackRoute::Language("id", true))
        );
        assert_eq!(
            route_callback("lang:en:start"),
            Some(CallbackRoute::Language("en", true))
        );
        // v31: rute panel Anggota.
        assert_eq!(
            route_callback("menu:member"),
            Some(CallbackRoute::MemberPanel)
        );
        // v32: rute retry + onboarding.
        assert_eq!(
            route_callback("retry:0000001a"),
            Some(CallbackRoute::Retry("0000001a"))
        );
        assert_eq!(
            route_callback("onb:1"),
            Some(CallbackRoute::Onboarding("1"))
        );
        assert_eq!(
            route_callback("onb:2"),
            Some(CallbackRoute::Onboarding("2"))
        );
        assert_eq!(
            route_callback("onb:skip"),
            Some(CallbackRoute::Onboarding("skip"))
        );
        assert_eq!(
            route_callback("onb:done"),
            Some(CallbackRoute::Onboarding("done"))
        );
        assert_eq!(route_callback("onb:"), Some(CallbackRoute::Onboarding("")));
        assert_eq!(
            route_callback("member:send"),
            Some(CallbackRoute::Member("send"))
        );
        assert_eq!(
            route_callback("member:key:view:123e4567-e89b-12d3-a456-426614174000"),
            Some(CallbackRoute::Member(
                "key:view:123e4567-e89b-12d3-a456-426614174000"
            ))
        );
        assert_eq!(
            route_callback("member:req:approve:123e4567-e89b-12d3-a456-426614174000"),
            Some(CallbackRoute::Member(
                "req:approve:123e4567-e89b-12d3-a456-426614174000"
            ))
        );
        assert_eq!(
            route_callback("menu:jpg2xml"),
            None,
            "menu:jpg2xml harus ditolak"
        );

        // Callback tidak valid / fitur dihapus wajib jatuh ke None (unknown_callback_notice).
        for bad in [
            "menu:wink",
            "sg:pubg",
            "ssoc:fb",
            "cnv:invalid",
            "unknown:stale",
        ] {
            assert_eq!(route_callback(bad), None, "{bad} harus ditolak");
        }
    }

    #[test]
    fn test_v26_help_covers_all_live_commands_and_matches_botfather_doc() {
        use std::collections::BTreeSet;

        assert_eq!(BOT_VERSION, "v78");

        // Perintah kanonis diambil dari CANONICAL_COMMANDS (satu sumber
        // kebenaran — dipakai /botinfo juga). v50 = 89 perintah.
        assert_eq!(CANONICAL_COMMANDS.len(), 91);
        let canonical_live: BTreeSet<String> =
            CANONICAL_COMMANDS.iter().map(|s| s.to_string()).collect();

        // Ekstrak semua token perintah `/nama` dari help_text (mengabaikan slash di dalam kata/URL).
        let help = help_text(Lang::Id, 50, true, Some(30), None);
        // EN help memuat perintah yang sama persis.
        let help_en = help_text(Lang::En, 50, true, Some(30), None);
        let mut help_en_cmds: BTreeSet<String> = BTreeSet::new();
        for tok in help_en.split_whitespace() {
            let trimmed =
                tok.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '.' | ':' | ';'));
            if let Some(rest) = trimmed.strip_prefix('/') {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                    .collect();
                if !name.is_empty() && name.len() == rest.len() {
                    help_en_cmds.insert(name);
                }
            }
        }
        let mut help_cmds: BTreeSet<String> = BTreeSet::new();
        for tok in help.split_whitespace() {
            let trimmed =
                tok.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '.' | ':' | ';'));
            if let Some(rest) = trimmed.strip_prefix('/') {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                    .collect();
                if !name.is_empty() && name.len() == rest.len() {
                    help_cmds.insert(name);
                }
            }
        }
        assert_eq!(
            help_cmds, canonical_live,
            "Daftar perintah di help_text harus sama persis dengan perintah hidup kanonis"
        );
        assert_eq!(
            help_en_cmds, canonical_live,
            "Daftar perintah di help_text EN harus sama persis dengan perintah hidup kanonis"
        );

        // Pastikan perintah mati tidak muncul di help_text.
        for dead in [
            "/wink", "/pubg", "/llm", "/verify", "/ayat", "/doa", "/quran", "/jpg2xml",
        ] {
            assert!(
                !help.to_ascii_lowercase().contains(dead),
                "help_text tidak boleh memuat perintah mati {dead}"
            );
        }

        // Parse docs/BOTFATHER.md dan pastikan daftar /setcommands sama persis dengan help_text.
        let bf_path = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/BOTFATHER.md");
        let bf_doc = std::fs::read_to_string(bf_path).expect("docs/BOTFATHER.md wajib ada di repo");
        assert!(bf_doc.contains("/setname"));
        assert!(bf_doc.contains("Free Tools"));
        assert!(bf_doc.contains("/setdescription"));
        assert!(bf_doc.contains("/setabouttext"));
        assert!(bf_doc.contains("/setuserpic"));
        assert!(bf_doc.contains("/setcommands"));

        // Ambil blok kode di bawah heading `/setcommands` serta cek batas panjang /setdescription & /setabouttext.
        let extract_block = |heading: &str| -> String {
            let after = bf_doc.split(heading).nth(1).unwrap_or_else(|| {
                panic!("Heading '{heading}' tidak ditemukan di docs/BOTFATHER.md")
            });
            let raw = after.split("```").nth(1).unwrap_or_else(|| {
                panic!("Blok kode '{heading}' tidak ditemukan di docs/BOTFATHER.md")
            });
            raw.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && *l != "text")
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(extract_block("## 1. `/setname`"), "Free Tools");
        let desc_text = extract_block("## 2. `/setdescription`");
        assert!(
            !desc_text.is_empty() && desc_text.chars().count() <= 260,
            "/setdescription harus ~250 char, saat ini {}: {desc_text}",
            desc_text.chars().count()
        );
        let about_text = extract_block("## 3. `/setabouttext`");
        assert!(
            !about_text.is_empty()
                && !about_text.contains('\n')
                && about_text.chars().count() <= 120,
            "/setabouttext harus 1 baris ≤120 char, saat ini {}: {about_text}",
            about_text.chars().count()
        );

        let code_block = extract_block("## 5. `/setcommands`");
        let mut bf_cmds: BTreeSet<String> = BTreeSet::new();
        for line in code_block.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (cmd, desc) = line.split_once(" - ").unwrap_or_else(|| {
                panic!("Baris BotFather tidak sesuai format 'cmd - desc': {line}")
            });
            assert!(
                cmd.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
                "Nama perintah BotFather tidak valid: {cmd}"
            );
            assert!(!desc.trim().is_empty(), "Deskripsi kosong untuk {cmd}");
            assert!(
                desc.chars().count() <= 256,
                "Deskripsi BotFather >256 char untuk {cmd}"
            );
            assert!(
                bf_cmds.insert(cmd.to_string()),
                "Perintah duplikat di docs/BOTFATHER.md: {cmd}"
            );
        }
        assert_eq!(
            bf_cmds, help_cmds,
            "Daftar perintah di docs/BOTFATHER.md wajib sama persis dengan help_text"
        );
        for alias in ["applemusic", "x", "fb", "sc", "drive", "amfind"] {
            assert!(
                !bf_cmds.contains(alias),
                "Alias '{alias}' tidak boleh masuk /setcommands BotFather"
            );
        }
    }

    // --- v34: gate member+owner AM Generator + pending email --------------

    #[test]
    fn am_gate_allows_owner_and_member_denies_guest() {
        let state = v32_test_state(false, 30, &[123456789]);
        // Owner (allowlist) lolos.
        assert!(tool_handlers::am_allowed(&state, 123456789));
        // Member via flag lokal (pendaftaran bot) lolos.
        state
            .social
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_member(456, social::now_unix());
        assert!(tool_handlers::am_allowed(&state, 456));
        // Member via sesi tzmbr_ aktif di cache lolos; sesi kedaluwarsa tidak.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        state
            .member_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                789,
                member::CachedSession {
                    token: "tzmbr_test".into(),
                    expires_unix: now + 3600,
                },
            );
        assert!(tool_handlers::am_allowed(&state, 789));
        state
            .member_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                790,
                member::CachedSession {
                    token: "tzmbr_expired".into(),
                    expires_unix: now.saturating_sub(10),
                },
            );
        assert!(!tool_handlers::am_allowed(&state, 790));
        // Guest (bukan owner, bukan member) ditolak.
        assert!(!tool_handlers::am_allowed(&state, 999));
        // Mode publik: owner tetap lolos, guest tetap ditolak.
        let state_pub = v32_test_state(true, 30, &[123456789]);
        assert!(tool_handlers::am_allowed(&state_pub, 123456789));
        assert!(!tool_handlers::am_allowed(&state_pub, 999));
    }

    /// v34: gate guest TIDAK memicu panggilan API apa pun — dibuktikan
    /// dengan mock server HTTP lokal yang menghitung koneksi masuk.
    /// (Handler memanggil gate ini SEBELUM `tokio::spawn` pemanggilan
    /// API, jadi guest tidak pernah sampai ke client.)
    #[tokio::test]
    async fn am_gate_guest_makes_no_api_call_to_tiiezhu_api() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"status":true,"result":"ok"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let state = AppState {
            semaphore: Arc::new(Semaphore::new(2)),
            http: tools::build_http_client().unwrap(),
            tiiezhu: TiiezhuApiClient::new(
                Some(format!("http://{addr}")),
                Some("x".into()),
                None,
                "yt-dlp".into(),
                "ffmpeg".into(),
            )
            .unwrap(),
            pending: Mutex::default(),
            search_cache: Mutex::default(),
            playlist_cache: Mutex::default(),
            preset_search_cache: Mutex::default(),
            preset_catalog_cache: Mutex::default(),
            terabox_stream_cache: Mutex::default(),
            awaiting: Mutex::default(),
            amgen_pending: Mutex::default(),
            rate_guard: Mutex::default(),
            next_id: AtomicU64::new(1),
            jobs: Mutex::default(),
            bot_username: Some("freetoolsbot".into()),
            bot_id: Some(1234567890),
            tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
            channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
            social: std::sync::Mutex::new(social::SocialStore::in_memory()),
            social_drafts: Mutex::default(),
            member_sessions: Mutex::default(),
            failed_dl: Mutex::default(),
            started_at: Instant::now(),
            error_reports: Mutex::default(),
            voicefx_pending: Mutex::default(),
            hd_pending: Mutex::default(),
            maintenance: Mutex::new(maintenance::Maintenance::off()),
            maintenance_path: std::env::temp_dir().join("omniget_maint_test.json"),
            config: v32_test_config(false, 30, &[123456789]),
        };

        // Guest: gate menolak — dan TIDAK ADA satu pun panggilan ke API.
        assert!(!tool_handlers::am_allowed(&state, 999));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        // Bukti mock benar-benar menghitung: satu panggilan client → 1.
        let cancel = CancellationToken::new();
        let _ = state.tiiezhu.am_send("a@b.co", 999, false, &cancel).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        srv.abort();
    }

    #[test]
    fn amgen_pending_peek_does_not_consume_and_overwrite_replaces() {
        let state = v32_test_state(false, 30, &[123456789]);
        assert_eq!(state.peek_amgen_pending(42), None);
        state.set_amgen_pending(42, "satu@email.com".into());
        // Peek saja — tidak consume: dua kali baca tetap ada.
        assert_eq!(
            state.peek_amgen_pending(42).as_deref(),
            Some("satu@email.com")
        );
        assert_eq!(
            state.peek_amgen_pending(42).as_deref(),
            Some("satu@email.com")
        );
        // /amgen baru menimpa entri lama; user lain tidak terpengaruh.
        state.set_amgen_pending(42, "dua@email.com".into());
        assert_eq!(
            state.peek_amgen_pending(42).as_deref(),
            Some("dua@email.com")
        );
        assert_eq!(state.peek_amgen_pending(43), None);
    }

    /// v35: tombol AM Generator ada di halaman menu 2 (ID+EN, di bawah
    /// baris AM Preset), callback-nya route ke `AwaitMode::AmGen`, prompt
    /// meminta email + menyebut syarat member/owner, dan back-keyboard
    /// mode ini mengarah ke halaman 2. Alur email/link-nya memakai
    /// `start_amgen`/`start_amverif` yang sama seperti perintah /amgen
    /// (gate `am_allowed` sudah dibuktikan v34: guest tanpa panggilan API).
    #[test]
    fn test_amgen_menu_button_v35() {
        use teloxide::types::InlineKeyboardButtonKind;

        fn has_button(kb: &InlineKeyboardMarkup, text: &str, cb: &str) -> bool {
            kb.inline_keyboard.iter().flatten().any(|b| {
                b.text == text && b.kind == InlineKeyboardButtonKind::CallbackData(cb.into())
            })
        }

        for lang in [Lang::Id, Lang::En] {
            // v51: AM Generator ada di grup Foto & Desain hal. 1 (urut abjad:
            // "AM Generator" < "AM Preset", jadi keduanya sebaris — aturan
            // v35 "tepat di bawah baris AM Preset" digantikan pengurutan abjad).
            let foto = menu_group_kb("foto", 1, lang, false);
            assert!(
                has_button(&foto, "✨ AM Generator", "menu:amgen"),
                "Grup Foto ({lang:?}) harus memuat tombol ✨ AM Generator (menu:amgen)"
            );
            assert!(
                has_button(&foto, "🎞️ AM Preset", "menu:ampreset"),
                "Grup Foto ({lang:?}) harus memuat tombol AM Preset"
            );
            let foto_p2 = menu_group_kb("foto", 2, lang, false);
            assert!(
                !foto_p2.inline_keyboard.iter().flatten().any(|b| matches!(
                    &b.kind,
                    InlineKeyboardButtonKind::CallbackData(cb) if cb == "menu:amgen"
                )),
                "Grup Foto hal. 2 ({lang:?}) tidak boleh memuat tombol menu:amgen"
            );
            for g in ["download", "musik", "game", "kontrol"] {
                let kb = menu_group_kb(g, 1, lang, false);
                assert!(
                    !kb.inline_keyboard.iter().flatten().any(|b| matches!(
                        &b.kind,
                        InlineKeyboardButtonKind::CallbackData(cb) if cb == "menu:amgen"
                    )),
                    "Grup {g} ({lang:?}) tidak boleh memuat tombol menu:amgen"
                );
            }
            let main = menu_page_kb(1, lang, false);
            assert!(
                !main.inline_keyboard.iter().flatten().any(|b| matches!(
                    &b.kind,
                    InlineKeyboardButtonKind::CallbackData(cb) if cb == "menu:amgen"
                )),
                "Halaman utama ({lang:?}) tidak boleh memuat tombol fitur langsung"
            );
        }

        assert_eq!(menu_callback_mode("menu:amgen"), Some(AwaitMode::AmGen));
        assert_eq!(
            route_callback("menu:amgen"),
            Some(CallbackRoute::SetMode(AwaitMode::AmGen))
        );
        assert_eq!(menu_group_for_mode(AwaitMode::AmGen), "foto");

        let prompt = prompt_text(Lang::Id, AwaitMode::AmGen);
        assert!(
            prompt.to_ascii_lowercase().contains("email"),
            "Prompt AM Generator harus meminta email: {prompt}"
        );
        assert!(
            prompt.contains("member"),
            "Prompt AM Generator harus menyebut syarat member: {prompt}"
        );
        let prompt_en = prompt_text(Lang::En, AwaitMode::AmGen);
        assert!(
            prompt_en.to_ascii_lowercase().contains("email"),
            "Prompt AM Generator EN harus meminta email: {prompt_en}"
        );
        assert!(
            !prompt.to_ascii_lowercase().contains("nexa")
                && !prompt_en.to_ascii_lowercase().contains("nexa"),
            "Prompt AM Generator tidak boleh menyebut Nexa"
        );
    }

    /// v35: tidak ada lagi teks "6 halaman" / "1–6" / "/6" di teks yang
    /// dikirim ke pengguna, dan tidak ada tombol menu:p4–p6 di keyboard.
    #[test]
    fn test_no_six_page_texts_v35() {
        let user = Some("FreeToolsBot");
        let mut texts = vec![
            start_text(Lang::Id, 50, false, None, user),
            start_text(Lang::Id, 50, true, Some(30), user),
            start_text(Lang::En, 50, true, Some(30), user),
            help_text(Lang::Id, 50, false, None, None),
            help_text(Lang::Id, 50, true, Some(30), None),
            help_text(Lang::En, 50, true, Some(30), None),
            identity::verify_text(user, Lang::Id),
            identity::verify_text(user, Lang::En),
            prompt_text(Lang::Id, AwaitMode::AmGen).to_string(),
            prompt_text(Lang::En, AwaitMode::AmGen).to_string(),
        ];
        for p in 1..=MENU_PAGE_COUNT {
            texts.push(menu_page_text(p, Lang::Id, 50, false, user));
            texts.push(menu_page_text(p, Lang::Id, 50, true, user));
            texts.push(menu_page_text(p, Lang::En, 50, false, user));
            texts.push(menu_page_text(p, Lang::En, 50, true, user));
        }
        for text in &texts {
            for forbidden in ["6 halaman", "6-page", "6 pages", "/6", "1–6"] {
                assert!(
                    !text.contains(forbidden),
                    "Teks user-facing masih menyebut '{forbidden}': {text}"
                );
            }
        }
        assert!(
            start_text(Lang::Id, 50, true, Some(30), user).contains("6 grup"),
            "/start harus menyebut 6 grup"
        );
        assert!(
            help_text(Lang::Id, 50, false, None, None).contains("6 grup"),
            "/help harus menyebut 6 grup"
        );
        assert!(
            help_text(Lang::En, 50, false, None, None).contains("6-group"),
            "/help EN harus menyebut 6-group"
        );
        for p in 1..=MENU_PAGE_COUNT {
            for lang in [Lang::Id, Lang::En] {
                let kb = menu_page_kb(p, lang, false);
                for row in &kb.inline_keyboard {
                    for btn in row {
                        if let teloxide::types::InlineKeyboardButtonKind::CallbackData(cb) =
                            &btn.kind
                        {
                            assert!(
                                !matches!(cb.as_str(), "menu:p4" | "menu:p5" | "menu:p6"),
                                "Keyboard halaman {p} masih memuat tombol lama {cb}"
                            );
                        }
                    }
                }
            }
        }
    }

    // --- v32: helper + test fitur baru ------------------------------------

    fn v32_test_config(public_mode: bool, daily_limit: u32, admins: &[u64]) -> Config {
        Config {
            bot_token: "test-token".into(),
            expected_bot_username: Some("freetoolsbot".into()),
            allowed_user_ids: admins.iter().copied().collect(),
            public_mode,
            omniget_bin: "omniget".into(),
            ytdlp_bin: "yt-dlp".into(),
            ffmpeg_bin: "ffmpeg".into(),
            upscaler_bin: "upscaler".into(),
            upscaler_model_dir: PathBuf::from("."),
            download_dir: PathBuf::from("./downloads"),
            max_concurrent_jobs: 2,
            max_daily_jobs_per_user: daily_limit,
            max_file_mb: 50,
            job_timeout_secs: 600,
            tiiezhu_api_url: None,
            tiiezhu_api_key: None,
            discord_bot_token: None,
            poof_api_key: None,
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

    fn v32_test_state(public_mode: bool, daily_limit: u32, admins: &[u64]) -> AppState {
        AppState {
            semaphore: Arc::new(Semaphore::new(2)),
            http: tools::build_http_client().unwrap(),
            tiiezhu: TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into())
                .unwrap(),
            pending: Mutex::default(),
            search_cache: Mutex::default(),
            playlist_cache: Mutex::default(),
            preset_search_cache: Mutex::default(),
            preset_catalog_cache: Mutex::default(),
            terabox_stream_cache: Mutex::default(),
            awaiting: Mutex::default(),
            amgen_pending: Mutex::default(),
            rate_guard: Mutex::default(),
            next_id: AtomicU64::new(1),
            jobs: Mutex::default(),
            bot_username: Some("freetoolsbot".into()),
            bot_id: Some(1234567890),
            tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
            channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
            social: std::sync::Mutex::new(social::SocialStore::in_memory()),
            social_drafts: Mutex::default(),
            member_sessions: Mutex::default(),
            failed_dl: Mutex::default(),
            started_at: Instant::now(),
            error_reports: Mutex::default(),
            voicefx_pending: Mutex::default(),
            hd_pending: Mutex::default(),
            maintenance: Mutex::new(maintenance::Maintenance::off()),
            maintenance_path: std::env::temp_dir().join("omniget_maint_test.json"),
            config: v32_test_config(public_mode, daily_limit, admins),
        }
    }

    #[test]
    fn v32_retry_store_put_take_once_expired_and_same_params() {
        let state = v32_test_state(false, 30, &[42]);
        let req = DlReq {
            quality: Some(720),
            audio_only: false,
        };
        let id = state.put_failed_job(
            FailedJob::Dl {
                url: "https://x/v".into(),
                req,
            },
            42,
        );
        assert_eq!(id.len(), 16, "id retry harus pendek (16 hex): {id}");
        // Callback "retry:{id}" tetap di bawah batas 64 byte Telegram.
        assert!(format!("retry:{id}").len() <= 64);
        // Pemilik lain tidak boleh mengambil job ini (v36).
        assert!(state.take_failed_job(&id, 99).is_none());
        let back = state.take_failed_job(&id, 42).expect("tugas tersimpan");
        match back {
            FailedJob::Dl { url, req: r } => {
                assert_eq!(url, "https://x/v");
                assert_eq!(r.quality, Some(720));
                assert!(!r.audio_only);
            }
            _ => panic!("jenis tugas salah"),
        }
        // Diambil sekali saja — kedua kali sudah hilang.
        assert!(state.take_failed_job(&id, 42).is_none());
        // Id tidak dikenal → None (handler menjawab pesan ramah retry.expired).
        assert!(state.take_failed_job("deadbeef", 42).is_none());
        assert!(t(Lang::Id, "retry.expired").contains("kirim ulang"));
        // Entri kedaluwarsa (lebih tua dari TTL) ikut dibersihkan.
        {
            let mut map = crate::lock_or_recover(&state.failed_dl);
            map.insert(
                "old00001".into(),
                (
                    FailedJob::Info {
                        url: "https://old".into(),
                    },
                    42,
                    Instant::now() - FAILED_DL_TTL - Duration::from_secs(1),
                ),
            );
        }
        assert!(state.take_failed_job("old00001", 42).is_none());
        // Info job tersimpan dengan parameter yang sama.
        let id2 = state.put_failed_job(
            FailedJob::Info {
                url: "https://y".into(),
            },
            42,
        );
        assert_ne!(id, id2);
        assert!(matches!(
            state.take_failed_job(&id2, 42),
            Some(FailedJob::Info { url }) if url == "https://y"
        ));
    }

    #[test]
    fn v32_retry_uses_same_daily_quota_gate_as_fresh_job() {
        // Mode publik, limit harian 1, tanpa hadiah: tugas pertama lolos,
        // tugas kedua (retry = tugas baru) ditolak DailyQuota.
        let state = v32_test_state(true, 1, &[42]);
        let (_job_id, _cancel) = state
            .try_add_job(99, "Download".into())
            .expect("tugas pertama lolos");
        assert!(matches!(
            state.try_add_job(99, "Download".into()),
            Err(JobGuardBlock::DailyQuota { limit: 1 })
        ));
    }

    #[test]
    fn v32_onboarding_shown_once_to_new_users_only() {
        // Keputusan murni: hanya dari pemilih bahasa pertama + belum onboarded.
        assert!(show_onboarding_after_first_lang(true, false));
        assert!(!show_onboarding_after_first_lang(true, true));
        assert!(!show_onboarding_after_first_lang(false, false));
        // Kunci onboarding ada di kedua bahasa dan berbeda isinya.
        for key in [
            "onb.step1",
            "onb.step2",
            "onb.step3",
            "onb.try",
            "onb.next",
            "onb.skip",
        ] {
            let id = t(Lang::Id, key);
            let en = t(Lang::En, key);
            assert!(
                !id.is_empty() && id != "[teks belum tersedia]",
                "ID kosong: {key}"
            );
            assert!(
                !en.is_empty() && en != "[teks belum tersedia]",
                "EN kosong: {key}"
            );
            assert_ne!(id, en, "EN sama dengan ID: {key}");
        }
        // Tombol retry + maintenance juga dua bahasa.
        assert_ne!(t(Lang::Id, "retry.button"), t(Lang::En, "retry.button"));
        assert_ne!(t(Lang::Id, "maint.notice"), t(Lang::En, "maint.notice"));
    }

    #[test]
    fn v32_maintenance_gate_blocks_users_not_owner() {
        let state = v32_test_state(false, 30, &[42]);
        // Maintenance mati → tidak ada yang diblokir.
        assert!(maintenance_notice(&state, 99, Lang::Id).is_none());
        assert!(maintenance_notice(&state, 42, Lang::Id).is_none());
        state.set_maintenance(true, "Bot lagi diperbaiki.".into());
        // Pengguna biasa diblokir, pesannya berisi pesan owner.
        let notice = maintenance_notice(&state, 99, Lang::Id).expect("non-owner diblokir");
        assert!(notice.contains("Bot lagi diperbaiki."), "{notice}");
        assert!(notice.contains("maintenance"), "{notice}");
        // Owner tetap lolos.
        assert!(maintenance_notice(&state, 42, Lang::Id).is_none());
        // Dimatikan lagi → semua lolos.
        state.set_maintenance(false, String::new());
        assert!(maintenance_notice(&state, 99, Lang::Id).is_none());
    }

    #[test]
    fn v32_callback_starts_job_only_for_job_routes() {
        assert!(CallbackRoute::Download("144:abc").starts_job());
        assert!(CallbackRoute::Retry("0000001a").starts_job());
        assert!(CallbackRoute::MediaFire("abc").starts_job());
        assert!(CallbackRoute::Screenshot("x").starts_job());
        assert!(!CallbackRoute::MenuPage(1).starts_job());
        assert!(!CallbackRoute::Language("id", true).starts_job());
        assert!(!CallbackRoute::LanguageMenu.starts_job());
        assert!(!CallbackRoute::Cancel("1").starts_job());
        assert!(!CallbackRoute::Onboarding("skip").starts_job());
        assert!(!CallbackRoute::MenuStatus.starts_job());
        assert!(!CallbackRoute::VerifyRun.starts_job());
    }

    #[test]
    fn test_v26_telegram_prompt_keeps_consent_and_rate_limit_guard() {
        let p = prompt_text(Lang::Id, AwaitMode::StalkSocial(SocialPlatform::Telegram))
            .to_ascii_lowercase();
        let p_en = prompt_text(Lang::En, AwaitMode::StalkSocial(SocialPlatform::Telegram))
            .to_ascii_lowercase();
        assert!(
            p_en.contains("permission") || p_en.contains("owner"),
            "Prompt Telegram EN harus menegaskan izin pemilik: {p_en}"
        );
        assert!(
            p_en.contains("3 sec") || p_en.contains("3s"),
            "Prompt Telegram EN harus menyebut batas 1 req/3 dtk: {p_en}"
        );
        assert!(
            p_en.contains("bulk") || p_en.contains("one target"),
            "Prompt Telegram EN harus melarang bulk: {p_en}"
        );
        assert!(
            p.contains("izin"),
            "Prompt Telegram harus menegaskan izin pemilik: {p}"
        );
        assert!(
            p.contains("3 dtk") || p.contains("3 detik"),
            "Prompt Telegram harus menyebut batas 1 req/3 dtk: {p}"
        );
        assert!(
            p.contains("bulk") || p.contains("satu target"),
            "Prompt Telegram harus melarang bulk: {p}"
        );
    }

    #[tokio::test]
    async fn test_v27_no_vendor_names_in_public_user_facing_texts() {
        let forbidden_public = [
            "scraperapi.to",
            "scraperapi",
            "scraperapi_to_key",
            "storiesig",
            "utilityhub",
            "utility-seven-chi",
            "tikwm",
            "poof.bg",
            "poof",
            "poof_api_key",
            "bgninja",
            "bgninja.com",
            "tiiezhu api",
            "tiiezhu.my.id",
            "tiiezhu_api_url",
            "tiiezhu_api_key",
            "remove.bg",
            "clooud.my.id",
            "myinstants",
            "lrclib",
            "microlink",
            "thum.io",
            "amfinder.web.id",
            "jerexd",
            "jere",
            "picsart",
            "sniffslop",
            "wearedevs",
        ];

        let check_clean = |label: &str, text: &str, allow_bgninja_attr: bool| {
            let scrubbed = if allow_bgninja_attr {
                text.replace("Background removal by BGNinja", "")
            } else {
                text.to_string()
            };
            let lower = scrubbed.to_ascii_lowercase();
            for bad in forbidden_public {
                assert!(
                    !lower.contains(bad),
                    "[{label}] mengandung nama penyedia/vendor terlarang '{bad}':\n{text}"
                );
            }
        };

        let user = Some("FreeToolsBot");
        check_clean(
            "start_private",
            &start_text(Lang::Id, 50, false, None, user),
            false,
        );
        check_clean(
            "start_public",
            &start_text(Lang::Id, 50, true, Some(30), user),
            false,
        );
        check_clean(
            "start_public_en",
            &start_text(Lang::En, 50, true, Some(30), user),
            false,
        );
        check_clean(
            "help_private",
            &help_text(Lang::Id, 50, false, None, None),
            false,
        );
        check_clean(
            "help_public",
            &help_text(Lang::Id, 50, true, Some(30), None),
            false,
        );
        check_clean(
            "help_public_en",
            &help_text(Lang::En, 50, true, Some(30), None),
            false,
        );
        check_clean("verify_text", &identity::verify_text(user, Lang::Id), false);
        check_clean(
            "verify_text_en",
            &identity::verify_text(user, Lang::En),
            false,
        );
        check_clean(
            "official_footer",
            &identity::official_footer(user, Lang::Id),
            false,
        );
        check_clean(
            "official_footer_en",
            &identity::official_footer(user, Lang::En),
            false,
        );

        for p in 1..=MENU_PAGE_COUNT {
            check_clean(
                &format!("menu_p{p}_priv"),
                &menu_page_text(p, Lang::Id, 50, false, user),
                false,
            );
            check_clean(
                &format!("menu_p{p}_pub"),
                &menu_page_text(p, Lang::Id, 50, true, user),
                false,
            );
            check_clean(
                &format!("menu_p{p}_en"),
                &menu_page_text(p, Lang::En, 50, false, user),
                false,
            );
            for row in &menu_page_kb(p, Lang::Id, false).inline_keyboard {
                for btn in row {
                    check_clean(&format!("menu_p{p}_btn"), &btn.text, false);
                }
            }
        }

        // Semua 36+ varian prompt_text(mode)
        let all_modes = [
            AwaitMode::Download,
            AwaitMode::Info,
            AwaitMode::Audio,
            AwaitMode::Thumbnail,
            AwaitMode::File,
            AwaitMode::Photo,
            AwaitMode::CapCut,
            AwaitMode::MediaFire,
            AwaitMode::Spotify,
            AwaitMode::AppleMusic,
            AwaitMode::Play,
            AwaitMode::Cari,
            AwaitMode::Playlist,
            AwaitMode::RemoveBg,
            AwaitMode::Hd(None),
            AwaitMode::Hd(Some(2)),
            AwaitMode::Hd(Some(4)),
            AwaitMode::Sticker,
            AwaitMode::Lirik,
            AwaitMode::Sfx,
            AwaitMode::Screenshot,
            AwaitMode::Pin,
            AwaitMode::Qr,
            AwaitMode::Bypass,
            AwaitMode::AmPreset,
            AwaitMode::AmGen,
            AwaitMode::FindPreset,
            AwaitMode::StalkGame(GamePlatform::FreeFire),
            AwaitMode::StalkGame(GamePlatform::MobileLegends),
            AwaitMode::StalkGame(GamePlatform::Roblox),
            AwaitMode::StalkSocial(SocialPlatform::Instagram),
            AwaitMode::StalkSocial(SocialPlatform::TikTok),
            AwaitMode::StalkSocial(SocialPlatform::Twitter),
            AwaitMode::StalkSocial(SocialPlatform::GitHub),
            AwaitMode::StalkSocial(SocialPlatform::YouTube),
            AwaitMode::StalkSocial(SocialPlatform::Spotify),
            AwaitMode::StalkSocial(SocialPlatform::Telegram),
            AwaitMode::StalkSocial(SocialPlatform::Discord),
            AwaitMode::IgStory,
            AwaitMode::Canvas(CanvasKind::Brat),
            AwaitMode::Canvas(CanvasKind::BratVid),
            AwaitMode::Canvas(CanvasKind::Iqc),
            AwaitMode::Canvas(CanvasKind::Wmp1),
            AwaitMode::Canvas(CanvasKind::Wmp2),
            AwaitMode::Canvas(CanvasKind::Nokia),
            AwaitMode::Canvas(CanvasKind::FakeFf),
            AwaitMode::Canvas(CanvasKind::FakeFfDuo),
            AwaitMode::Terabox,
            AwaitMode::Facebook,
            AwaitMode::Twitter,
            AwaitMode::SoundCloud,
            AwaitMode::GDrive,
            AwaitMode::Upload,
            AwaitMode::Stream,
        ];
        for mode in all_modes {
            check_clean(
                &format!("prompt_{mode:?}"),
                prompt_text(Lang::Id, mode.clone()),
                false,
            );
            check_clean(
                &format!("prompt_en_{mode:?}"),
                prompt_text(Lang::En, mode),
                false,
            );
        }

        // /daftar & konfirmasi pendaftaran
        let daftar =
            tool_handlers::daftar_guide_text(Lang::Id, None, "https://tiiezhu.my.id/member");
        check_clean("daftar_guide", &daftar, false);

        // RemoveBG notices & captions (pengecualian tunggal: atribusi minimal BGNinja pada caption jalur BGNinja)
        check_clean(
            "removebg_start_key",
            &tool_handlers::format_removebg_start_notice(Lang::Id, 1, true),
            false,
        );
        check_clean(
            "removebg_start_nokey",
            &tool_handlers::format_removebg_start_notice(Lang::Id, 2, false),
            false,
        );
        let poof_out = crate::tiiezhu_v14::RemoveBgOutcome {
            png: vec![0x89, b'P', b'N', b'G'],
            source: crate::tiiezhu_v14::RemoveBgSource::Poof,
            fallback_reason: None,
        };
        let (cap_p, done_p) =
            tool_handlers::format_removebg_success(Lang::Id, 1, &poof_out, "100 KB");
        check_clean("removebg_cap_primary", &cap_p, false);
        check_clean("removebg_done_primary", &done_p, false);

        let bg_out = crate::tiiezhu_v14::RemoveBgOutcome {
            png: vec![0x89, b'P', b'N', b'G'],
            source: crate::tiiezhu_v14::RemoveBgSource::BgNinja,
            fallback_reason: None,
        };
        let (cap_bg, done_bg) =
            tool_handlers::format_removebg_success(Lang::Id, 2, &bg_out, "100 KB");
        assert!(
            cap_bg.contains("Background removal by BGNinja"),
            "Atribusi wajib BGNinja harus tetap ada di caption jalur BGNinja: {cap_bg}"
        );
        check_clean("removebg_cap_bgninja", &cap_bg, true);
        check_clean("removebg_done_bgninja", &done_bg, false);

        let bg_fb = crate::tiiezhu_v14::RemoveBgOutcome {
            png: vec![0x89, b'P', b'N', b'G'],
            source: crate::tiiezhu_v14::RemoveBgSource::BgNinja,
            fallback_reason: Some("layanan utama sedang sibuk".into()),
        };
        let (cap_fb, done_fb) =
            tool_handlers::format_removebg_success(Lang::Id, 3, &bg_fb, "100 KB");
        assert!(cap_fb.contains("Background removal by BGNinja"), "{cap_fb}");
        check_clean("removebg_cap_bgninja_fb", &cap_fb, true);
        check_clean("removebg_done_bgninja_fb", &done_fb, false);

        // /status non-owner & /status owner
        let state = AppState {
            semaphore: Arc::new(Semaphore::new(2)),
            http: tools::build_http_client().unwrap(),
            tiiezhu: TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into())
                .unwrap(),
            pending: Mutex::default(),
            search_cache: Mutex::default(),
            playlist_cache: Mutex::default(),
            preset_search_cache: Mutex::default(),
            preset_catalog_cache: Mutex::default(),
            terabox_stream_cache: Mutex::default(),
            awaiting: Mutex::default(),
            amgen_pending: Mutex::default(),
            rate_guard: Mutex::default(),
            next_id: AtomicU64::new(1),
            jobs: Mutex::default(),
            bot_username: Some("freetoolsbot".into()),
            bot_id: Some(1234567890),
            tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
            channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
            config: Config {
                bot_token: "12345:dummy_token_abcdefghijklmnopqrst".into(),
                expected_bot_username: None,
                allowed_user_ids: std::collections::HashSet::from([42]),
                public_mode: true,
                omniget_bin: "omniget".into(),
                ytdlp_bin: "yt-dlp".into(),
                ffmpeg_bin: "ffmpeg".into(),
                upscaler_bin: "upscaler".into(),
                upscaler_model_dir: PathBuf::from("."),
                download_dir: PathBuf::from("./downloads"),
                max_concurrent_jobs: 2,
                max_daily_jobs_per_user: 30,
                max_file_mb: 50,
                job_timeout_secs: 600,
                tiiezhu_api_url: None,
                tiiezhu_api_key: None,
                discord_bot_token: None,
                poof_api_key: None,
                scraperapi_to_key: None,
                saucenao_api_key: None,
                urlscan_api_key: None,
                google_safe_browsing_api_key: None,
                social_data_path: PathBuf::from("./data/social.json"),
                owner_username: None,
                database_url: None,
                db_read_primary: false,
                uc_drive_cookie: None,
            },
            social: std::sync::Mutex::new(social::SocialStore::in_memory()),
            social_drafts: Mutex::default(),
            member_sessions: Mutex::default(),
            failed_dl: Mutex::default(),
            started_at: Instant::now(),
            error_reports: Mutex::default(),
            voicefx_pending: Mutex::default(),
            hd_pending: Mutex::default(),
            maintenance: Mutex::new(maintenance::Maintenance::off()),
            maintenance_path: std::env::temp_dir().join("omniget_maint_test.json"),
        };

        let status_user = format_status_with_api(&state, 999, Lang::Id).await;
        check_clean("status_non_owner", &status_user, false);

        // /status owner boleh menampilkan label nama env var pengaturan panel, tapi TANPA nama/URL/promosi/kuota vendor.
        let status_owner = format_status_with_api(&state, 42, Lang::Id).await;
        let owner_scrubbed = status_owner
            .replace("TIIEZHU_API_URL", "")
            .replace("TIIEZHU_API_KEY", "")
            .replace("POOF_API_KEY", "")
            .replace("SCRAPERAPI_TO_KEY", "")
            .replace("SAUCENAO_API_KEY", "");
        check_clean("status_owner", &owner_scrubbed, false);
        for promo in [
            "1.000/bln",
            "100/bln",
            "10/hari/ip",
            "daftar gratis",
            "token gratis",
        ] {
            assert!(
                !status_owner.to_ascii_lowercase().contains(promo),
                "/status owner tidak boleh memuat teks promosi/kuota vendor '{promo}':\n{status_owner}"
            );
        }

        // Startup notices (boleh sebut nama env var untuk operator, tanpa URL/promosi/nama vendor)
        for (_, msg) in [
            startup_tiiezhu_notice(true, true),
            startup_tiiezhu_notice(true, false),
            startup_tiiezhu_notice(false, true),
            startup_tiiezhu_notice(false, false),
            startup_poof_notice(true),
            startup_poof_notice(false),
        ] {
            let s = msg
                .replace("TIIEZHU_API_URL", "")
                .replace("TIIEZHU_API_KEY", "")
                .replace("POOF_API_KEY", "");
            check_clean("startup_notice", &s, false);
        }

        // docs/BOTFATHER.md wajib bebas dari nama penyedia
        let bf_doc =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/BOTFATHER.md"))
                .expect("docs/BOTFATHER.md wajib ada");
        check_clean("docs/BOTFATHER.md", &bf_doc, false);
    }

    #[test]
    fn test_v42_group_private_commands() {
        // Perintah privat (Panel Anggota, key, sesi, owner, temp mail,
        // saluran) ditolak di grup; perintah unduh & perkakas publik TIDAK
        // masuk daftar — semua anggota grup boleh memakainya.
        for cmd in [
            "/daftar",
            "/keluar",
            "/amgen",
            "/amverif",
            "/mydata",
            "/deletedata",
            "/redeem",
            "/maintenance",
            "/ratingstats",
            "/tempmail",
            "/saluran",
            "/email",
        ] {
            assert!(
                PRIVATE_ONLY_COMMANDS.contains(&cmd),
                "{cmd} harus privat-only di grup"
            );
        }
        for cmd in [
            "/start",
            "/menu",
            "/help",
            "/dl",
            "/foto",
            "/capcut",
            "/mediafire",
            "/spotify",
            "/play",
            "/cari",
            "/playlist",
            "/lirik",
            "/sfx",
            "/sticker",
            "/ss",
            "/qr",
            "/stalk",
            "/ff",
            "/ml",
            "/roblox",
            "/cancel",
            "/ping",
            "/update",
            "/language",
            "/privacy",
            "/share",
            "/rate",
            "/cekblokir",
            "/ajukan",
            "/minta",
            "/lapor",
            "/info",
            "/tomp3",
            "/lagu",
            "/voicefx",
            "/removebg",
            "/hd",
            "/compress",
            "/potong",
            "/hdvideo",
            "/convert",
            "/upload",
            "/stream",
            "/terabox",
            "/canvas",
            "/brat",
            "/iqc",
            "/bypass",
            "/findpreset",
            "/ampreset",
            "/cekaman",
            "/cekgambar",
            "/topdf",
            "/cleanexif",
            "/botinfo",
            "/reset",
            "/cekaislop",
            "/google",
            "/obflua",
            "/timpateks",
            "/welcome",
            "/audiosticker",
            "/cekid",
            "/tools",
        ] {
            assert!(
                !PRIVATE_ONLY_COMMANDS.contains(&cmd),
                "{cmd} harus tetap bisa dipakai di grup"
            );
        }
        // /saluran terdaftar sebagai perintah kanonis v42; /cekid di v47.
        assert!(CANONICAL_COMMANDS.contains(&"saluran"));
        assert!(CANONICAL_COMMANDS.contains(&"cekid"));
        assert!(CANONICAL_COMMANDS.contains(&"email"));
        assert_eq!(CANONICAL_COMMANDS.len(), 91);
        // Sambutan grup menyebut unduhan untuk semua anggota + batas privat.
        let welcome = t(Lang::Id, "group.welcome");
        assert!(welcome.contains("/dl"));
        assert!(welcome.contains("semua anggota"));
        let welcome_en = t(Lang::En, "group.welcome");
        assert!(welcome_en.contains("/dl"));
        assert!(welcome_en.contains("everyone"));
        // Penolakan privat mengarahkan ke chat pribadi, tanpa bocor info.
        let denied = t(Lang::Id, "group.private_only");
        assert!(denied.contains("chat pribadi"));
        assert!(!denied.contains("Panel Anggota"));
        assert!(!denied.contains("redeem"));
        assert!(!denied.contains("sesi"));
    }

    #[test]
    fn test_v42_private_callback_routes() {
        // Callback privat ditolak di grup; callback perkakas publik jalan.
        assert!(route_callback("menu:member").unwrap().is_private());
        assert!(route_callback("member:send").unwrap().is_private());
        assert!(route_callback("menu:daftar").unwrap().is_private());
        assert!(route_callback("tm:l").unwrap().is_private());
        assert!(route_callback("tm:r").unwrap().is_private());
        assert!(route_callback("tm:i:abc123").unwrap().is_private());
        assert!(route_callback("soc:minta").unwrap().is_private());
        assert!(route_callback("sal:setup").unwrap().is_private());
        assert!(route_callback("sal:toggle").unwrap().is_private());
        assert!(route_callback("sal:del").unwrap().is_private());
        assert!(route_callback("menu:tempmail").unwrap().is_private());
        assert!(route_callback("menu:amgen").unwrap().is_private());
        assert!(route_callback("menu:email").unwrap().is_private());
        assert!(!route_callback("dl:720:abc123").unwrap().is_private());
        assert!(!route_callback("menu:p1").unwrap().is_private());
        assert!(!route_callback("menu:ping").unwrap().is_private());
        assert!(!route_callback("menu:download").unwrap().is_private());
        assert!(!route_callback("retry:abc123").unwrap().is_private());
        assert!(!route_callback("cancel:7").unwrap().is_private());
        assert!(!route_callback("lang:en").unwrap().is_private());
    }

    #[test]
    fn test_v42_private_await_modes() {
        // Mode menunggu privat tidak boleh diselesaikan di grup.
        assert!(is_private_await_mode(&AwaitMode::MemberRedeemCode));
        assert!(is_private_await_mode(&AwaitMode::MemberSendTarget));
        assert!(is_private_await_mode(&AwaitMode::MemberEmailAddress));
        assert!(is_private_await_mode(&AwaitMode::MemberEmailOtp(
            "anggota@example.com".into()
        )));
        assert_eq!(
            menu_group_for_mode(AwaitMode::MemberEmailAddress),
            "kontrol"
        );
        assert_eq!(
            menu_group_for_mode(AwaitMode::MemberEmailOtp("anggota@example.com".into())),
            "kontrol"
        );
        assert!(is_private_await_mode(&AwaitMode::RedeemCode));
        assert!(is_private_await_mode(&AwaitMode::MintaReasonOwner));
        assert!(is_private_await_mode(&AwaitMode::OwnerCodeCustom));
        assert!(is_private_await_mode(&AwaitMode::LaporFeature));
        assert!(is_private_await_mode(&AwaitMode::AmGen));
        assert!(is_private_await_mode(&AwaitMode::AjukanReason));
        assert!(is_private_await_mode(&AwaitMode::TempMailRestore));
        assert!(is_private_await_mode(&AwaitMode::SaluranForward));
        assert_eq!(menu_group_for_mode(AwaitMode::TempMailRestore), "game");
        assert_ne!(
            prompt_text(Lang::Id, AwaitMode::TempMailRestore),
            prompt_text(Lang::En, AwaitMode::TempMailRestore)
        );
        // Mode unduh & perkakas publik tetap jalan di grup.
        assert!(!is_private_await_mode(&AwaitMode::Download));
        assert!(!is_private_await_mode(&AwaitMode::Info));
        assert!(!is_private_await_mode(&AwaitMode::Audio));
        assert!(!is_private_await_mode(&AwaitMode::Photo));
        assert!(!is_private_await_mode(&AwaitMode::CapCut));
        assert!(!is_private_await_mode(&AwaitMode::StalkGame(
            GamePlatform::MobileLegends
        )));
        assert!(!is_private_await_mode(&AwaitMode::CekAman));
    }

    #[test]
    fn test_v42_error_report_throttle_one_per_kind_per_hour() {
        // Audit no. 130: throttle 1 laporan per jenis error per jam.
        let mut map = HashMap::new();
        let t0 = Instant::now();
        assert!(error_report_due(&mut map, "dl:timeout", t0));
        assert!(!error_report_due(
            &mut map,
            "dl:timeout",
            t0 + Duration::from_secs(3599)
        ));
        assert!(error_report_due(
            &mut map,
            "dl:timeout",
            t0 + Duration::from_secs(3600)
        ));
        // Jenis lain / tool lain tidak terpengaruh throttle jenis ini.
        assert!(error_report_due(&mut map, "info:timeout", t0));
        assert!(error_report_due(&mut map, "dl:other", t0));
        assert!(!error_report_due(
            &mut map,
            "info:timeout",
            t0 + Duration::from_secs(10)
        ));
    }

    #[test]
    fn test_v42_owner_report_contains_no_personal_data() {
        // Audit no. 130: isi laporan hanya tool + jenis + waktu WIB.
        for lang in [Lang::Id, Lang::En] {
            let text = tf(
                lang,
                "error.owner_report",
                &["info", "timeout", "2026-12-05 22:00:00"],
            );
            assert!(text.contains("info"));
            assert!(text.contains("timeout"));
            assert!(text.contains("2026-12-05 22:00:00"));
            for leaked in [
                "https://",
                "tz_live_",
                "tzmbr_",
                "TIIEZHU_API_KEY",
                "api.telegram.org/bot",
            ] {
                assert!(
                    !text.contains(leaked),
                    "laporan owner bocor '{leaked}': {text}"
                );
            }
        }
        // error_kind hanya nama varian / status+code API — tanpa URL/pesan.
        let timeout_err = anyhow::Error::new(OmnigetError::Timeout);
        assert_eq!(error_kind(&timeout_err), "timeout");
        assert_eq!(
            error_kind(&anyhow::anyhow!(
                "gagal unduh https://contoh.invalid/x?token=abc"
            )),
            "other"
        );
    }

    #[test]
    fn test_v48_cekid_button_route_prompt_and_group_access() {
        assert_eq!(BOT_VERSION, "v78");
        assert_eq!(CANONICAL_COMMANDS.len(), 91);

        // Callback menu:cekid terdaftar, ditangani, publik (DM & grup), bukan job.
        let route = route_callback("menu:cekid").expect("menu:cekid wajib punya route");
        assert_eq!(route, CallbackRoute::SetMode(AwaitMode::Cekid));
        assert!(is_handled_callback("menu:cekid"));
        assert!(!route.is_private());
        assert!(!route.starts_job());

        // Mode menunggu Cekid publik (DM & grup), kembali ke grup Game & Profil, punya prompt ID+EN.
        assert!(!is_private_await_mode(&AwaitMode::Cekid));
        assert_eq!(menu_group_for_mode(AwaitMode::Cekid), "game");
        for lang in [Lang::Id, Lang::En] {
            let prompt = prompt_text(lang, AwaitMode::Cekid);
            assert_eq!(prompt, t(lang, "cekid.prompt"));
            assert!(prompt.contains("123456789"), "{prompt}");
            assert!(prompt.contains("-1001234567890"), "{prompt}");
        }
    }

    #[test]
    fn test_telegram_checker_public_stub_routes_and_copy() {
        use teloxide::types::InlineKeyboardButtonKind;

        assert_eq!(BOT_VERSION, "v78");
        assert_eq!(CANONICAL_COMMANDS.len(), 91);
        assert!(!CANONICAL_COMMANDS.contains(&"jejak"));
        assert!(!CANONICAL_COMMANDS.contains(&"dompet"));
        assert!(!PRIVATE_ONLY_COMMANDS.contains(&"/jejak"));
        assert!(!PRIVATE_ONLY_COMMANDS.contains(&"/dompet"));

        // Grup "Telegram Checker" tetap ada sebagai stub menuju bot resmi.
        let route = route_callback("menu:checker").expect("menu:checker wajib punya route");
        assert_eq!(route, CallbackRoute::MenuChecker);
        assert!(is_handled_callback("menu:checker"));
        assert!(!route.is_private());
        assert_eq!(
            route_callback("menu:g:checker"),
            Some(CallbackRoute::MenuGroup("checker"))
        );

        // Callback fitur berbayar/Jejak/GRAM/Trace/Owner sudah dikeluarkan sepenuhnya.
        for removed_cb in [
            "menu:jejak",
            "menu:trace",
            "menu:untrack",
            "menu:mytracks",
            "jejak:owner",
            "jejak:owner:wallet",
            "jejak:sec:names:123456789",
            "jejak:unlockall:123456789",
            "jejak:gramcheck:ord_123456",
            "jejak:show:123456789",
            "jejak:giftsback",
        ] {
            assert!(
                !is_handled_callback(removed_cb),
                "callback terhapus '{removed_cb}' tidak boleh aktif"
            );
        }

        // Teks stub ID + EN mengarahkan ke bot resmi tanpa menyebut pembayaran GRAM/dompet.
        for lang in [Lang::Id, Lang::En] {
            let txt = t(lang, "tool.checker_menu");
            assert!(txt.starts_with("🔎 Telegram Checker"), "{txt}");
            assert!(txt.contains("https://t.me/freetools_app_bot"), "{txt}");
            let lower = txt.to_ascii_lowercase();
            assert!(!txt.contains("GRAM"), "{txt}");
            assert!(!lower.contains("toncenter"), "{txt}");
            assert!(!lower.contains("dompet"), "{txt}");
            assert!(!lower.contains("wallet"), "{txt}");
        }

        let callbacks_of = |kb: &InlineKeyboardMarkup| -> Vec<String> {
            kb.inline_keyboard
                .iter()
                .flatten()
                .filter_map(|b| match &b.kind {
                    InlineKeyboardButtonKind::CallbackData(cb) => Some(cb.clone()),
                    _ => None,
                })
                .collect()
        };
        let urls_of = |kb: &InlineKeyboardMarkup| -> Vec<String> {
            kb.inline_keyboard
                .iter()
                .flatten()
                .filter_map(|b| match &b.kind {
                    InlineKeyboardButtonKind::Url(u) => Some(u.to_string()),
                    _ => None,
                })
                .collect()
        };

        // Pemilih Cek Profil masih punya Cek ID + Telegram Checker stub.
        let soc_cbs = callbacks_of(&tool_handlers::stalk_social_picker_kb(Lang::Id));
        assert!(soc_cbs.iter().any(|c| c == "menu:cekid"));
        assert!(soc_cbs.iter().any(|c| c == "menu:checker"));

        // Stub Telegram Checker memuat tautan bot resmi + tombol /cekid + navigasi kembali.
        for back_home in [false, true] {
            let kb = tool_handlers::telegram_checker_picker_kb(Lang::Id, back_home);
            let urls = urls_of(&kb);
            assert!(
                urls.iter().any(|u| u == "https://t.me/freetools_app_bot"),
                "stub checker harus memuat tombol URL bot resmi: {urls:?}"
            );
            let cbs = callbacks_of(&kb);
            assert!(cbs.iter().any(|c| c == "menu:cekid"));
            assert!(cbs.iter().any(|c| c == "menu:p1"));
            assert_eq!(cbs.iter().any(|c| c == "menu:stalk"), !back_home);
            for cb in &cbs {
                assert!(is_handled_callback(cb), "{cb} harus punya route");
            }
        }

        // /status feature matrix tidak lagi menyebut /jejak atau GRAM.
        let matrix_id = format_api_feature_matrix(Lang::Id, false, None).join("\n");
        let matrix_en = format_api_feature_matrix(Lang::En, false, None).join("\n");
        let matrix_key =
            format_api_feature_matrix(Lang::Id, true, Some(&["stalk".to_string()])).join("\n");
        for m in [&matrix_id, &matrix_en, &matrix_key] {
            assert!(!m.contains("/jejak"), "{m}");
            assert!(!m.contains("GRAM"), "{m}");
        }
    }

    #[tokio::test]
    async fn test_v49_status_reports_cekgambar_key_and_fallback_id_and_en() {
        assert_eq!(BOT_VERSION, "v78");
        assert_eq!(CANONICAL_COMMANDS.len(), 91);

        // 1. Daftar status fitur tanpa key wajib mencantumkan /cekgambar (ID & EN).
        let matrix_id = format_api_feature_matrix(Lang::Id, false, None).join("\n");
        let matrix_en = format_api_feature_matrix(Lang::En, false, None).join("\n");
        assert!(
            matrix_id.contains("/cekgambar (key SauceNAO belum diisi di panel: cadangan Yandex)"),
            "{matrix_id}"
        );
        assert!(
            matrix_en.contains("/cekgambar (SauceNAO key not set in the panel: Yandex fallback)"),
            "{matrix_en}"
        );

        // 2. Diagnostik owner menampilkan status SAUCENAO_API_KEY secara dinamis & tidak pernah bocorkan nilainya.
        let secret = "saucenao_secret_never_leak_998877";
        let make_state = |key: Option<String>| AppState {
            semaphore: Arc::new(Semaphore::new(2)),
            http: tools::build_http_client().unwrap(),
            tiiezhu: TiiezhuApiClient::new(None, None, None, "yt-dlp".into(), "ffmpeg".into())
                .unwrap(),
            pending: Mutex::default(),
            search_cache: Mutex::default(),
            playlist_cache: Mutex::default(),
            preset_search_cache: Mutex::default(),
            preset_catalog_cache: Mutex::default(),
            terabox_stream_cache: Mutex::default(),
            awaiting: Mutex::default(),
            amgen_pending: Mutex::default(),
            rate_guard: Mutex::default(),
            next_id: AtomicU64::new(1),
            jobs: Mutex::default(),
            bot_username: Some("freetoolsbot".into()),
            bot_id: Some(1234567890),
            tempmail: std::sync::Mutex::new(tempmail::TempMailStore::in_memory()),
            channel: std::sync::Mutex::new(channel::ChannelStore::in_memory()),
            social: std::sync::Mutex::new(social::SocialStore::in_memory()),
            social_drafts: Mutex::default(),
            member_sessions: Mutex::default(),
            failed_dl: Mutex::default(),
            started_at: Instant::now(),
            error_reports: Mutex::default(),
            voicefx_pending: Mutex::default(),
            hd_pending: Mutex::default(),
            maintenance: Mutex::new(maintenance::Maintenance::off()),
            maintenance_path: std::env::temp_dir().join("omniget_maint_v49_test.json"),
            config: Config {
                bot_token: "12345:dummy_token_abcdefghijklmnopqrst".into(),
                expected_bot_username: None,
                allowed_user_ids: std::collections::HashSet::from([42]),
                public_mode: true,
                omniget_bin: "omniget".into(),
                ytdlp_bin: "yt-dlp".into(),
                ffmpeg_bin: "ffmpeg".into(),
                upscaler_bin: "upscaler".into(),
                upscaler_model_dir: PathBuf::from("."),
                download_dir: PathBuf::from("./downloads"),
                max_concurrent_jobs: 2,
                max_daily_jobs_per_user: 30,
                max_file_mb: 50,
                job_timeout_secs: 600,
                tiiezhu_api_url: None,
                tiiezhu_api_key: None,
                discord_bot_token: None,
                poof_api_key: None,
                scraperapi_to_key: None,
                saucenao_api_key: key,
                urlscan_api_key: None,
                google_safe_browsing_api_key: None,
                social_data_path: PathBuf::from("./data/social.json"),
                owner_username: None,
                database_url: None,
                db_read_primary: false,
                uc_drive_cookie: None,
            },
        };

        let st_empty = make_state(None);
        let owner_empty_id = format_status_with_api(&st_empty, 42, Lang::Id).await;
        let owner_empty_en = format_status_with_api(&st_empty, 42, Lang::En).await;
        assert!(
            owner_empty_id.contains(
                "SAUCENAO_API_KEY: ⚪ Kosong (key SauceNAO belum diisi di panel: cadangan Yandex)"
            ),
            "{owner_empty_id}"
        );
        assert!(
            owner_empty_en.contains(
                "SAUCENAO_API_KEY: ⚪ Empty (SauceNAO key not set in the panel: Yandex fallback)"
            ),
            "{owner_empty_en}"
        );

        let st_set = make_state(Some(secret.into()));
        let owner_set_id = format_status_with_api(&st_set, 42, Lang::Id).await;
        let owner_set_en = format_status_with_api(&st_set, 42, Lang::En).await;
        assert!(
            owner_set_id.contains("SAUCENAO_API_KEY: ✅ Terisi (/cekgambar aktif)"),
            "{owner_set_id}"
        );
        assert!(
            owner_set_en.contains("SAUCENAO_API_KEY: ✅ Set (/cekgambar active)"),
            "{owner_set_en}"
        );
        assert!(!owner_set_id.contains(secret), "{owner_set_id}");
        assert!(!owner_set_en.contains(secret), "{owner_set_en}");

        // Non-owner tidak boleh melihat SAUCENAO_API_KEY maupun nilainya.
        let user_out = format_status_with_api(&st_set, 999, Lang::Id).await;
        assert!(!user_out.contains("SAUCENAO_API_KEY"), "{user_out}");
        assert!(!user_out.contains(secret), "{user_out}");
    }

    #[test]
    fn ucdrive_callbacks_picker_and_i18n_descriptions() {
        assert_eq!(
            route_callback("ucd:s:abcd1234:0"),
            Some(CallbackRoute::UcDrive("s:abcd1234:0"))
        );
        assert_eq!(
            route_callback("ucd:v:abcd1234:1"),
            Some(CallbackRoute::UcDrive("v:abcd1234:1"))
        );
        assert_eq!(
            route_callback("ucd:a:abcd1234:2"),
            Some(CallbackRoute::UcDrive("a:abcd1234:2"))
        );
        assert!(CallbackRoute::UcDrive("v:abcd1234:0").starts_job());

        let target = ucdrive::parse_ucdrive_url("https://uc-share.com/s/b0377b080e864").unwrap();
        let share = ucdrive::UcDriveShare {
            target,
            title: "CHINDO MANDA".into(),
            stoken: "tok".into(),
            files: vec![],
        };
        let videos = vec![ucdrive::UcDriveFile {
            fid: "f1".into(),
            share_fid_token: "t1".into(),
            filename: "4.mp4".into(),
            size_bytes: 12_612_042,
            duration_secs: 88,
            format_type: "video/mp4".into(),
            obj_category: "video".into(),
            thumbnail_url: None,
            is_dir: false,
        }];
        let (text, kb) =
            format_ucdrive_info_picker(Lang::Id, "abcd1234", &share, &videos, 50 * 1024 * 1024);
        assert!(text.contains("4.mp4"));
        let callbacks: Vec<&str> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => Some(d.as_str()),
                _ => None,
            })
            .collect();
        assert!(callbacks.contains(&"ucd:v:abcd1234:0"));
        assert!(callbacks.contains(&"ucd:a:abcd1234:0"));

        for lang in [Lang::Id, Lang::En] {
            for mode in [
                AwaitMode::Download,
                AwaitMode::Info,
                AwaitMode::Audio,
                AwaitMode::Thumbnail,
                AwaitMode::File,
                AwaitMode::Stream,
            ] {
                assert!(
                    prompt_text(lang, mode.clone()).contains("UC Drive"),
                    "prompt {mode:?} ({lang:?}) harus menyebut UC Drive"
                );
            }
            let help = help_text(lang, 50, false, None, None);
            assert!(
                help.contains("UC Drive") && help.contains("120"),
                "help ({lang:?}) harus menyebut UC Drive & preview 120 dtk"
            );
            let upd = tf(lang, "tool.update_text", &[BOT_VERSION]);
            assert!(
                upd.contains("UC Drive") && upd.contains("120"),
                "changelog v78 ({lang:?}) harus menyebut UC Drive & preview 120 dtk"
            );
        }
    }
}
