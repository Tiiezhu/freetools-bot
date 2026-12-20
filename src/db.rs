//! Dual-write PostgreSQL (Neon) tahap 1 (v75).
//!
//! JSON tetap sumber baca. Setiap `persist()` store mengantre snapshot
//! JSON ke thread latar di sini (non-blocking, antrean terbatas, snapshot
//! terbaru per store menggantikan yang lama) — handler dan Mutex store
//! tidak pernah menunggu jaringan Neon. Thread latar menyinkronkan
//! snapshot ke tabel relasional dalam satu transaksi per store.
//! Gagal DB = log error keras + coba lagi berkala; bot tetap jalan dari
//! JSON. Tanpa `DATABASE_URL`, modul ini tidak aktif sama sekali.
//! `DATABASE_URL` tidak pernah ditulis ke log (lihat `redact`).

use std::collections::HashMap;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::OnceLock;
use std::time::Duration;

use postgres::{Client, Transaction};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoreKind {
    Social,
    TempMail,
    Channel,
    Maintenance,
}

impl StoreKind {
    fn name(self) -> &'static str {
        match self {
            StoreKind::Social => "social",
            StoreKind::TempMail => "tempmail",
            StoreKind::Channel => "channel",
            StoreKind::Maintenance => "maintenance",
        }
    }
    /// Tabel utama untuk hitungan verifikasi (DB vs JSON).
    fn main_table(self) -> &'static str {
        match self {
            StoreKind::Social => "users",
            StoreKind::TempMail => "tempmail_mailboxes",
            StoreKind::Channel => "channel_dests",
            StoreKind::Maintenance => "maintenance",
        }
    }
}

static SENDER: OnceLock<SyncSender<(StoreKind, Value)>> = OnceLock::new();

/// Aktifkan dual-write. Dipanggil sekali saat startup bila DATABASE_URL
/// ada. Kegagalan koneksi awal tidak menggagalkan startup.
pub fn init(database_url: String) {
    let (tx, rx) = sync_channel::<(StoreKind, Value)>(64);
    if SENDER.set(tx).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("db-dual-write".into())
        .spawn(move || worker(database_url, rx))
        .ok();
    tracing::info!("Dual-write database tahap 1 aktif (baca tetap JSON)");
}

pub fn enabled() -> bool {
    SENDER.get().is_some()
}

/// Antre snapshot store untuk ditulis ke DB. Non-blocking; no-op bila
/// dual-write mati. Snapshot yang terbuang karena antrean penuh aman:
/// snapshot berikutnya selalu berisi keadaan utuh terbaru.
pub fn enqueue(kind: StoreKind, snapshot: Value) {
    let Some(tx) = SENDER.get() else { return };
    match tx.try_send((kind, snapshot)) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            tracing::warn!(
                store = kind.name(),
                "antrean dual-write penuh, snapshot dilewati (snapshot berikutnya menutup)"
            );
        }
        Err(TrySendError::Disconnected(_)) => {
            tracing::error!(
                store = kind.name(),
                "thread dual-write mati, snapshot tidak ditulis ke DB"
            );
        }
    }
}

/// Sembunyikan kredensial dari teks error/log apa pun.
pub fn redact(text: &str, database_url: &str) -> String {
    let mut out = text.replace(database_url, "[DATABASE_URL]");
    // Password di antara ':' sesudah user dan '@' terakhir.
    if let Some(at) = database_url.rfind('@') {
        if let Some(colon) = database_url[..at].rfind(':') {
            let pw = &database_url[colon + 1..at];
            if pw.len() >= 4 {
                out = out.replace(pw, "[redacted]");
            }
        }
    }
    out
}

fn worker(database_url: String, rx: Receiver<(StoreKind, Value)>) {
    let mut pending: HashMap<StoreKind, Value> = HashMap::new();
    let mut client: Option<Client> = None;
    let mut schema_ready = false;
    let mut first_sync_done: HashMap<StoreKind, bool> = HashMap::new();
    let mut backoff = Duration::from_secs(5);
    loop {
        // Tunggu pekerjaan pertama, lalu gabungkan antrean (terbaru menang).
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok((kind, snap)) => {
                pending.insert(kind, snap);
                while let Ok((kind, snap)) = rx.try_recv() {
                    pending.insert(kind, snap);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if pending.is_empty() {
                    continue;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if pending.is_empty() {
            continue;
        }
        if client.is_none() {
            match connect(&database_url) {
                Ok(mut c) => {
                    if !schema_ready {
                        match c.batch_execute(SCHEMA) {
                            Ok(()) => schema_ready = true,
                            Err(e) => {
                                tracing::error!(error = %redact(&e.to_string(), &database_url), "GAGAL membuat skema database; dual-write ditunda, bot tetap jalan dari JSON");
                                sleep_backoff(&mut backoff);
                                continue;
                            }
                        }
                    }
                    client = Some(c);
                    backoff = Duration::from_secs(5);
                }
                Err(e) => {
                    tracing::error!(error = %redact(&e, &database_url), "GAGAL konek database; dual-write ditunda, bot tetap jalan dari JSON");
                    sleep_backoff(&mut backoff);
                    continue;
                }
            }
        }
        let kinds: Vec<StoreKind> = pending.keys().copied().collect();
        let mut all_ok = true;
        for kind in kinds {
            let snap = pending.get(&kind).cloned().unwrap_or(Value::Null);
            let first = !first_sync_done.get(&kind).copied().unwrap_or(false);
            let c = client.as_mut().expect("client ada");
            match sync_one(c, kind, &snap, first) {
                Ok(()) => {
                    pending.remove(&kind);
                    first_sync_done.insert(kind, true);
                }
                Err(e) => {
                    tracing::error!(store = kind.name(), error = %redact(&e, &database_url), "GAGAL dual-write ke database; akan dicoba lagi, bot tetap jalan dari JSON");
                    all_ok = false;
                    client = None; // koneksi mungkin putus; reconnect berikutnya
                    break;
                }
            }
        }
        if !all_ok {
            sleep_backoff(&mut backoff);
        }
    }
}

fn sleep_backoff(backoff: &mut Duration) {
    std::thread::sleep(*backoff);
    *backoff = (*backoff * 2).min(Duration::from_secs(60));
}

/// Neon menyertakan `channel_binding=require` di connection string-nya;
/// crate postgres menolak parameter itu. Buang parameter tersebut saja,
/// sisanya (sslmode dll.) dibiarkan persis.
fn normalize_url(database_url: &str) -> String {
    let Some((base, query)) = database_url.split_once('?') else {
        return database_url.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|p| !p.starts_with("channel_binding=") && *p != "channel_binding")
        .collect();
    if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

fn connect(database_url: &str) -> Result<Client, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Keep ring provider for musl static-build compatibility.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider().into();
    let mut tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    postgres_rustls::set_postgresql_alpn(&mut tls_config);
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(tls_config));
    let tls = postgres_rustls::MakeTlsConnector::new(connector);
    let mut cfg: postgres::Config = normalize_url(database_url)
        .parse()
        .map_err(|e| format!("DATABASE_URL tidak valid: {e}"))?;
    cfg.connect_timeout(Duration::from_secs(10));
    cfg.application_name("freetools-bot-dual-write");
    let mut client = cfg.connect(tls).map_err(|e| e.to_string())?;
    // Neon scale-to-zero: query pertama bisa lambat; timeout tetap pendek
    // supaya thread latar tidak menggantung lama.
    client
        .batch_execute("SET statement_timeout = '15s'")
        .map_err(|e| e.to_string())?;
    Ok(client)
}

fn sync_one(client: &mut Client, kind: StoreKind, snap: &Value, first: bool) -> Result<(), String> {
    let json_count = snapshot_main_count(kind, snap);
    if first && json_count == 0 {
        // Pengaman: JSON kosong (mis. file rusak saat load) tidak boleh
        // menimpa database yang sudah berisi.
        let row = client
            .query_one(&format!("SELECT count(*) FROM {}", kind.main_table()), &[])
            .map_err(|e| e.to_string())?;
        let db_count: i64 = row.get(0);
        if db_count > 0 {
            tracing::error!(
                store = kind.name(),
                db_rows = db_count,
                "snapshot JSON kosong tetapi database berisi — sinkronisasi awal DILEWATI demi keamanan, periksa file JSON"
            );
            return Ok(());
        }
    }
    let mut tx = client.transaction().map_err(|e| e.to_string())?;
    match kind {
        StoreKind::Social => sync_social(&mut tx, snap)?,
        StoreKind::TempMail => sync_tempmail(&mut tx, snap)?,
        StoreKind::Channel => sync_channel_store(&mut tx, snap)?,
        StoreKind::Maintenance => sync_maintenance(&mut tx, snap)?,
    }
    tx.commit().map_err(|e| e.to_string())?;
    if first {
        let row = client
            .query_one(&format!("SELECT count(*) FROM {}", kind.main_table()), &[])
            .map_err(|e| e.to_string())?;
        let db_count: i64 = row.get(0);
        tracing::info!(
            store = kind.name(),
            table = kind.main_table(),
            json_rows = json_count,
            db_rows = db_count,
            "impor awal dual-write selesai (hitungan tabel utama DB vs JSON)"
        );
    }
    Ok(())
}

/// Hitungan entitas utama di snapshot JSON (untuk log verifikasi).
fn snapshot_main_count(kind: StoreKind, snap: &Value) -> usize {
    match kind {
        StoreKind::Maintenance => 1,
        StoreKind::Social => obj(snap, "users").len(),
        StoreKind::TempMail => obj(snap, "mailboxes")
            .values()
            .map(|v| v.as_array().map_or(0, |a| a.len()))
            .sum(),
        StoreKind::Channel => obj(snap, "dests").len(),
    }
}

// --- helper baca Value ---
fn obj<'a>(v: &'a Value, key: &str) -> &'a serde_json::Map<String, Value> {
    static EMPTY: std::sync::OnceLock<serde_json::Map<String, Value>> = std::sync::OnceLock::new();
    v.get(key)
        .and_then(|x| x.as_object())
        .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
}
fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(|x| x.as_array()).map_or(&[], |a| a)
}
fn s(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}
fn sopt(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(str::to_string)
}
fn i(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(|x| x.as_i64()).unwrap_or(0)
}
fn iopt(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(|x| x.as_i64())
}
fn b(v: &Value, key: &str) -> bool {
    v.get(key).and_then(|x| x.as_bool()).unwrap_or(false)
}
fn key_i64(k: &str) -> i64 {
    k.parse().unwrap_or(0)
}

fn exec(
    tx: &mut Transaction,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> Result<(), String> {
    tx.execute(sql, params)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn sync_social(tx: &mut Transaction, snap: &Value) -> Result<(), String> {
    exec(tx, "DELETE FROM redeem_events", &[])?;
    exec(tx, "DELETE FROM redeem_codes", &[])?;
    exec(tx, "DELETE FROM users", &[])?;
    for (uid, u) in obj(snap, "users") {
        exec(
            tx,
            "INSERT INTO users (uid,username,first_name,first_seen,last_seen,is_member,
             completed_jobs,gift_friend,gift_owner,blacklisted,blacklist_reason,lang,
             lang_set,onboarded,hemat,last_appeal_at,extra)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)",
            &[
                &key_i64(uid),
                &sopt(u, "username"),
                &sopt(u, "first_name"),
                &i(u, "first_seen"),
                &i(u, "last_seen"),
                &b(u, "is_member"),
                &(i(u, "completed_jobs") as i32),
                &(i(u, "gift_friend") as i32),
                &(i(u, "gift_owner") as i32),
                &b(u, "blacklisted"),
                &sopt(u, "blacklist_reason"),
                &u.get("lang").and_then(|x| x.as_str()).unwrap_or("id"),
                &b(u, "lang_set"),
                &b(u, "onboarded"),
                &b(u, "hemat"),
                &i(u, "last_appeal_at"),
                u,
            ],
        )?;
    }
    for (hash, c) in obj(snap, "codes") {
        exec(
            tx,
            "INSERT INTO redeem_codes (code_hash,code_hint,amount,expires_at,max_recipients,created_by,created_at,revoked)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
            &[
                hash, &s(c, "code_hint"), &(i(c, "amount") as i32),
                &iopt(c, "expires_at"),
                &iopt(c, "max_recipients").map(|x| x as i32),
                &i(c, "created_by"), &i(c, "created_at"), &b(c, "revoked"),
            ],
        )?;
        for ev in arr(c, "redeem_events") {
            if let Some(pair) = ev.as_array() {
                if pair.len() == 2 {
                    exec(
                        tx,
                        "INSERT INTO redeem_events VALUES ($1,$2,$3) ON CONFLICT DO NOTHING",
                        &[
                            hash,
                            &pair[0].as_i64().unwrap_or(0),
                            &pair[1].as_i64().unwrap_or(0),
                        ],
                    )?;
                }
            }
        }
    }
    exec(tx, "DELETE FROM quota_requests", &[])?;
    for r in arr(snap, "requests") {
        let (to_kind, to_uid) = match r.get("to") {
            Some(Value::String(k)) => (k.clone(), None),
            Some(Value::Object(o)) => match o.iter().next() {
                Some((k, v)) => (k.clone(), v.as_i64()),
                None => ("Owner".into(), None),
            },
            _ => ("Owner".into(), None),
        };
        exec(
            tx,
            "INSERT INTO quota_requests (id,from_id,to_kind,to_uid,reason,status,created_at,resolved_by,granted_amount)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            &[
                &i(r, "id"), &i(r, "from_id"), &to_kind, &to_uid, &s(r, "reason"),
                &s(r, "status"), &i(r, "created_at"), &iopt(r, "resolved_by"),
                &iopt(r, "granted_amount").map(|x| x as i32),
            ],
        )?;
    }
    exec(tx, "DELETE FROM bug_reports", &[])?;
    for r in arr(snap, "reports") {
        exec(tx, "INSERT INTO bug_reports (id,reporter_id,feature,result,created_at,status) VALUES ($1,$2,$3,$4,$5,$6)",
             &[&i(r, "id"), &i(r, "reporter_id"), &s(r, "feature"), &s(r, "result"), &i(r, "created_at"), &s(r, "status")])?;
    }
    exec(tx, "DELETE FROM ratings", &[])?;
    for r in arr(snap, "ratings") {
        exec(
            tx,
            "INSERT INTO ratings (uid,stars,note,ts) VALUES ($1,$2,$3,$4)",
            &[
                &i(r, "uid"),
                &(i(r, "stars") as i16),
                &s(r, "note"),
                &i(r, "ts"),
            ],
        )?;
    }
    for key in ["next_request_id", "next_report_id"] {
        let val = snap.get(key).cloned().unwrap_or(Value::Null);
        exec(tx, "INSERT INTO kv_meta (key,value) VALUES ($1,$2) ON CONFLICT (key) DO UPDATE SET value=EXCLUDED.value",
             &[&key, &val])?;
    }
    Ok(())
}

fn sync_tempmail(tx: &mut Transaction, snap: &Value) -> Result<(), String> {
    exec(tx, "DELETE FROM tempmail_mailboxes", &[])?;
    for (uid, list) in obj(snap, "mailboxes") {
        if let Some(list) = list.as_array() {
            for m in list {
                // Token rahasia: hanya ke DB, tidak pernah ke log.
                exec(tx, "INSERT INTO tempmail_mailboxes (id,uid,address,expires_at_wib,token,created_unix) VALUES ($1,$2,$3,$4,$5,$6)",
                     &[&s(m, "id"), &key_i64(uid), &s(m, "address"), &s(m, "expires_at_wib"), &s(m, "token"), &i(m, "created_unix")])?;
            }
        }
    }
    Ok(())
}

fn sync_channel_store(tx: &mut Transaction, snap: &Value) -> Result<(), String> {
    exec(tx, "DELETE FROM channel_dests", &[])?;
    for (uid, d) in obj(snap, "dests") {
        exec(
            tx,
            "INSERT INTO channel_dests VALUES ($1,$2,$3,$4)",
            &[
                &key_i64(uid),
                &i(d, "chat_id"),
                &s(d, "label"),
                &b(d, "enabled"),
            ],
        )?;
    }
    Ok(())
}

fn sync_maintenance(tx: &mut Transaction, snap: &Value) -> Result<(), String> {
    exec(tx, "INSERT INTO maintenance (id,active,message) VALUES (1,$1,$2) ON CONFLICT (id) DO UPDATE SET active=EXCLUDED.active, message=EXCLUDED.message",
         &[&b(snap, "active"), &s(snap, "message")])
}

/// Skema penilaian migrasi (PENILAIAN-MIGRASI-DATABASE.md §2), dengan id
/// request/report memakai id JSON yang stabil (bukan bigserial) supaya
/// sinkronisasi snapshot idempoten.
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS users (
  uid bigint PRIMARY KEY, username text, first_name text,
  first_seen bigint NOT NULL, last_seen bigint NOT NULL,
  is_member boolean NOT NULL DEFAULT false,
  completed_jobs int NOT NULL DEFAULT 0,
  gift_friend int NOT NULL DEFAULT 0, gift_owner int NOT NULL DEFAULT 0,
  blacklisted boolean NOT NULL DEFAULT false, blacklist_reason text,
  lang text NOT NULL DEFAULT 'id', lang_set boolean NOT NULL DEFAULT false,
  onboarded boolean NOT NULL DEFAULT false, hemat boolean NOT NULL DEFAULT false,
  last_appeal_at bigint NOT NULL DEFAULT 0,
  extra jsonb NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS redeem_codes (
  code_hash text PRIMARY KEY, code_hint text NOT NULL DEFAULT '',
  amount int NOT NULL, expires_at bigint, max_recipients int,
  created_by bigint NOT NULL, created_at bigint NOT NULL,
  revoked boolean NOT NULL DEFAULT false
);
CREATE TABLE IF NOT EXISTS redeem_events (
  code_hash text NOT NULL REFERENCES redeem_codes(code_hash),
  uid bigint NOT NULL, ts bigint NOT NULL,
  PRIMARY KEY (code_hash, uid)
);
CREATE TABLE IF NOT EXISTS quota_requests (
  id bigint PRIMARY KEY, from_id bigint NOT NULL,
  to_kind text NOT NULL, to_uid bigint, reason text NOT NULL,
  status text NOT NULL, created_at bigint NOT NULL,
  resolved_by bigint, granted_amount int
);
CREATE TABLE IF NOT EXISTS bug_reports (
  id bigint PRIMARY KEY, reporter_id bigint NOT NULL,
  feature text NOT NULL, result text NOT NULL,
  created_at bigint NOT NULL, status text NOT NULL
);
CREATE TABLE IF NOT EXISTS ratings (
  id bigserial PRIMARY KEY, uid bigint NOT NULL,
  stars smallint NOT NULL, note text NOT NULL DEFAULT '', ts bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS tempmail_mailboxes (
  id text PRIMARY KEY, uid bigint NOT NULL, address text NOT NULL,
  expires_at_wib text NOT NULL, token text NOT NULL,
  created_unix bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS tempmail_uid_idx ON tempmail_mailboxes (uid, created_unix);
CREATE TABLE IF NOT EXISTS channel_dests (
  uid bigint PRIMARY KEY, chat_id bigint NOT NULL,
  label text NOT NULL, enabled boolean NOT NULL
);
CREATE TABLE IF NOT EXISTS maintenance (id smallint PRIMARY KEY CHECK (id = 1),
  active boolean NOT NULL, message text NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS kv_meta (key text PRIMARY KEY, value jsonb NOT NULL);
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redact_hides_url_and_password() {
        let url = "postgresql://user:s3cretpass@host-pooler.neon.tech/db?sslmode=require";
        let out = redact(&format!("gagal konek {url} password s3cretpass"), url);
        assert!(!out.contains("s3cretpass"));
        assert!(!out.contains("neon.tech"));
    }

    #[test]
    fn snapshot_counts_match_json_shapes() {
        assert_eq!(
            snapshot_main_count(
                StoreKind::TempMail,
                &json!({"mailboxes":{"1":[{},{}],"2":[{}]}})
            ),
            3
        );
        assert_eq!(snapshot_main_count(StoreKind::Social, &json!({})), 0);
        assert_eq!(
            snapshot_main_count(StoreKind::Channel, &json!({"dests":{"1":{}}})),
            1
        );
    }

    #[test]
    fn normalize_url_strips_channel_binding_only() {
        let url = "postgresql://u:p@h-pooler.neon.tech/db?sslmode=require&channel_binding=require";
        assert_eq!(
            normalize_url(url),
            "postgresql://u:p@h-pooler.neon.tech/db?sslmode=require"
        );
        // Hasil normalisasi harus bisa diparse crate postgres.
        assert!(normalize_url(url).parse::<postgres::Config>().is_ok());
        assert_eq!(
            normalize_url("postgresql://u:p@h/db"),
            "postgresql://u:p@h/db"
        );
    }

    #[test]
    fn enqueue_without_init_is_noop() {
        // Tanpa init (tanpa DATABASE_URL) enqueue tidak panik.
        enqueue(StoreKind::Channel, json!({"dests":{}}));
    }
}
