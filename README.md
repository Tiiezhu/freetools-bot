# Free Tools — Bot Telegram

**Bahasa / Language:** [Bahasa Indonesia](README.md) · [English](README.en.md)

[![Buka di Telegram](https://img.shields.io/badge/Telegram-%40freetools__app__bot-2CA5E0?style=for-the-badge&logo=telegram&logoColor=white)](https://t.me/freetools_app_bot)

**▶️ Coba botnya langsung: [https://t.me/freetools_app_bot](https://t.me/freetools_app_bot)**

Bot Telegram mandiri berbahasa Indonesia + Inggris, dibangun dengan Rust dan
[`teloxide`](https://github.com/teloxide/teloxide) memakai Telegram Bot API
resmi (long polling). Versi saat ini: **v78** (91 perintah kanonis).

## Fitur utama

- **Unduhan video & audio** dari tautan yang dikirim ke chat, `/dl`, `/info`,
  `/stream`, batch/queue, dan ekstraktor generik untuk tautan video yang
  belum terdaftar. Termasuk share publik layanan drive di semua jalur downloader
  (video panjang utuh bila sesi login terpasang di server,
  tanpa login berupa preview).
- **Foto & desain**: HD foto dua opsi (Cepat/Maksimal), hapus latar, stiker,
  canvas, cari sumber gambar.
- **Musik**: unduh lagu, lirik, preset.
- **Game & profil**: stalker profil game dan media sosial publik.
- **Telegram Checker** *(khusus bot resmi)*: fitur berbayar yang hanya
  tersedia di bot resmi [@freetools_app_bot](https://t.me/freetools_app_bot)
  (pada repositori publik ini menu Telegram Checker berupa stub yang
  mengarahkan ke bot resmi).
- **Temp mail** sekali pakai dua domain dengan pemulihan mailbox.
- **Utilitas `/tools`**: uuid, password, hash, encode/decode, timestamp,
  transformasi teks, JSON, warna.
- **Verifikasi email member** lewat kode OTP (`/email`).
- Panel Anggota, Panel Owner, mode grup, mode publik dengan kuota harian,
  anti-flood, dan proteksi SSRF pada semua unduhan.

Sebagian fitur memakai Tiiezhu API (`https://tiiezhu.my.id`) dengan fallback
lokal otomatis bila API tidak terkonfigurasi atau sedang tidak tersedia.

## Menjalankan sendiri

1. Buat bot lewat [@BotFather](https://t.me/BotFather), salin tokennya.
2. Salin `.env.example` menjadi `.env`, isi `TELOXIDE_TOKEN` dan
   `ALLOWED_USER_IDS` (ID Telegram pemilik). Variabel lain opsional —
   lihat komentar di `.env.example`.
3. Build dan jalankan:

   ```sh
   cargo build --release
   ./target/release/omniget-bot
   ```

   Unduhan video membutuhkan `yt-dlp` dan `ffmpeg` di PATH (atau atur
   `YTDLP_BIN`/`FFMPEG_BIN`). HD foto Maksimal memakai model lokal di folder
   `upscaler/` (opsional).
4. Data pengguna tersimpan di `data/*.json` — pertahankan folder itu saat
   redeploy. Jangan pernah meng-commit `.env` atau `data/`.

## Keamanan

- Token, API key, dan cookie sesi hanya dibaca dari `.env` server, tidak
  pernah dilog atau ditampilkan (redaksi otomatis di `src/errsafe.rs`).
- Semua URL unduhan divalidasi terhadap SSRF di URL awal, setiap redirect,
  dan kandidat hasil ekstraksi.

## Lisensi

© 2026 Tiiezhu. Dirilis di bawah [Lisensi MIT](LICENSE).
