# Kebijakan Privasi — Free Tools (v31)

> **Jujur saja:** bot ini menyimpan sebagian data — bukan "tidak mengambil data apa pun". Dokumen ini menjelaskan data apa yang disimpan, untuk apa, dan data apa yang TIDAK disimpan. Klaim di sini mengacu pada kode bot v31 (`src/main.rs`, `src/tools.rs`, `src/social.rs`, `src/social_ui.rs`, `src/member.rs`, `src/member_ui.rs`).

---

## Bahasa Indonesia

### 1. File media yang Anda kirim atau unduh — TIDAK disimpan

- Foto, video, audio, dan berkas yang Anda kirim ke bot (misalnya untuk `/removebg`, `/hd`, `/sticker`, `/compress`, `/potong`, `/hdvideo`) diproses lalu **dihapus dari server** setelah hasilnya dikirim ke Anda.
- Berkas hasil unduhan (video, MP3, gambar) juga dihapus dari server setelah terkirim.
- Mekanisme penghapusan ada di kode: fungsi `cleanup()` di `src/main.rs` menghapus berkas dan folder sementara setelah tugas selesai; `src/tools.rs` menghapus berkas unduhan yang gagal atau melebihi batas.
- Bot **tidak menyimpan** salinan media Anda, dan **tidak menyimpan** isi percakapan Anda.

### 2. Data kuota & sosial — DISIMPAN, hanya untuk fitur kuota

Untuk menjalankan fitur kuota (v29), bot menyimpan data berikut di server bot:

| Data | Kegunaan |
| --- | --- |
| ID Telegram Anda | Mengenali Anda dan menghitung kuota harian Anda |
| Waktu pertama Anda memakai bot (`first_seen`) | Mencegah penyalahgunaan kode redeem oleh akun baru |
| Saldo kuota hadiah Anda (dari teman / owner) | Menghitung berapa kuota hadiah yang masih bisa dipakai |
| Permintaan kuota Anda (`/minta`) | Menghubungkan permintaan dengan pemberi |
| Kode redeem yang Anda tukar (`/redeem`) | Mencegah satu kode dipakai dua kali oleh orang yang sama |
| Laporan bug Anda (`/lapor`) | Menampilkan laporan ke owner |
| Preferensi bahasa Anda (`/language`) | Menampilkan balasan bot dalam bahasa pilihan Anda |
| Status blacklist | Menegakkan pemblokiran bagi pelanggar aturan |

Data ini **tidak dijual** dan **tidak dibagikan ke pihak ketiga**, kecuali dalam dua alur yang memang Anda minta sendiri:

- Saat Anda `/minta` kuota, permintaan Anda diteruskan ke owner atau teman yang Anda tuju.
- Saat Anda `/lapor` bug, laporan Anda diteruskan ke owner.

### 3. Pendaftaran Anggota via website — data ada di server API

Jika Anda mendaftar sebagai Anggota lewat Dashboard Anggota di website Tiiezhu API, data pendaftaran Anda disimpan di server API tersebut (tiiezhu.my.id) dan mengikuti ketentuan layanan API — bukan di bot ini. Bot hanya menerima konfirmasi bahwa pendaftaran Anda berhasil.

### 4. Data yang TIDAK pernah diminta bot

- Bot tidak pernah meminta kata sandi, kode OTP, atau akses login akun Anda di layanan mana pun.
- Bot tidak mengakses kontak, daftar teman, atau pesan pribadi Anda di luar obrolan dengan bot ini.
- Bot tidak melacak lokasi Anda.

### 5. Cara menghapus data Anda

- **`/mydata`** — lihat data apa saja tentang Anda yang tersimpan di bot.
- **`/deletedata`** — hapus semua data lokal Anda di bot (profil, saldo kuota hadiah, permintaan kuota, laporan bug) setelah konfirmasi. Data yang sudah dihapus tidak dapat dipulihkan. Pengguna yang di-blacklist tidak bisa menghapus datanya sendiri (blacklist harus bertahan) — hubungi owner bila ada kekeliruan.
- Data Anggota (Member) di server API **tidak** ikut terhapus oleh `/deletedata`; untuk data API, hubungi owner bot.

### 6. Data Anggota (Member) di API — v31

Jika Anda Anggota, bot memakai sesi anggota (`tzmbr_…`, berlaku 30 hari, disimpan di memori server saja) untuk mengakses API Tiiezhu: kirim/minta kuota, tukar kode, bonus harian, dompet kuota, kunci API, dan laporan bug. Token sesi tidak pernah dikirim ke chat. Kunci API Anda hanya ditampilkan bila Anda menekan 👁 Lihat, dan bisa disensor lagi dengan 🙈 Tutup — kunci lama yang dibuat sebelum fitur ini tidak bisa dilihat (solusinya: Putar Key).

---

## English

### 1. Media files you send or download — NOT stored

- Photos, videos, audio, and files you send to the bot (for example for `/removebg`, `/hd`, `/sticker`, `/compress`, `/potong`, `/hdvideo`) are processed and then **deleted from the server** once the result has been sent to you.
- Downloaded files (videos, MP3s, images) are also deleted from the server after delivery.
- The deletion is in the code: the `cleanup()` function in `src/main.rs` removes the file and its temporary folder after a job finishes; `src/tools.rs` deletes failed or over-limit downloads.
- The bot **does not keep** copies of your media, and **does not store** the contents of your conversations.

### 2. Quota & social data — STORED, only for quota features

To run the quota features (v29), the bot stores the following data on the bot server:

| Data | Purpose |
| --- | --- |
| Your Telegram ID | To recognise you and count your daily quota |
| When you first used the bot (`first_seen`) | To stop redeem-code abuse by brand-new accounts |
| Your gift quota balance (from friends / the owner) | To count how much gift quota you still have |
| Your quota requests (`/minta`) | To connect a request with the giver |
| Redeem codes you claimed (`/redeem`) | To stop one code being used twice by the same person |
| Your bug reports (`/lapor`) | To show reports to the owner |
| Your language preference (`/language`) | To reply to you in your chosen language |
| Blacklist status | To enforce blocks for rule breakers |

This data is **not sold** and **not shared with third parties**, except in two flows you start yourself:

- When you `/minta` quota, your request is forwarded to the owner or the friend you chose.
- When you `/lapor` a bug, your report is forwarded to the owner.

### 3. Member signup via the website — data lives on the API server

If you sign up as a Member through the Member Dashboard on the Tiiezhu API website, your signup data is stored on that API server (tiiezhu.my.id) under the API's own terms — not in this bot. The bot only receives confirmation that your signup succeeded.

### 4. Data the bot NEVER asks for

- The bot never asks for your passwords, OTP codes, or login access to any of your accounts.
- The bot does not access your contacts, friend lists, or private messages outside your chat with this bot.
- The bot does not track your location.

### 5. How to delete your data

- **`/mydata`** — see what data about you the bot stores.
- **`/deletedata`** — delete all your local data in the bot (profile, gift quota balance, quota requests, bug reports) after confirmation. Deleted data cannot be restored. Blacklisted users cannot delete their own data (the blacklist must survive) — contact the owner if that is a mistake.
- Member data on the API server is **not** deleted by `/deletedata`; for API data, contact the bot owner.

### 6. Member data on the API — v31

If you are a Member, the bot uses a member session (`tzmbr_…`, valid 30 days, kept only in server memory) to access the Tiiezhu API: send/request quota, redeem codes, daily bonus, quota wallet, API keys, and bug reports. The session token is never sent to chat. Your API key is only shown when you tap 👁 View, and can be hidden again with 🙈 Hide — old keys created before this feature cannot be viewed (fix: Rotate Key).
