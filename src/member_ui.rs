//! Panel "👤 Anggota" (v31) — fitur sosial Member via Tiiezhu API (sesi anggota).
//!
//! Guest TIDAK masuk ke sini: panel hanya untuk Member API. Saldo/kode lokal
//! lama (v29) tetap dihormati lewat alur lokal & waterfall job; panel ini
//! mengelola dompet API (hadiah/permintaan/redeem/bonus/key/laporan).
//!
//! Token sesi (`tzmbr_`) tidak pernah ditulis ke disk/log/chat — hanya cache
//! memori di `AppState::member_sessions`.

use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId};

use crate::i18n::{t, tf, Lang};
use crate::member::{
    cached_member_token, classify_member_error, forget_member_session, with_member_session,
    MemberErrorKind,
};
use crate::omniget::CancellationToken;
use crate::social;
use crate::tiiezhu::{MemberMe, QuotaRequest, TiiezhuClientError};
use crate::{answer_callback_safe, edit_or_send_menu, AppState, AwaitMode};

/// Apakah user tercatat sebagai Member (flag lokal dari pendaftaran bot).
/// Flag ini yang dipakai pengalihan alur lokal v29 → panel Anggota; sesi API
/// adalah sumber kebenaran saat panel dibuka (dan menandai flag bila berhasil).
pub fn is_api_member(state: &Arc<AppState>, uid: u64) -> bool {
    crate::lock_or_recover(&state.social).is_member(uid)
}

/// Keyboard panel Anggota (tombol 28–36; v37: + Permintaan Saya, Keluar,
/// Cabut Semua Sesi).
pub fn member_panel_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(t(lang, "member.btn_send"), "member:send"),
            InlineKeyboardButton::callback(t(lang, "member.btn_request"), "member:request"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "member.btn_redeem"), "member:redeem"),
            InlineKeyboardButton::callback(t(lang, "member.btn_incoming"), "member:incoming"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "member.btn_bonus"), "member:bonus"),
            InlineKeyboardButton::callback(t(lang, "member.btn_wallet"), "member:wallet"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "member.btn_keys"), "member:keys"),
            InlineKeyboardButton::callback(t(lang, "member.btn_bug"), "member:bug"),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "member.btn_myreq"),
            "member:myreq",
        )],
        vec![
            InlineKeyboardButton::callback(t(lang, "member.btn_logout"), "member:logout"),
            InlineKeyboardButton::callback(t(lang, "member.btn_revoke_all"), "member:revoke_all"),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "common.back_menu"),
            "menu:main",
        )],
    ])
}

/// Keyboard "buka panel Anggota" (pengalihan dari alur lokal v29).
pub fn member_redirect_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            t(lang, "member.btn_open_panel"),
            "menu:member",
        )],
        vec![InlineKeyboardButton::callback(
            t(lang, "common.back_menu"),
            "menu:main",
        )],
    ])
}

fn cancel_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        t(lang, "common.cancel"),
        "menu:main",
    )]])
}

fn back_menu_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        t(lang, "common.back_menu"),
        "menu:main",
    )]])
}

/// Kirim pesan pengalihan Member → panel Anggota (untuk /minta, /redeem, /lapor).
pub async fn send_member_redirect(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    bot.send_message(chat, t(lang, "member.moved_to_panel"))
        .reply_markup(member_redirect_kb(lang))
        .await?;
    Ok(())
}

/// Teks panel Anggota dari `GET /v1/members/me`.
pub fn member_panel_text(me: &MemberMe, lang: Lang) -> String {
    let name = me
        .member
        .username
        .as_deref()
        .map(|u| format!("@{u}"))
        .or_else(|| me.member.first_name.clone())
        .unwrap_or_else(|| me.member.telegram_user_id.to_string());
    let w = &me.quota_wallet;
    let total = w.daily_remaining_total + w.gift_total_remaining;
    let active_keys = me.keys.iter().filter(|k| !k.revoked).count();
    [
        tf(lang, "member.panel_title", &[&name]),
        String::new(),
        tf(
            lang,
            "member.panel_wallet_line",
            &[
                &total.to_string(),
                &w.daily_remaining_total.to_string(),
                &w.gift_friend_remaining.to_string(),
                &w.gift_owner_remaining.to_string(),
            ],
        ),
        tf(
            lang,
            "member.panel_keys_line",
            &[&active_keys.to_string(), &me.keys.len().to_string()],
        ),
        String::new(),
        t(lang, "member.panel_hint").to_string(),
    ]
    .join("\n")
}

/// Ubah error API anggota jadi teks user (tanpa membocorkan detail internal).
fn member_error_text(err: &anyhow::Error, lang: Lang) -> String {
    match classify_member_error(err) {
        MemberErrorKind::NotMember => t(lang, "member.not_member").to_string(),
        MemberErrorKind::Blacklisted => t(lang, "member.blacklisted").to_string(),
        MemberErrorKind::ApiUnavailable => t(lang, "member.api_down").to_string(),
        MemberErrorKind::RedeemFailed(msg) => msg,
        MemberErrorKind::Other(msg) => msg,
        _ => t(lang, "member.api_down").to_string(),
    }
}

/// Tampilkan panel Anggota (edit pesan bila `msg_id` ada, kalau tidak kirim baru).
/// Sesi API yang berhasil juga menandai flag Member lokal (self-heal untuk
/// Member yang daftar lewat website, bukan bot).
pub async fn show_member_panel(
    bot: &Bot,
    chat: ChatId,
    msg_id: Option<MessageId>,
    uid: u64,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cancel = CancellationToken::new();
    let me = with_member_session(state, uid, &cancel, |token, cancel| async move {
        state.tiiezhu.member_me(&token, &cancel).await
    })
    .await;
    match me {
        Ok(me) => {
            state
                .social
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_member(uid, social::now_unix());
            let text = member_panel_text(&me, lang);
            let kb = member_panel_kb(lang);
            match msg_id {
                Some(id) => edit_or_send_menu(bot, chat, id, text, kb).await,
                None => {
                    bot.send_message(chat, text).reply_markup(kb).await?;
                }
            }
        }
        Err(e) => {
            let text = member_error_text(&e, lang);
            match msg_id {
                Some(id) => edit_or_send_menu(bot, chat, id, text, cancel_kb(lang)).await,
                None => {
                    bot.send_message(chat, text)
                        .reply_markup(cancel_kb(lang))
                        .await?;
                }
            }
        }
    }
    Ok(())
}

async fn show_wallet(
    bot: &Bot,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cancel = CancellationToken::new();
    let me = with_member_session(state, uid, &cancel, |token, cancel| async move {
        state.tiiezhu.member_me(&token, &cancel).await
    })
    .await;
    match me {
        Ok(me) => {
            let w = &me.quota_wallet;
            let mut lines = vec![
                t(lang, "member.wallet_title").to_string(),
                String::new(),
                tf(
                    lang,
                    "member.wallet_daily",
                    &[&w.daily_remaining_total.to_string()],
                ),
                tf(
                    lang,
                    "member.wallet_friend",
                    &[&w.gift_friend_remaining.to_string()],
                ),
                tf(
                    lang,
                    "member.wallet_owner",
                    &[&w.gift_owner_remaining.to_string()],
                ),
                tf(
                    lang,
                    "member.wallet_total",
                    &[&w.gift_total_remaining.to_string()],
                ),
            ];
            match w.forecast_hours {
                Some(h) => lines.push(tf(lang, "member.wallet_forecast", &[&format!("{h:.1}")])),
                None => lines.push(t(lang, "member.wallet_no_forecast").to_string()),
            }
            edit_or_send_menu(bot, chat, msg_id, lines.join("\n"), member_panel_kb(lang)).await;
        }
        Err(e) => {
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                member_error_text(&e, lang),
                member_panel_kb(lang),
            )
            .await;
        }
    }
    Ok(())
}

async fn show_keys(
    bot: &Bot,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cancel = CancellationToken::new();
    let me = with_member_session(state, uid, &cancel, |token, cancel| async move {
        state.tiiezhu.member_me(&token, &cancel).await
    })
    .await;
    match me {
        Ok(me) => {
            if me.keys.is_empty() {
                edit_or_send_menu(
                    bot,
                    chat,
                    msg_id,
                    t(lang, "member.keys_empty").to_string(),
                    member_panel_kb(lang),
                )
                .await;
                return Ok(());
            }
            let mut lines = vec![t(lang, "member.keys_title").to_string(), String::new()];
            let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
            for k in &me.keys {
                let revoked = if k.revoked {
                    t(lang, "member.key_revoked")
                } else {
                    ""
                };
                lines.push(tf(
                    lang,
                    "member.key_item",
                    &[
                        &k.name,
                        &format!("{}{}", k.masked_key, revoked),
                        &k.daily_limit.to_string(),
                        &k.requests_today.to_string(),
                    ],
                ));
                if !k.revoked {
                    rows.push(vec![
                        InlineKeyboardButton::callback(
                            format!("👁 {}", k.name),
                            format!("member:key:view:{}", k.id),
                        ),
                        InlineKeyboardButton::callback("🔄", format!("member:key:rotate:{}", k.id)),
                    ]);
                }
            }
            rows.push(vec![InlineKeyboardButton::callback(
                t(lang, "common.back_menu"),
                "member:panel",
            )]);
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                lines.join("\n"),
                InlineKeyboardMarkup::new(rows),
            )
            .await;
        }
        Err(e) => {
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                member_error_text(&e, lang),
                member_panel_kb(lang),
            )
            .await;
        }
    }
    Ok(())
}

async fn show_incoming(
    bot: &Bot,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cancel = CancellationToken::new();
    let list = with_member_session(state, uid, &cancel, |token, cancel| async move {
        state
            .tiiezhu
            .member_incoming_requests(&token, &cancel)
            .await
    })
    .await;
    match list {
        Ok(list) => {
            if list.is_empty() {
                edit_or_send_menu(
                    bot,
                    chat,
                    msg_id,
                    t(lang, "member.incoming_empty").to_string(),
                    member_panel_kb(lang),
                )
                .await;
                return Ok(());
            }
            let mut lines = vec![t(lang, "member.incoming_title").to_string(), String::new()];
            let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
            for r in &list {
                let who = r
                    .requester_name
                    .clone()
                    .unwrap_or_else(|| r.requester_member_id.to_string());
                let note = match &r.note {
                    Some(n) if !n.trim().is_empty() => format!(" — “{}”", n.trim()),
                    _ => String::new(),
                };
                lines.push(tf(
                    lang,
                    "member.incoming_item",
                    &[&who, &r.amount.to_string(), &note],
                ));
                rows.push(vec![
                    InlineKeyboardButton::callback("✅", format!("member:req:approve:{}", r.id)),
                    InlineKeyboardButton::callback("❌", format!("member:req:reject:{}", r.id)),
                ]);
            }
            rows.push(vec![InlineKeyboardButton::callback(
                t(lang, "common.back_menu"),
                "member:panel",
            )]);
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                lines.join("\n"),
                InlineKeyboardMarkup::new(rows),
            )
            .await;
        }
        Err(e) => {
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                member_error_text(&e, lang),
                member_panel_kb(lang),
            )
            .await;
        }
    }
    Ok(())
}

async fn show_bonus(
    bot: &Bot,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cancel = CancellationToken::new();
    let status = with_member_session(state, uid, &cancel, |token, cancel| async move {
        state
            .tiiezhu
            .member_daily_bonus_status(&token, &cancel)
            .await
    })
    .await;
    match status {
        Ok(s) => {
            let mut lines = vec![
                t(lang, "member.bonus_title").to_string(),
                String::new(),
                tf(lang, "member.bonus_streak", &[&s.streak.to_string()]),
                tf(lang, "member.bonus_today", &[&s.today_amount.to_string()]),
            ];
            let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
            if s.can_claim {
                lines.push(t(lang, "member.bonus_can_claim").to_string());
                rows.push(vec![InlineKeyboardButton::callback(
                    t(lang, "member.btn_claim"),
                    "member:bonus:claim",
                )]);
            } else {
                lines.push(tf(lang, "member.bonus_next", &[&s.next_claim_at_wib]));
            }
            rows.push(vec![InlineKeyboardButton::callback(
                t(lang, "common.back_menu"),
                "member:panel",
            )]);
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                lines.join("\n"),
                InlineKeyboardMarkup::new(rows),
            )
            .await;
        }
        Err(e) => {
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                member_error_text(&e, lang),
                member_panel_kb(lang),
            )
            .await;
        }
    }
    Ok(())
}

/// Label status permintaan jatah ke owner (v37 no. 162).
fn quota_status_label(lang: Lang, status: &str) -> &'static str {
    match status {
        "pending" => t(lang, "member.myreq_status_pending"),
        "approved" => t(lang, "member.myreq_status_approved"),
        "rejected" => t(lang, "member.myreq_status_rejected"),
        "cancelled" => t(lang, "member.myreq_status_cancelled"),
        _ => t(lang, "member.myreq_status_pending"),
    }
}

/// Satu baris daftar permintaan (murni, untuk tes): key, jumlah, jenis
/// jatah, status, tanggal. `duration_days` 30 = harian 30 hari, null = total.
fn format_quota_request_item(lang: Lang, r: &QuotaRequest) -> String {
    let key = r.key_name.clone().unwrap_or_else(|| r.key_id.clone());
    let duration = match r.duration_days {
        Some(30) => t(lang, "member.myreq_duration_daily").to_string(),
        _ => t(lang, "member.myreq_duration_total").to_string(),
    };
    tf(
        lang,
        "member.myreq_item",
        &[
            &key,
            &r.amount.to_string(),
            &duration,
            quota_status_label(lang, &r.status),
            &r.created_at_wib,
        ],
    )
}

/// Daftar "Permintaan saya" (v37 no. 162): semua permintaan jatah ke owner
/// milik sendiri + tombol Batalkan untuk yang masih menunggu.
async fn show_my_requests(
    bot: &Bot,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cancel = CancellationToken::new();
    let list = with_member_session(state, uid, &cancel, |token, cancel| async move {
        state
            .tiiezhu
            .member_list_quota_requests(&token, &cancel)
            .await
    })
    .await;
    match list {
        Ok(list) => {
            if list.is_empty() {
                edit_or_send_menu(
                    bot,
                    chat,
                    msg_id,
                    t(lang, "member.myreq_empty").to_string(),
                    member_panel_kb(lang),
                )
                .await;
                return Ok(());
            }
            let mut lines = vec![t(lang, "member.myreq_title").to_string(), String::new()];
            let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
            for r in &list {
                lines.push(format_quota_request_item(lang, r));
                if r.status == "pending" {
                    rows.push(vec![InlineKeyboardButton::callback(
                        tf(lang, "member.myreq_cancel_btn", &[&r.amount.to_string()]),
                        format!("member:myreq:cancel:{}", r.id),
                    )]);
                }
            }
            rows.push(vec![InlineKeyboardButton::callback(
                t(lang, "common.back_menu"),
                "member:panel",
            )]);
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                lines.join("\n"),
                InlineKeyboardMarkup::new(rows),
            )
            .await;
        }
        Err(e) => {
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                member_error_text(&e, lang),
                member_panel_kb(lang),
            )
            .await;
        }
    }
    Ok(())
}

/// Keyboard "daftar lagi" setelah keluar (tombol /daftar + Menu Utama).
fn after_logout_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            t(lang, "member.btn_register_again"),
            "menu:daftar",
        )],
        vec![InlineKeyboardButton::callback(
            t(lang, "common.back_menu"),
            "menu:main",
        )],
    ])
}

/// Keluar dari sesi Member di bot ini (v37 no. 165; dipakai /keluar dan
/// tombol panel). Memakai token cache LANGSUNG — tanpa `with_member_session`
/// (retry-401 di sana akan menerbitkan sesi baru diam-diam setelah token
/// dicabut). Token yang sudah tidak berlaku tetap dihitung berhasil keluar:
/// cache lokal dibuang apa pun hasil panggilan.
pub(crate) async fn logout_current_session(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let Some(token) = cached_member_token(state, uid) else {
        bot.send_message(chat, t(lang, "member.logout_none"))
            .reply_markup(after_logout_kb(lang))
            .await?;
        return Ok(());
    };
    let cancel = CancellationToken::new();
    let res = state.tiiezhu.member_logout(&token, &cancel).await;
    forget_member_session(state, uid);
    match res {
        Ok(_) => {
            bot.send_message(chat, t(lang, "member.logout_done"))
                .reply_markup(after_logout_kb(lang))
                .await?;
        }
        Err(e) if matches!(classify_member_error(&e), MemberErrorKind::SessionExpired) => {
            // Token sudah mati di server — tetap keluar.
            bot.send_message(chat, t(lang, "member.logout_done"))
                .reply_markup(after_logout_kb(lang))
                .await?;
        }
        Err(e) => {
            bot.send_message(chat, member_error_text(&e, lang))
                .reply_markup(member_panel_kb(lang))
                .await?;
        }
    }
    Ok(())
}

/// Apakah mode awaiting ini milik alur panel Anggota.
pub fn is_member_mode(mode: &AwaitMode) -> bool {
    matches!(
        mode,
        AwaitMode::MemberSendTarget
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
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EmailCommandAction {
    PromptEmail,
    RequestOtp(String),
    VerifyOtp { email: String, code: String },
    NoPendingOtp,
    InvalidOtpFormat,
    InvalidEmail,
}

pub(crate) fn normalize_email_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 3
        || trimmed.len() > 254
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let (local, domain) = lowered.split_once('@')?;
    if domain.contains('@')
        || local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
    {
        return None;
    }
    if domain.is_empty()
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return None;
    }
    let mut tld_len = 0usize;
    for label in domain.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        tld_len = label.len();
    }
    if tld_len < 2 {
        return None;
    }
    Some(lowered)
}

pub(crate) fn parse_otp_code(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        Some(trimmed)
    } else {
        None
    }
}

pub(crate) fn parse_email_command(
    arg: &str,
    pending_otp_email: Option<&str>,
) -> EmailCommandAction {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return EmailCommandAction::PromptEmail;
    }
    if let Some(code) = parse_otp_code(trimmed) {
        return match pending_otp_email {
            Some(email) => EmailCommandAction::VerifyOtp {
                email: email.to_string(),
                code: code.to_string(),
            },
            None => EmailCommandAction::NoPendingOtp,
        };
    }
    if let Some(email) = normalize_email_input(trimmed) {
        return EmailCommandAction::RequestOtp(email);
    }
    if pending_otp_email.is_some() && !trimmed.contains('@') {
        return EmailCommandAction::InvalidOtpFormat;
    }
    EmailCommandAction::InvalidEmail
}

pub(crate) fn extract_retry_after_secs(msg: &str) -> Option<u64> {
    let after = msg.split("dalam ").nth(1)?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&n| n > 0)
}

pub(crate) fn email_otp_error_text(err: &anyhow::Error, lang: Lang) -> String {
    let Some(e) = err.downcast_ref::<TiiezhuClientError>() else {
        return t(lang, "email.err_generic").to_string();
    };
    let rate_limited = || match extract_retry_after_secs(&e.message) {
        Some(secs) => tf(lang, "email.err_rate_limited_secs", &[&secs.to_string()]),
        None => t(lang, "email.err_rate_limited").to_string(),
    };
    match e.code.as_deref() {
        Some("invalid_email") => t(lang, "email.err_invalid_email").to_string(),
        Some("email_otp_rate_limited") => rate_limited(),
        Some("email_send_failed") => t(lang, "email.err_send_failed").to_string(),
        Some("email_not_configured") => t(lang, "email.err_not_configured").to_string(),
        Some("invalid_otp") => t(lang, "email.err_invalid_otp").to_string(),
        Some("email_already_in_use") => t(lang, "email.err_already_in_use").to_string(),
        _ => match e.status {
            401 => t(lang, "email.err_session_expired").to_string(),
            409 => t(lang, "email.err_already_in_use").to_string(),
            429 => rate_limited(),
            502 => t(lang, "email.err_send_failed").to_string(),
            503 => t(lang, "email.err_not_configured").to_string(),
            _ => t(lang, "email.err_generic").to_string(),
        },
    }
}

pub(crate) fn email_prompt_text(lang: Lang, has_member_session: bool) -> String {
    let note = if has_member_session {
        t(lang, "email.session_active")
    } else {
        t(lang, "email.session_none")
    };
    format!("{}\n\n{note}", t(lang, "email.prompt"))
}

pub(crate) async fn cmd_email(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    arg: &str,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let pending_email = match state.peek_awaiting(uid) {
        Some(AwaitMode::MemberEmailOtp(email)) => Some(email),
        _ => None,
    };
    match parse_email_command(arg, pending_email.as_deref()) {
        EmailCommandAction::PromptEmail => {
            state.set_awaiting(uid, AwaitMode::MemberEmailAddress);
            let has_session = cached_member_token(state, uid).is_some();
            bot.send_message(chat, email_prompt_text(lang, has_session))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        EmailCommandAction::RequestOtp(email) => {
            state.clear_awaiting(uid);
            run_email_otp_request(bot, chat, uid, email, state).await?;
        }
        EmailCommandAction::VerifyOtp { email, code } => {
            state.clear_awaiting(uid);
            run_email_otp_verify(bot, chat, uid, email, &code, state).await?;
        }
        EmailCommandAction::NoPendingOtp => {
            state.set_awaiting(uid, AwaitMode::MemberEmailAddress);
            bot.send_message(chat, t(lang, "email.no_pending_otp"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        EmailCommandAction::InvalidOtpFormat => {
            bot.send_message(chat, t(lang, "email.invalid_otp_format"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        EmailCommandAction::InvalidEmail => {
            state.set_awaiting(uid, AwaitMode::MemberEmailAddress);
            bot.send_message(chat, t(lang, "email.err_invalid_email"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
    }
    Ok(())
}

async fn run_email_otp_request(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    email: String,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    if !state.tiiezhu.has_url() {
        bot.send_message(chat, t(lang, "email.err_not_configured"))
            .reply_markup(back_menu_kb(lang))
            .await?;
        return Ok(());
    }
    let cancel = CancellationToken::new();
    match state
        .tiiezhu
        .member_email_otp_request(&email, Some(lang.code()), &cancel)
        .await
    {
        Ok(_) => {
            state.set_awaiting(uid, AwaitMode::MemberEmailOtp(email));
            bot.send_message(chat, t(lang, "email.otp_sent"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        Err(e) => {
            if e.downcast_ref::<TiiezhuClientError>()
                .is_some_and(|ce| ce.code.as_deref() == Some("invalid_email"))
            {
                state.set_awaiting(uid, AwaitMode::MemberEmailAddress);
            }
            bot.send_message(chat, email_otp_error_text(&e, lang))
                .reply_markup(back_menu_kb(lang))
                .await?;
        }
    }
    Ok(())
}

async fn run_email_otp_verify(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    email: String,
    code: &str,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    if !state.tiiezhu.has_url() {
        bot.send_message(chat, t(lang, "email.err_not_configured"))
            .reply_markup(back_menu_kb(lang))
            .await?;
        return Ok(());
    }
    // Use cached session only; do not mint a fresh session after /keluar.
    let token = cached_member_token(state, uid);
    let cancel = CancellationToken::new();
    match state
        .tiiezhu
        .member_email_otp_verify(&email, code, token.as_deref(), &cancel)
        .await
    {
        Ok(res) if res.verified => {
            let text = if res.member_email_verified {
                t(lang, "email.verified_linked")
            } else {
                t(lang, "email.verified_plain")
            };
            let kb = if res.member_email_verified && token.is_some() {
                member_panel_kb(lang)
            } else {
                back_menu_kb(lang)
            };
            bot.send_message(chat, text).reply_markup(kb).await?;
        }
        Ok(_) => {
            state.set_awaiting(uid, AwaitMode::MemberEmailOtp(email));
            bot.send_message(chat, t(lang, "email.err_invalid_otp"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        Err(e) => {
            if let Some(ce) = e.downcast_ref::<TiiezhuClientError>() {
                if ce.status == 401 {
                    // API validates Authorization before consuming OTP, so the code stays valid.
                    forget_member_session(state, uid);
                    state.set_awaiting(uid, AwaitMode::MemberEmailOtp(email));
                } else if ce.code.as_deref() == Some("invalid_otp") {
                    state.set_awaiting(uid, AwaitMode::MemberEmailOtp(email));
                } else if ce.code.as_deref() == Some("invalid_email") {
                    state.set_awaiting(uid, AwaitMode::MemberEmailAddress);
                }
            }
            bot.send_message(chat, email_otp_error_text(&e, lang))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
    }
    Ok(())
}

pub async fn handle_member_callback(
    bot: &Bot,
    q: &CallbackQuery,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    rest: &str,
    state: &Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cancel = CancellationToken::new();
    match rest {
        "panel" | "" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            show_member_panel(bot, chat, Some(msg_id), uid, state).await?;
        }
        "send" => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, AwaitMode::MemberSendTarget);
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "member.send_target"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        "request" => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, AwaitMode::MemberRequestTarget);
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "member.request_target"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        "redeem" => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, AwaitMode::MemberRedeemCode);
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "member.redeem_code"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        "incoming" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            show_incoming(bot, chat, msg_id, uid, state).await?;
        }
        "bonus" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            show_bonus(bot, chat, msg_id, uid, state).await?;
        }
        "bonus:claim" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            let claimed = with_member_session(state, uid, &cancel, |token, cancel| async move {
                state
                    .tiiezhu
                    .member_claim_daily_bonus(&token, &cancel)
                    .await
            })
            .await;
            match claimed {
                Ok(c) => {
                    edit_or_send_menu(
                        bot,
                        chat,
                        msg_id,
                        tf(
                            lang,
                            "member.bonus_claimed",
                            &[&c.claimed_amount.to_string(), &c.streak.to_string()],
                        ),
                        member_panel_kb(lang),
                    )
                    .await;
                }
                Err(e) => {
                    let text = match classify_member_error(&e) {
                        MemberErrorKind::BonusAlreadyClaimed => {
                            // Ambil status lagi agar pesan berisi jam klaim berikutnya.
                            match with_member_session(
                                state,
                                uid,
                                &cancel,
                                |token, cancel| async move {
                                    state
                                        .tiiezhu
                                        .member_daily_bonus_status(&token, &cancel)
                                        .await
                                },
                            )
                            .await
                            {
                                Ok(s) => tf(lang, "member.bonus_already", &[&s.next_claim_at_wib]),
                                Err(_) => member_error_text(&e, lang),
                            }
                        }
                        _ => member_error_text(&e, lang),
                    };
                    edit_or_send_menu(bot, chat, msg_id, text, member_panel_kb(lang)).await;
                }
            }
        }
        "wallet" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            show_wallet(bot, chat, msg_id, uid, state).await?;
        }
        "keys" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            show_keys(bot, chat, msg_id, uid, state).await?;
        }
        "myreq" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            show_my_requests(bot, chat, msg_id, uid, state).await?;
        }
        "logout" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            logout_current_session(bot, chat, uid, state).await?;
        }
        "revoke_all" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            let kb = InlineKeyboardMarkup::new(vec![
                vec![InlineKeyboardButton::callback(
                    t(lang, "member.revoke_all_yes"),
                    "member:revoke_all:yes",
                )],
                vec![InlineKeyboardButton::callback(
                    t(lang, "common.back_menu"),
                    "member:panel",
                )],
            ]);
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                t(lang, "member.revoke_all_confirm").to_string(),
                kb,
            )
            .await;
        }
        "revoke_all:yes" => {
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            let Some(token) = cached_member_token(state, uid) else {
                edit_or_send_menu(
                    bot,
                    chat,
                    msg_id,
                    t(lang, "member.logout_none").to_string(),
                    after_logout_kb(lang),
                )
                .await;
                return Ok(());
            };
            let revoked = state
                .tiiezhu
                .member_revoke_all_sessions(&token, &cancel)
                .await;
            // Semua sesi dicabut (atau token sudah mati) → buang cache lokal.
            forget_member_session(state, uid);
            match revoked {
                Ok(r) => {
                    let n = r
                        .revoked_sessions
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".to_string());
                    edit_or_send_menu(
                        bot,
                        chat,
                        msg_id,
                        tf(lang, "member.revoke_all_done", &[&n]),
                        after_logout_kb(lang),
                    )
                    .await;
                }
                Err(e) if matches!(classify_member_error(&e), MemberErrorKind::SessionExpired) => {
                    edit_or_send_menu(
                        bot,
                        chat,
                        msg_id,
                        t(lang, "member.revoke_all_expired").to_string(),
                        after_logout_kb(lang),
                    )
                    .await;
                }
                Err(e) => {
                    edit_or_send_menu(
                        bot,
                        chat,
                        msg_id,
                        member_error_text(&e, lang),
                        member_panel_kb(lang),
                    )
                    .await;
                }
            }
        }
        "bug" => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, AwaitMode::MemberBugFeature);
            answer_callback_safe(bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "member.bug_feature"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        _ => {
            if let Some(key_id) = rest.strip_prefix("key:view:") {
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                let revealed =
                    with_member_session(state, uid, &cancel, |token, cancel| async move {
                        state
                            .tiiezhu
                            .member_reveal_key(&token, key_id, &cancel)
                            .await
                    })
                    .await;
                match revealed {
                    Ok(r) => {
                        let kb = InlineKeyboardMarkup::new(vec![
                            vec![InlineKeyboardButton::callback(
                                t(lang, "member.btn_keyquota"),
                                format!("member:keyquota:{key_id}"),
                            )],
                            vec![InlineKeyboardButton::callback(
                                "🙈 Tutup",
                                format!("member:key:hide:{key_id}"),
                            )],
                            vec![InlineKeyboardButton::callback(
                                t(lang, "common.back_menu"),
                                "member:keys",
                            )],
                        ]);
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            tf(lang, "member.key_revealed", &[&r.key_prefix, &r.key]),
                            kb,
                        )
                        .await;
                    }
                    Err(e) => {
                        let text = match classify_member_error(&e) {
                            MemberErrorKind::KeyNotRevealable => {
                                t(lang, "member.key_not_revealable").to_string()
                            }
                            MemberErrorKind::RevealRateLimited => {
                                t(lang, "member.key_reveal_limited").to_string()
                            }
                            _ => member_error_text(&e, lang),
                        };
                        edit_or_send_menu(bot, chat, msg_id, text, member_panel_kb(lang)).await;
                    }
                }
            } else if let Some(key_id) = rest.strip_prefix("key:hide:") {
                let _ = key_id;
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                show_keys(bot, chat, msg_id, uid, state).await?;
            } else if let Some(key_id) = rest.strip_prefix("key:rotate_confirm:") {
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                let rotated =
                    with_member_session(state, uid, &cancel, |token, cancel| async move {
                        state
                            .tiiezhu
                            .member_rotate_key(&token, key_id, &cancel)
                            .await
                    })
                    .await;
                match rotated {
                    Ok(r) => {
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            tf(lang, "member.key_rotated", &[&r.prefix, &r.key]),
                            member_panel_kb(lang),
                        )
                        .await;
                    }
                    Err(e) => {
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            member_error_text(&e, lang),
                            member_panel_kb(lang),
                        )
                        .await;
                    }
                }
            } else if let Some(key_id) = rest.strip_prefix("key:rotate:") {
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                let kb = InlineKeyboardMarkup::new(vec![
                    vec![InlineKeyboardButton::callback(
                        t(lang, "member.key_rotate_yes"),
                        format!("member:key:rotate_confirm:{key_id}"),
                    )],
                    vec![InlineKeyboardButton::callback(
                        t(lang, "member.key_rotate_no"),
                        "member:keys",
                    )],
                ]);
                edit_or_send_menu(
                    bot,
                    chat,
                    msg_id,
                    t(lang, "member.key_rotate_confirm").to_string(),
                    kb,
                )
                .await;
            } else if let Some(req_id) = rest.strip_prefix("req:approve:") {
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                let decided =
                    with_member_session(state, uid, &cancel, |token, cancel| async move {
                        state
                            .tiiezhu
                            .member_respond_request(&token, req_id, "approve", &cancel)
                            .await
                    })
                    .await;
                match decided {
                    Ok(r) => {
                        let who = r
                            .requester_name
                            .clone()
                            .unwrap_or_else(|| r.requester_member_id.to_string());
                        bot.send_message(
                            chat,
                            tf(lang, "member.approve_ok", &[&who, &r.amount.to_string()]),
                        )
                        .await?;
                        show_incoming(bot, chat, msg_id, uid, state).await?;
                    }
                    Err(e) => {
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            member_error_text(&e, lang),
                            member_panel_kb(lang),
                        )
                        .await;
                    }
                }
            } else if let Some(req_id) = rest.strip_prefix("req:reject:") {
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                let decided =
                    with_member_session(state, uid, &cancel, |token, cancel| async move {
                        state
                            .tiiezhu
                            .member_respond_request(&token, req_id, "reject", &cancel)
                            .await
                    })
                    .await;
                match decided {
                    Ok(r) => {
                        let who = r
                            .requester_name
                            .clone()
                            .unwrap_or_else(|| r.requester_member_id.to_string());
                        bot.send_message(chat, tf(lang, "member.reject_ok", &[&who]))
                            .await?;
                        show_incoming(bot, chat, msg_id, uid, state).await?;
                    }
                    Err(e) => {
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            member_error_text(&e, lang),
                            member_panel_kb(lang),
                        )
                        .await;
                    }
                }
            } else if let Some(req_id) = rest.strip_prefix("myreq:cancelok:") {
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                let cancelled =
                    with_member_session(state, uid, &cancel, |token, cancel| async move {
                        state
                            .tiiezhu
                            .member_cancel_quota_request(&token, req_id, &cancel)
                            .await
                    })
                    .await;
                match cancelled {
                    Ok(_) => {
                        bot.send_message(chat, t(lang, "member.myreq_cancelled"))
                            .await?;
                        show_my_requests(bot, chat, msg_id, uid, state).await?;
                    }
                    Err(e) => {
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            member_error_text(&e, lang),
                            member_panel_kb(lang),
                        )
                        .await;
                    }
                }
            } else if let Some(req_id) = rest.strip_prefix("myreq:cancel:") {
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                // Ambil nama key + jumlah dari daftar agar konfirmasi jelas.
                let list = with_member_session(state, uid, &cancel, |token, cancel| async move {
                    state
                        .tiiezhu
                        .member_list_quota_requests(&token, &cancel)
                        .await
                })
                .await;
                match list {
                    Ok(list) => {
                        let Some(r) = list.iter().find(|r| r.id == req_id) else {
                            edit_or_send_menu(
                                bot,
                                chat,
                                msg_id,
                                t(lang, "member.myreq_gone").to_string(),
                                member_panel_kb(lang),
                            )
                            .await;
                            return Ok(());
                        };
                        let key = r.key_name.clone().unwrap_or_else(|| r.key_id.clone());
                        let kb = InlineKeyboardMarkup::new(vec![
                            vec![InlineKeyboardButton::callback(
                                t(lang, "member.myreq_cancel_yes"),
                                format!("member:myreq:cancelok:{req_id}"),
                            )],
                            vec![InlineKeyboardButton::callback(
                                t(lang, "common.back_menu"),
                                "member:myreq",
                            )],
                        ]);
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            tf(
                                lang,
                                "member.myreq_cancel_confirm",
                                &[&key, &r.amount.to_string()],
                            ),
                            kb,
                        )
                        .await;
                    }
                    Err(e) => {
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            member_error_text(&e, lang),
                            member_panel_kb(lang),
                        )
                        .await;
                    }
                }
            } else if let Some(key_id) = rest.strip_prefix("keyquota:") {
                answer_callback_safe(bot, q.id.clone(), None, false).await;
                // Ambil nama key dari /v1/members/me agar prompt jelas.
                let me = with_member_session(state, uid, &cancel, |token, cancel| async move {
                    state.tiiezhu.member_me(&token, &cancel).await
                })
                .await;
                match me {
                    Ok(me) => {
                        let Some(k) = me.keys.iter().find(|k| k.id == key_id && !k.revoked) else {
                            edit_or_send_menu(
                                bot,
                                chat,
                                msg_id,
                                t(lang, "member.keyquota_key_gone").to_string(),
                                member_panel_kb(lang),
                            )
                            .await;
                            return Ok(());
                        };
                        state.clear_awaiting(uid);
                        state.set_awaiting(
                            uid,
                            AwaitMode::MemberKeyQuotaAmount(key_id.to_string(), k.name.clone()),
                        );
                        bot.send_message(chat, tf(lang, "member.keyquota_amount", &[&k.name]))
                            .reply_markup(cancel_kb(lang))
                            .await?;
                    }
                    Err(e) => {
                        edit_or_send_menu(
                            bot,
                            chat,
                            msg_id,
                            member_error_text(&e, lang),
                            member_panel_kb(lang),
                        )
                        .await;
                    }
                }
            } else {
                // Callback member tidak dikenal → abaikan defensif.
                answer_callback_safe(bot, q.id.clone(), None, false).await;
            }
        }
    }
    Ok(())
}

fn parse_amount(text: &str) -> Option<u32> {
    let n: u32 = text.trim().parse().ok()?;
    if (1..=100_000).contains(&n) {
        Some(n)
    } else {
        None
    }
}

/// "30" → jatah harian 30 hari; "-" → jatah total tanpa batas waktu.
/// Nilai lain (termasuk angka lain) ditolak — API hanya menerima 30/null.
fn parse_quota_duration(text: &str) -> Option<Option<u32>> {
    match text.trim() {
        "30" => Some(Some(30)),
        "-" => Some(None),
        _ => None,
    }
}

pub async fn handle_member_awaiting_text(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    mode: AwaitMode,
    text: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let cancel = CancellationToken::new();
    match mode {
        AwaitMode::MemberSendTarget => {
            let target = text.trim().to_string();
            if target.is_empty() {
                bot.send_message(chat, t(lang, "member.send_target"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberSendTarget);
                return Ok(());
            }
            state.set_awaiting(uid, AwaitMode::MemberSendAmount(target.clone()));
            bot.send_message(chat, tf(lang, "member.send_amount", &[&target]))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        AwaitMode::MemberSendAmount(target) => {
            let Some(amount) = parse_amount(text) else {
                bot.send_message(chat, t(lang, "member.send_invalid_amount"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberSendAmount(target));
                return Ok(());
            };
            let sent = with_member_session(&state, uid, &cancel, |token, cancel| {
                let state = state.clone();
                let target = target.clone();
                async move {
                    state
                        .tiiezhu
                        .member_send_gift(&token, &target, amount, &cancel)
                        .await
                }
            })
            .await;
            match sent {
                Ok(_) => {
                    bot.send_message(
                        chat,
                        tf(lang, "member.send_ok", &[&amount.to_string(), &target]),
                    )
                    .reply_markup(member_panel_kb(lang))
                    .await?;
                }
                Err(e) => {
                    let text = match classify_member_error(&e) {
                        MemberErrorKind::InsufficientQuota => {
                            tf(lang, "member.send_insufficient", &[&amount.to_string()])
                        }
                        _ => member_error_text(&e, lang),
                    };
                    bot.send_message(chat, text)
                        .reply_markup(member_panel_kb(lang))
                        .await?;
                }
            }
        }
        AwaitMode::MemberRequestTarget => {
            let target = text.trim().to_string();
            if target.is_empty() {
                bot.send_message(chat, t(lang, "member.request_target"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberRequestTarget);
                return Ok(());
            }
            state.set_awaiting(uid, AwaitMode::MemberRequestAmount(target.clone()));
            bot.send_message(chat, tf(lang, "member.request_amount", &[&target]))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        AwaitMode::MemberRequestAmount(target) => {
            let Some(amount) = parse_amount(text) else {
                bot.send_message(chat, t(lang, "member.send_invalid_amount"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberRequestAmount(target));
                return Ok(());
            };
            state.set_awaiting(uid, AwaitMode::MemberRequestNote(target.clone(), amount));
            bot.send_message(chat, tf(lang, "member.request_note", &[&target]))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        AwaitMode::MemberRequestNote(target, amount) => {
            let note = text.trim();
            if note.chars().count() > 200 {
                bot.send_message(chat, tf(lang, "member.request_note", &[&target]))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberRequestNote(target, amount));
                return Ok(());
            }
            let note = if note == "-" { None } else { Some(note) };
            let sent = with_member_session(&state, uid, &cancel, |token, cancel| {
                let state = state.clone();
                let target = target.clone();
                async move {
                    state
                        .tiiezhu
                        .member_request_quota(&token, &target, amount, note, &cancel)
                        .await
                }
            })
            .await;
            match sent {
                Ok(_) => {
                    bot.send_message(
                        chat,
                        tf(lang, "member.request_ok", &[&amount.to_string(), &target]),
                    )
                    .reply_markup(member_panel_kb(lang))
                    .await?;
                }
                Err(e) => {
                    let text = match classify_member_error(&e) {
                        MemberErrorKind::RequestAlreadyPending => {
                            t(lang, "member.request_pending").to_string()
                        }
                        _ => member_error_text(&e, lang),
                    };
                    bot.send_message(chat, text)
                        .reply_markup(member_panel_kb(lang))
                        .await?;
                }
            }
        }
        AwaitMode::MemberKeyQuotaAmount(key_id, key_name) => {
            let Some(amount) = parse_amount(text) else {
                bot.send_message(chat, t(lang, "member.send_invalid_amount"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberKeyQuotaAmount(key_id, key_name));
                return Ok(());
            };
            state.set_awaiting(
                uid,
                AwaitMode::MemberKeyQuotaDuration(key_id, key_name.clone(), amount),
            );
            bot.send_message(
                chat,
                tf(
                    lang,
                    "member.keyquota_duration",
                    &[&key_name, &amount.to_string()],
                ),
            )
            .reply_markup(cancel_kb(lang))
            .await?;
        }
        AwaitMode::MemberKeyQuotaDuration(key_id, key_name, amount) => {
            let Some(duration) = parse_quota_duration(text) else {
                bot.send_message(chat, t(lang, "member.keyquota_duration_invalid"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(
                    uid,
                    AwaitMode::MemberKeyQuotaDuration(key_id, key_name, amount),
                );
                return Ok(());
            };
            state.set_awaiting(
                uid,
                AwaitMode::MemberKeyQuotaNote(key_id, key_name.clone(), amount, duration),
            );
            bot.send_message(chat, tf(lang, "member.keyquota_note", &[&key_name]))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        AwaitMode::MemberKeyQuotaNote(key_id, key_name, amount, duration) => {
            let note = text.trim();
            if note.chars().count() > 200 {
                bot.send_message(chat, tf(lang, "member.keyquota_note", &[&key_name]))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(
                    uid,
                    AwaitMode::MemberKeyQuotaNote(key_id, key_name, amount, duration),
                );
                return Ok(());
            }
            let note = if note == "-" { None } else { Some(note) };
            let sent = with_member_session(&state, uid, &cancel, |token, cancel| {
                let state = state.clone();
                let key_id = key_id.clone();
                async move {
                    state
                        .tiiezhu
                        .member_request_key_quota(&token, &key_id, amount, duration, note, &cancel)
                        .await
                }
            })
            .await;
            match sent {
                Ok(_) => {
                    bot.send_message(
                        chat,
                        tf(
                            lang,
                            "member.keyquota_ok",
                            &[&amount.to_string(), &key_name],
                        ),
                    )
                    .reply_markup(member_panel_kb(lang))
                    .await?;
                }
                Err(e) => {
                    let text = match classify_member_error(&e) {
                        MemberErrorKind::RequestAlreadyPending => {
                            t(lang, "member.keyquota_pending").to_string()
                        }
                        _ => member_error_text(&e, lang),
                    };
                    bot.send_message(chat, text)
                        .reply_markup(member_panel_kb(lang))
                        .await?;
                }
            }
        }
        AwaitMode::MemberRedeemCode => {
            let code = text.trim().to_uppercase();
            if code.is_empty() {
                bot.send_message(chat, t(lang, "member.redeem_code"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberRedeemCode);
                return Ok(());
            }
            let redeemed = with_member_session(&state, uid, &cancel, |token, cancel| {
                let state = state.clone();
                let code = code.clone();
                async move { state.tiiezhu.member_redeem(&token, &code, &cancel).await }
            })
            .await;
            match redeemed {
                Ok(gift) => {
                    bot.send_message(
                        chat,
                        tf(lang, "member.redeem_ok", &[&gift.amount.to_string()]),
                    )
                    .reply_markup(member_panel_kb(lang))
                    .await?;
                }
                Err(e) => {
                    bot.send_message(chat, member_error_text(&e, lang))
                        .reply_markup(member_panel_kb(lang))
                        .await?;
                }
            }
        }
        AwaitMode::MemberBugFeature => {
            let feature = text.trim();
            if !(3..=80).contains(&feature.chars().count()) {
                bot.send_message(chat, t(lang, "member.bug_feature"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberBugFeature);
                return Ok(());
            }
            state.set_awaiting(uid, AwaitMode::MemberBugResult(feature.to_string()));
            bot.send_message(chat, t(lang, "member.bug_result"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        AwaitMode::MemberBugResult(feature) => {
            let result = text.trim();
            if !(3..=500).contains(&result.chars().count()) {
                bot.send_message(chat, t(lang, "member.bug_result"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberBugResult(feature));
                return Ok(());
            }
            state.set_awaiting(uid, AwaitMode::MemberBugDesc(feature, result.to_string()));
            bot.send_message(chat, t(lang, "member.bug_desc"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        AwaitMode::MemberBugDesc(feature, result) => {
            let desc = text.trim();
            if desc.chars().count() > 2000 {
                bot.send_message(chat, t(lang, "member.bug_desc"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, AwaitMode::MemberBugDesc(feature, result));
                return Ok(());
            }
            let desc = if desc == "-" { None } else { Some(desc) };
            let sent = with_member_session(&state, uid, &cancel, |token, cancel| {
                let state = state.clone();
                let feature = feature.clone();
                let result = result.clone();
                async move {
                    state
                        .tiiezhu
                        .member_bug_report(&token, &feature, &result, desc, &cancel)
                        .await
                }
            })
            .await;
            match sent {
                Ok(_) => {
                    bot.send_message(chat, t(lang, "member.bug_ok"))
                        .reply_markup(member_panel_kb(lang))
                        .await?;
                }
                Err(e) => {
                    bot.send_message(chat, member_error_text(&e, lang))
                        .reply_markup(member_panel_kb(lang))
                        .await?;
                }
            }
        }
        AwaitMode::MemberEmailAddress => match normalize_email_input(text) {
            Some(email) => {
                run_email_otp_request(&bot, chat, uid, email, &state).await?;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::MemberEmailAddress);
                bot.send_message(chat, t(lang, "email.err_invalid_email"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
            }
        },
        AwaitMode::MemberEmailOtp(email) => match parse_otp_code(text) {
            Some(code) => {
                run_email_otp_verify(&bot, chat, uid, email, code, &state).await?;
            }
            None => {
                state.set_awaiting(uid, AwaitMode::MemberEmailOtp(email));
                bot.send_message(chat, t(lang, "email.invalid_otp_format"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
            }
        },
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiiezhu::{MemberInfo, MemberKeySummary, QuotaWallet};

    fn sample_me() -> MemberMe {
        MemberMe {
            member: MemberInfo {
                id: 7,
                telegram_user_id: 42,
                username: Some("alice".into()),
                first_name: Some("Alice".into()),
                status: "Aktif".into(),
                created_at_wib: "2026-12-01T10:00:00+07:00".into(),
                last_seen_wib: None,
                blacklist_reason: None,
            },
            keys: vec![MemberKeySummary {
                id: "k1".into(),
                name: "Utama".into(),
                key_prefix: "abc123".into(),
                masked_key: "tz_live_abc123...".into(),
                scopes: vec!["all".into()],
                daily_limit: 50,
                revoked: false,
                created_at_wib: "2026-12-01T10:00:00+07:00".into(),
                last_used_at_wib: None,
                expires_at_wib: None,
                requests_today: 3,
                kind: "Normal".into(),
                quota_mode: "Daily".into(),
                total_limit: None,
                total_used: 0,
            }],
            quota_wallet: QuotaWallet {
                daily_remaining_total: 25,
                gift_friend_remaining: 10,
                gift_owner_remaining: 5,
                gift_total_remaining: 15,
                forecast_hours: Some(12.5),
            },
        }
    }

    #[test]
    fn panel_text_shows_wallet_and_keys() {
        let text = member_panel_text(&sample_me(), Lang::Id);
        assert!(text.contains("@alice"), "{text}");
        assert!(text.contains("40 kuota"), "{text}");
        assert!(text.contains("1 aktif dari 1"), "{text}");
    }

    #[test]
    fn panel_keyboard_has_all_member_buttons() {
        let kb = member_panel_kb(Lang::Id);
        let data: Vec<String> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .filter_map(|b| match &b.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        for want in [
            "member:send",
            "member:request",
            "member:redeem",
            "member:incoming",
            "member:bonus",
            "member:wallet",
            "member:keys",
            "member:bug",
            // v37 no. 162/165.
            "member:myreq",
            "member:logout",
            "member:revoke_all",
        ] {
            assert!(
                data.iter().any(|d| d == want),
                "tombol {want} hilang: {data:?}"
            );
        }
    }

    #[test]
    fn member_callback_data_fits_telegram_64_byte_limit() {
        // ID key/permintaan API adalah UUID (36 karakter).
        let uuid = "123e4567-e89b-12d3-a456-426614174000";
        for data in [
            format!("member:key:view:{uuid}"),
            format!("member:key:hide:{uuid}"),
            format!("member:key:rotate:{uuid}"),
            format!("member:key:rotate_confirm:{uuid}"),
            format!("member:req:approve:{uuid}"),
            format!("member:req:reject:{uuid}"),
            // v37 no. 162/164.
            format!("member:myreq:cancel:{uuid}"),
            format!("member:myreq:cancelok:{uuid}"),
            format!("member:keyquota:{uuid}"),
        ] {
            assert!(
                data.len() <= 64,
                "callback data kepanjangan ({} byte): {data}",
                data.len()
            );
        }
    }

    fn sample_quota_request(status: &str, duration_days: Option<u32>) -> QuotaRequest {
        QuotaRequest {
            id: "123e4567-e89b-12d3-a456-426614174000".into(),
            key_id: "k1".into(),
            member_id: 7,
            amount: 500,
            duration_days,
            note: None,
            status: status.into(),
            created_at_wib: "2026-12-05T02:00:00+07:00".into(),
            decided_at_wib: None,
            decided_by: None,
            key_name: Some("Utama".into()),
            member_name: None,
        }
    }

    #[test]
    fn my_requests_item_shows_key_amount_duration_and_status() {
        let pending =
            format_quota_request_item(Lang::Id, &sample_quota_request("pending", Some(30)));
        assert!(pending.contains("Utama"), "{pending}");
        assert!(pending.contains("500"), "{pending}");
        assert!(pending.contains("harian 30 hari"), "{pending}");
        assert!(pending.contains("Menunggu"), "{pending}");
        let approved = format_quota_request_item(Lang::Id, &sample_quota_request("approved", None));
        assert!(approved.contains("total"), "{approved}");
        assert!(approved.contains("Disetujui"), "{approved}");
        let cancelled =
            format_quota_request_item(Lang::En, &sample_quota_request("cancelled", Some(30)));
        assert!(cancelled.contains("Cancelled"), "{cancelled}");
        let rejected = format_quota_request_item(Lang::En, &sample_quota_request("rejected", None));
        assert!(rejected.contains("Rejected"), "{rejected}");
    }

    #[test]
    fn parse_quota_duration_only_30_or_dash() {
        assert_eq!(parse_quota_duration("30"), Some(Some(30)));
        assert_eq!(parse_quota_duration(" - "), Some(None));
        assert_eq!(parse_quota_duration("7"), None);
        assert_eq!(parse_quota_duration("0"), None);
        assert_eq!(parse_quota_duration(""), None);
        assert_eq!(parse_quota_duration("abc"), None);
    }

    #[test]
    fn parse_amount_bounds() {
        assert_eq!(parse_amount("1"), Some(1));
        assert_eq!(parse_amount("100000"), Some(100_000));
        assert_eq!(parse_amount("0"), None);
        assert_eq!(parse_amount("100001"), None);
        assert_eq!(parse_amount("abc"), None);
        assert_eq!(parse_amount(" 50 "), Some(50));
    }

    #[test]
    fn email_and_otp_parsing() {
        assert_eq!(
            normalize_email_input("  Anggota@Example.COM "),
            Some("anggota@example.com".into())
        );
        assert_eq!(normalize_email_input("bukan-email"), None);
        assert_eq!(normalize_email_input("a@b"), None);
        assert_eq!(normalize_email_input("a@b.c"), None);
        assert_eq!(normalize_email_input("a..b@example.com"), None);
        assert_eq!(normalize_email_input("a b@example.com"), None);

        assert_eq!(parse_otp_code(" 123456 "), Some("123456"));
        assert_eq!(parse_otp_code("12345"), None);
        assert_eq!(parse_otp_code("1234567"), None);
        assert_eq!(parse_otp_code("12a456"), None);

        assert_eq!(
            parse_email_command("", None),
            EmailCommandAction::PromptEmail
        );
        assert_eq!(
            parse_email_command("anggota@example.com", None),
            EmailCommandAction::RequestOtp("anggota@example.com".into())
        );
        assert_eq!(
            parse_email_command("123456", None),
            EmailCommandAction::NoPendingOtp
        );
        assert_eq!(
            parse_email_command("123456", Some("anggota@example.com")),
            EmailCommandAction::VerifyOtp {
                email: "anggota@example.com".into(),
                code: "123456".into(),
            }
        );
        assert_eq!(
            parse_email_command("12345", Some("anggota@example.com")),
            EmailCommandAction::InvalidOtpFormat
        );
        assert_eq!(
            parse_email_command("bukanemail", None),
            EmailCommandAction::InvalidEmail
        );
    }

    #[test]
    fn email_otp_error_formatting_id_and_en() {
        let mk = |status: u16, code: Option<&str>, msg: &str| -> anyhow::Error {
            TiiezhuClientError {
                status,
                code: code.map(str::to_string),
                message: msg.to_string(),
            }
            .into()
        };

        assert_eq!(
            extract_retry_after_secs("Batas tercapai. Coba lagi dalam 180 detik."),
            Some(180)
        );
        assert_eq!(extract_retry_after_secs("Coba lagi nanti."), None);

        for lang in [Lang::Id, Lang::En] {
            let e_email = email_otp_error_text(&mk(400, Some("invalid_email"), "bad"), lang);
            let e_rate_secs = email_otp_error_text(
                &mk(
                    429,
                    Some("email_otp_rate_limited"),
                    "Batas tercapai. Coba lagi dalam 95 detik.",
                ),
                lang,
            );
            let e_rate_plain =
                email_otp_error_text(&mk(429, Some("email_otp_rate_limited"), "limit"), lang);
            let e_send = email_otp_error_text(&mk(502, Some("email_send_failed"), "fail"), lang);
            let e_cfg =
                email_otp_error_text(&mk(503, Some("email_not_configured"), "disabled"), lang);
            let e_otp = email_otp_error_text(&mk(400, Some("invalid_otp"), "wrong 999888"), lang);
            let e_used = email_otp_error_text(&mk(409, Some("email_already_in_use"), "used"), lang);
            let e_401 = email_otp_error_text(&mk(401, None, "expired"), lang);

            assert!(e_rate_secs.contains("95"), "{e_rate_secs}");
            assert!(
                !e_otp.contains("999888"),
                "OTP must never be echoed: {e_otp}"
            );
            for txt in [
                &e_email,
                &e_rate_secs,
                &e_rate_plain,
                &e_send,
                &e_cfg,
                &e_otp,
                &e_used,
                &e_401,
            ] {
                assert!(!txt.is_empty());
                assert!(!txt.to_ascii_lowercase().contains("resend"));
            }
        }
        assert_ne!(
            email_otp_error_text(&mk(400, Some("invalid_otp"), ""), Lang::Id),
            email_otp_error_text(&mk(400, Some("invalid_otp"), ""), Lang::En)
        );
    }
}
