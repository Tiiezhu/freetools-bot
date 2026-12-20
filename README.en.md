# Free Tools — Telegram Bot

**Language / Bahasa:** [English](README.en.md) · [Bahasa Indonesia](README.md)

[![Open in Telegram](https://img.shields.io/badge/Telegram-%40freetools__app__bot-2CA5E0?style=for-the-badge&logo=telegram&logoColor=white)](https://t.me/freetools_app_bot)

**▶️ Try the bot: [https://t.me/freetools_app_bot](https://t.me/freetools_app_bot)**

A self-hostable Telegram bot in Indonesian + English, built with Rust and
[`teloxide`](https://github.com/teloxide/teloxide) using the official
Telegram Bot API (long polling). Current version: **v78** (91 canonical commands).

## Main features

- **Video & audio downloads** from links sent to the chat, `/dl`, `/info`,
  `/stream`, batch/queue, and a generic extractor for unregistered video
  links. Includes public drive-share links across all downloader paths
  (full-length video when a login session is configured on the server,
  preview otherwise).
- **Photo & design**: two HD photo options (Fast/Maximum), background
  removal, stickers, canvas, reverse image source search.
- **Music**: song downloads, lyrics, presets.
- **Games & profiles**: public game and social-media profile lookup.
- **Telegram Checker** *(official bot only)*: a paid feature available only
  in the official bot [@freetools_app_bot](https://t.me/freetools_app_bot)
  (in this public repository the Telegram Checker menu is a stub that
  points to the official bot).
- **Disposable temp mail** on two domains with mailbox recovery.
- **`/tools` utilities**: uuid, password, hash, encode/decode, timestamp,
  text transforms, JSON, color.
- **Member email verification** via OTP code (`/email`).
- Member Panel, Owner Panel, group mode, public mode with daily quota,
  anti-flood, and SSRF protection on all downloads.

Some features use the Tiiezhu API (`https://tiiezhu.my.id`) with automatic
local fallback when the API is not configured or unavailable.

## Running your own

1. Create a bot with [@BotFather](https://t.me/BotFather) and copy its token.
2. Copy `.env.example` to `.env`, fill in `TELOXIDE_TOKEN` and
   `ALLOWED_USER_IDS` (the owner's Telegram ID). Other variables are
   optional — see the comments in `.env.example`.
3. Build and run:

   ```sh
   cargo build --release
   ./target/release/omniget-bot
   ```

   Video downloads need `yt-dlp` and `ffmpeg` on PATH (or set
   `YTDLP_BIN`/`FFMPEG_BIN`). Maximum HD photo uses the local model in the
   `upscaler/` folder (optional).
4. User data is stored in `data/*.json` — keep that folder when
   redeploying. Never commit `.env` or `data/`.

## Security

- Tokens, API keys, and session cookies are read only from the server
  `.env`, never logged or displayed (automatic redaction in `src/errsafe.rs`).
- Every download URL is validated against SSRF at the initial URL, every
  redirect, and extraction candidates.

## License

© 2026 Tiiezhu. Released under the [MIT License](LICENSE).
