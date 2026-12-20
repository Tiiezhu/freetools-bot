# Konfigurasi Kanonis @BotFather — Free Tools (v77)

Dokumen ini menjadi acuan tunggal untuk menyetel profil dan daftar perintah **Free Tools** di **@BotFather**. Daftar perintah di bagian `/setcommands` dikunci oleh unit test agar selalu sama persis dengan `/help` di kode bot (91 perintah hidup kanonis, tanpa alias, tanpa perintah mati, dan tanpa nama penyedia pihak ketiga).

---

## 1. `/setname`

Kirim `/setname` ke `@BotFather` → pilih bot Anda → masukkan:

```text
Free Tools
```

---

## 2. `/setdescription`

Ditampilkan pada layar kosong sebelum pengguna menekan *Start* (target maks. ~250 karakter):

```text
Perkakas serbaguna gratis oleh Tiiezhu: unduh video hingga 4K, audio MP3, foto/slide, hapus latar (server luar) & HD foto lokal, lagu + lirik, cek profil game/medsos, preset Alight Motion, canvas teks, streaming, dan cek shortlink.
```

---

## 3. `/setabouttext`

Ditampilkan di halaman profil bot (satu baris, maks. 120 karakter):

```text
Perkakas gratis oleh Tiiezhu: unduh media, musik + lirik, olah foto lokal, profil publik, preset AM, dan canvas.
```

---

## 4. `/setuserpic`

> **Catatan:** foto profil bot diunggah langsung sebagai berkas gambar lewat obrolan `@BotFather` (bukan perintah teks). Kirim `/setuserpic` → pilih bot Anda → unggah logo **Free Tools** (disarankan rasio 1:1, minimal 512×512 px, format PNG/JPG).

---

## 5. `/setcommands`

Kirim `/setcommands` ke `@BotFather` → pilih bot Anda → salin dan tempel seluruh 91 baris berikut (hanya perintah hidup kanonis, tanpa alias `/applemusic`, `/x`, `/fb`, `/sc`, `/drive`, `/amfind`, dan tanpa perintah mati `/wink`, `/pubg`, `/llm`, `/verify`, `/ayat`, `/doa`, `/quran`, `/jpg2xml`):

```text
start - Perkenalan Free Tools, cek keaslian bot, dan konfirmasi anggota
menu - Buka Menu Utama Free Tools (grup fitur)
daftar - Panduan dan tautan masuk Dashboard Anggota
help - Tampilkan panduan lengkap seluruh perintah aktif
info - Lihat detail media lalu pilih resolusi 144p hingga 4K atau audio 
dl - Unduh langsung video atau audio dari tautan publik (termasuk video media sosial + mp3 → MP3 langsung)
foto - Ambil foto tunggal atau slide dari tautan publik
capcut - Simpan video preview template CapCut tanpa watermark (bukan proyek yang bisa diedit)
mediafire - Periksa detail berkas MediaFire lalu unduh langsung
spotify - Konversi lagu tunggal Spotify ke MP3
apple - Konversi lagu tunggal Apple Music ke MP3
play - Cari judul lagu lalu unduh MP3 secara instan
cari - Telusuri 5 video YouTube teratas untuk pilih MP3 atau video
playlist - Urai daftar lagu playlist dan album publik
lirik - Cari dan tampilkan teks lirik lagu lengkap
sfx - Cari dan unduh efek suara meme MP3
tomp3 - Ubah video atau file audio menjadi MP3
lagu - Cari lagu: MP3 + cover + lirik lengkap
voicefx - Ubah kecepatan dan nada rekaman suara
removebg - Hapus latar belakang foto menjadi PNG transparan (kirim foto atau URL gambar)
hd - Perbesar dan tajamkan foto 2x/4x secara lokal (foto) atau HD 2x server (URL gambar)
sticker - Unduh paket stiker publik dari Sticker.ly atau Telegram (t.me/addstickers/…)
pin - Cari gambar Pinterest lewat kata kunci atau tautan pin
ss - Tangkap layar halaman web mode desktop, phone, atau tablet
qr - Buat gambar kode QR dari teks singkat atau URL
stalkgame - Buka pemilih cek profil publik game FF, ML, Roblox, Genshin, dan HSR
ff - Periksa profil publik akun Free Fire lewat UID
ml - Periksa profil publik Mobile Legends lewat User ID dan Zone ID
roblox - Periksa profil publik akun Roblox lewat username
genshin - Periksa profil publik akun Genshin Impact lewat UID
hsr - Periksa profil publik akun Honkai: Star Rail lewat UID
stalk - Cek profil publik IG, TikTok, X, GitHub, YT, Spotify, TG, Discord
stalkdiscord - Cek profil publik Discord beserta Avatar dan banner HD
cekid - Cari username/grup/channel dari ID Telegram
igstory - Ambil story Instagram aktif akun publik tanpa login
ampreset - Ekstrak tautan preset Alight Motion publik dari tautan atau video
findpreset - Telusuri katalog preset Alight Motion publik
findcreator - Cari preset Alight Motion berdasarkan nama kreator
cleanexif - Kirim ulang foto tanpa metadata EXIF
cekgambar - Cari sumber gambar di web (balas ke foto)
topdf - Ubah foto atau teks menjadi berkas PDF
cekaman - Periksa keamanan tautan publik
cekaislop - Periksa indikasi skor konten AI pada halaman web publik
google - Cari informasi di web lengkap dengan ringkasan dan daftar tautan
obflua - Obfuscate berkas kode Lua dari tautan publik berakhiran .lua
tools - Utilitas pengembang: UUID, password, hash, encode/decode, timestamp, teks, JSON, warna
timpateks - Timpa teks atas|bawah pada gambar (URL atau balas foto)
welcome - Buat gambar banner sambutan dengan avatar (URL atau balas foto)
audiosticker - Buat audio sticker WebP dan OGG dari tautan gambar serta audio
tempmail - Buat mailbox email sekali pakai, cek inbox dan hapus mailbox
amgen - Kirim magic link Alight Motion ke email (member & owner)
amverif - Verifikasi tautan magic link Alight Motion (member & owner)
canvas - Buka pemilih gaya pembuat gambar dan video canvas teks
brat - Buat gambar teks bergaya Brat secara lokal
bratvid - Buat video animasi teks bergaya Brat secara lokal
iqc - Buat kartu kutipan bergaya layar iPhone secara lokal
bypass - Cek alamat tujuan shortlink publik tanpa bypass CAPTCHA
facebook - Unduh video atau reel publik dari Facebook
twitter - Unduh video atau foto unggahan publik dari Twitter dan X
soundcloud - Simpan audio MP3 dari trek publik SoundCloud
gdrive - Ambil tautan langsung dan unduh berkas publik Google Drive
stream - Putar video di chat (≤50 MB) atau buka di browser (>50 MB)
terabox - Periksa daftar isi dan unduh berkas publik dari tautan berbagi
upload - Unggah media ke hosting sementara publik untuk mendapat tautan
status - Lihat tugas aktif, kuota harian Anda, dan status layanan
ping - Cek latensi API, versi API, uptime, dan versi bot
botinfo - Lihat info bot: nama, ID, owner, total fitur, dan website (tombol Owner & Website)
hemat - Hemat kuota: unduhan otomatis 360p tanpa layar pilih
share - Bagikan kartu ajakan memakai bot ini
saluran - Teruskan salinan hasil unduhan ke channel atau grup yang kamu kelola
rate - Beri rating bot (tombol bintang 1-5, boleh tambah pendapat)
ratingstats - Lihat rata-rata dan jumlah rating bot (owner)
update - Lihat versi bot dan changelog v77
reset - Lihat jadwal reset kuota harian dan hitung mundur
cekblokir - Cek apakah akun Anda diblokir bot
ajukan - Ajukan permohonan buka blokir ke owner (maks 1/hari)
keluar - Keluar dari sesi Member di bot ini (sesi API dicabut)
email - Verifikasi email anggota dengan kode OTP 6 digit (chat pribadi)
cancel - Hentikan tugas yang sedang berjalan berdasarkan ID
minta - Minta kuota hadiah ke owner atau teman terdaftar
redeem - Tukar kode redeem menjadi kuota hadiah
lapor - Laporkan bug ke owner beserta langkah hasilnya
language - Ganti bahasa bot: Bahasa Indonesia atau English
privacy - Kebijakan privasi: data apa yang disimpan bot
compress - Kompres file media (video/gambar/audio) jadi lebih kecil
potong - Potong audio/video dari detik mulai sampai selesai
hdvideo - Naikkan resolusi video (HD Cepat, bukan AI)
mydata - Lihat data Anda yang disimpan bot
deletedata - Hapus semua data Anda yang disimpan bot
convert - Ubah format foto (jpg/png/webp) dan ukuran lebarnya
maintenance - Mode maintenance owner: aktifkan atau matikan bot
```

---

## 6. Pengaturan Grup (v42 — Mode Grup)

Sejak v42, Free Tools mendukung pemakaian di grup: **semua anggota grup** bisa mengunduh (`/dl` atau tempel tautan), dan hasilnya dikirim ke grup itu. Perintah privat (Panel Anggota, kode redeem, sesi, `/saluran`, temp mail, perintah owner) tetap hanya bisa dipakai di chat pribadi dengan bot dan ditolak sopan bila dipanggil di grup.

- **`/setjoingroups` → `Enable`**: mengaktifkan tombol *Add to Group* agar bot bisa ditambahkan ke grup.
- **`/setprivacy` → `Disable`**: agar bot menerima pesan grup (tautan yang ditempel anggota) — bila `Enable`, bot hanya menerima perintah eksplisit yang menyebut namanya. Perintah unduh tetap jalan dalam kedua mode; tempel tautan langsung butuh mode `Disable`.
