//! Alur sosial v29: minta/kirim kuota, redeem, lapor bug, panel owner,
//! blacklist, dan pesan kuota habis. Teks ringkas Bahasa Indonesia,
//! tanpa nama penyedia. DM gagal (user memblokir bot) tidak pernah crash.

use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId};

use crate::i18n::{t, tf, Lang};
use crate::social::{self, AutoBlacklistAlert, RedeemOutcome, RequestTarget};
use crate::{answer_callback_safe, edit_or_send_menu, AppState};

/// Pesan generik untuk pengguna yang di-blacklist (jangan bocorkan alasan).
pub fn blacklisted_notice(lang: Lang) -> &'static str {
    t(lang, "common.blacklisted")
}

const CANCEL_ROW: &str = "menu:main";

fn cancel_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        t(lang, "common.cancel"),
        CANCEL_ROW,
    )]])
}

/// Nama status laporan bug dalam bahasa user (bukan Debug enum).
fn report_status_name(lang: Lang, status: social::ReportStatus) -> &'static str {
    match status {
        social::ReportStatus::Baru => t(lang, "social.report_new"),
        social::ReportStatus::Diproses => t(lang, "social.report_progress"),
        social::ReportStatus::Selesai => t(lang, "social.report_done"),
    }
}

/// Keyboard /status: minta/kirim/redeem/lapor + refresh + menu (+ owner bila admin).
pub fn social_status_kb(lang: Lang, is_admin: bool) -> InlineKeyboardMarkup {
    let mut rows = vec![
        vec![
            InlineKeyboardButton::callback(t(lang, "social.btn_minta"), "soc:minta"),
            InlineKeyboardButton::callback(t(lang, "social.btn_kirim"), "soc:kirim"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "social.btn_redeem"), "soc:redeem"),
            InlineKeyboardButton::callback(t(lang, "social.btn_lapor"), "soc:lapor"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "social.btn_refresh"), "menu:status"),
            InlineKeyboardButton::callback(t(lang, "common.back_menu"), "menu:main"),
        ],
    ];
    if is_admin {
        rows.push(vec![InlineKeyboardButton::callback(
            t(lang, "social.btn_owner"),
            "soc:owner",
        )]);
    }
    InlineKeyboardMarkup::new(rows)
}

/// Keyboard pesan "jatah harian habis": Guest → minta/daftar, Member → minta/donasi.
pub fn exhausted_kb(lang: Lang, is_member: bool) -> InlineKeyboardMarkup {
    let mut rows = vec![vec![InlineKeyboardButton::callback(
        t(lang, "social.exh_ask"),
        "soc:exh:minta",
    )]];
    if is_member {
        rows[0].push(InlineKeyboardButton::callback(
            t(lang, "social.exh_donate"),
            "soc:exh:donasi",
        ));
    } else {
        rows[0].push(InlineKeyboardButton::callback(
            t(lang, "social.exh_daftar"),
            "soc:exh:daftar",
        ));
    }
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "common.back_menu"),
        "menu:main",
    )]);
    InlineKeyboardMarkup::new(rows)
}

pub fn exhausted_text(lang: Lang, limit: u32, is_member: bool) -> String {
    let base = tf(lang, "social.exhausted_base", &[&limit.to_string()]);
    let suffix = if is_member {
        t(lang, "social.exhausted_member")
    } else {
        t(lang, "social.exhausted_guest")
    };
    format!("{base}\n\n{suffix}")
}

/// Pilihan "minta ke siapa".
pub fn minta_picker_kb(lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(t(lang, "social.minta_owner_btn"), "soc:minta:owner"),
            InlineKeyboardButton::callback(t(lang, "social.minta_friend_btn"), "soc:minta:friend"),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "common.back_menu"),
            "menu:main",
        )],
    ])
}

pub fn minta_picker_text(lang: Lang) -> String {
    t(lang, "social.minta_picker_text").to_string()
}

/// Label aman untuk ditampilkan (nama/username dibersihkan dari karakter aneh).
fn safe_label(store: &social::SocialStore, uid: u64) -> String {
    let raw = store.format_user_label(uid);
    social::sanitize_plain_text(&raw, 64, true)
}

async fn dm_user(bot: &Bot, uid: u64, text: String, kb: Option<InlineKeyboardMarkup>) -> bool {
    let mut req = bot.send_message(ChatId(uid as i64), text);
    if let Some(markup) = kb {
        req = req.reply_markup(markup);
    }
    req.await.is_ok()
}

async fn dm_admins(
    bot: &Bot,
    state: &Arc<AppState>,
    text: String,
    kb: Option<InlineKeyboardMarkup>,
) {
    let admins: Vec<u64> = state.config.allowed_user_ids.iter().copied().collect();
    for id in admins {
        let mut req = bot.send_message(ChatId(id as i64), text.clone());
        if let Some(ref markup) = kb {
            req = req.reply_markup(markup.clone());
        }
        if req.await.is_err() {
            tracing::warn!(admin_id = id, "gagal mengirim DM owner");
        }
    }
}

async fn notify_auto_blacklist(
    bot: &Bot,
    state: &Arc<AppState>,
    alert: &AutoBlacklistAlert,
    lang: Lang,
) {
    let ids = alert
        .blacklisted_ids
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    dm_admins(
        bot,
        state,
        tf(lang, "social.antiblacklist_dm", &[&ids, &alert.reason]),
        None,
    )
    .await;
}

/// Apakah mode awaiting ini milik alur sosial.
pub fn is_social_mode(mode: &crate::AwaitMode) -> bool {
    matches!(
        mode,
        crate::AwaitMode::MintaFriendTarget
            | crate::AwaitMode::MintaReasonOwner
            | crate::AwaitMode::MintaReasonFriend(_)
            | crate::AwaitMode::KirimTarget
            | crate::AwaitMode::KirimAmount(_)
            | crate::AwaitMode::OwnerSendTarget
            | crate::AwaitMode::OwnerSendAmount(_)
            | crate::AwaitMode::LaporFeature
            | crate::AwaitMode::LaporResult
            | crate::AwaitMode::OwnerCodeCustom
            | crate::AwaitMode::OwnerBlacklistTarget
            | crate::AwaitMode::RedeemCode
    )
}

// ---------------------------------------------------------------------------
// Perintah: /minta, /redeem, /lapor
// ---------------------------------------------------------------------------

pub async fn cmd_minta(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    bot.send_message(chat, minta_picker_text(lang))
        .reply_markup(minta_picker_kb(lang))
        .await?;
    Ok(())
}

pub async fn cmd_redeem(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    code_arg: Option<&str>,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    match code_arg {
        Some(code) if !code.trim().is_empty() => {
            do_redeem(&bot, chat, uid, code, &state, lang).await;
            Ok(())
        }
        _ => {
            state.set_awaiting(uid, crate::AwaitMode::RedeemCode);
            bot.send_message(chat, t(lang, "prompt.redeem_code"))
                .reply_markup(cancel_kb(lang))
                .await?;
            Ok(())
        }
    }
}

pub async fn cmd_lapor(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    state.set_awaiting(uid, crate::AwaitMode::LaporFeature);
    bot.send_message(chat, t(lang, "prompt.lapor_feature"))
        .reply_markup(cancel_kb(lang))
        .await?;
    Ok(())
}

/// v31 no. 51: /mydata — tampilkan data lokal bot tentang user.
pub fn mydata_text(uid: u64, store: &social::SocialStore, lang: Lang) -> String {
    match store.user(uid) {
        None => t(lang, "mydata.none").to_string(),
        Some(u) => {
            let (gift_friend, gift_owner) = store.gift_balances(uid);
            let status = if u.is_member {
                t(lang, "mydata.member")
            } else {
                t(lang, "mydata.guest")
            };
            let lang_name = if u.lang == "en" {
                "English"
            } else {
                "Indonesia"
            };
            tf(
                lang,
                "mydata.text",
                &[
                    &uid.to_string(),
                    &u.username.clone().unwrap_or_else(|| "-".to_string()),
                    &social::format_wib_timestamp(u.first_seen),
                    status,
                    lang_name,
                    &gift_friend.to_string(),
                    &gift_owner.to_string(),
                    &u.completed_jobs.to_string(),
                    &u.redeemed_codes.len().to_string(),
                    &store.user_request_count(uid).to_string(),
                    &store.user_report_count(uid).to_string(),
                ],
            )
        }
    }
}

pub async fn cmd_mydata(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let text = {
        let store = crate::lock_or_recover(&state.social);
        mydata_text(uid, &store, lang)
    };
    bot.send_message(chat, text)
        .reply_markup(cancel_kb(lang))
        .await?;
    Ok(())
}

/// v31 no. 51: /deletedata — minta konfirmasi dua langkah.
pub async fn cmd_deletedata(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    if crate::lock_or_recover(&state.social).is_blacklisted(uid) {
        bot.send_message(chat, blacklisted_notice(lang)).await?;
        return Ok(());
    }
    let kb = InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(t(lang, "deldata.yes"), "soc:deldata:yes"),
        InlineKeyboardButton::callback(t(lang, "deldata.no"), "soc:deldata:no"),
    ]]);
    bot.send_message(chat, t(lang, "deldata.confirm"))
        .reply_markup(kb)
        .await?;
    Ok(())
}

/// v31 no. 51: eksekusi hapus data (dari tombol konfirmasi).
pub async fn do_delete_data(
    bot: &Bot,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let deleted = {
        let mut store = crate::lock_or_recover(&state.social);
        let ok = store.delete_user(uid);
        if ok {
            let _ = store.save();
        }
        ok
    };
    let text = if deleted {
        t(lang, "deldata.done")
    } else {
        t(lang, "deldata.empty")
    };
    edit_or_send_menu(bot, chat, msg_id, text.to_string(), cancel_kb(lang)).await;
    Ok(())
}

/// Jalankan redeem (dipakai perintah & awaiting). Pesan sukses/gagal dikirim ke user.
async fn do_redeem(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    raw_code: &str,
    state: &Arc<AppState>,
    lang: Lang,
) {
    let outcome = {
        let mut store = crate::lock_or_recover(&state.social);
        store.redeem_code(
            uid,
            raw_code,
            state.config.is_admin(uid),
            social::now_unix(),
            lang,
        )
    };
    match outcome {
        RedeemOutcome::Success {
            amount,
            new_gift_owner,
            alert,
            ..
        } => {
            let (f, _) = crate::lock_or_recover(&state.social).gift_balances(uid);
            let _ = bot
                .send_message(
                    chat,
                    tf(
                        lang,
                        "social.redeem_ok",
                        &[
                            &amount.to_string(),
                            &f.to_string(),
                            &new_gift_owner.to_string(),
                        ],
                    ),
                )
                .await;
            if let Some(alert) = alert {
                notify_auto_blacklist(bot, state, &alert, lang).await;
            }
        }
        RedeemOutcome::Failed { message, alert } => {
            // v70 audit: log hanya panjang kode, bukan prefix (kode pendek
            // bisa terbaca utuh dari prefix).
            let (_prefix, len) = social::code_log_hint(raw_code);
            tracing::warn!(user_id = uid, code_len = len, "redeem gagal");
            let _ = bot.send_message(chat, format!("❌ {message}")).await;
            if let Some(alert) = alert {
                notify_auto_blacklist(bot, state, &alert, lang).await;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Langkah teks (AwaitMode sosial)
// ---------------------------------------------------------------------------

pub async fn handle_awaiting_text(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    mode: crate::AwaitMode,
    text: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let now = social::now_unix();
    match mode {
        crate::AwaitMode::RedeemCode => {
            do_redeem(&bot, chat, uid, text, &state, lang).await;
        }
        crate::AwaitMode::MintaFriendTarget => {
            let found = {
                let store = crate::lock_or_recover(&state.social);
                store
                    .find_user(text)
                    .map(|u| (u.id, safe_label(&store, u.id)))
            };
            match found {
                Some((fid, label)) => {
                    state.set_awaiting(uid, crate::AwaitMode::MintaReasonFriend(fid));
                    bot.send_message(chat, tf(lang, "social.minta_reason_friend", &[&label]))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                }
                None => {
                    bot.send_message(chat, t(lang, "common.user_not_found"))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                }
            }
        }
        crate::AwaitMode::MintaReasonOwner => {
            send_quota_request(&bot, chat, uid, RequestTarget::Owner, text, &state, lang).await;
        }
        crate::AwaitMode::MintaReasonFriend(fid) => {
            send_quota_request(
                &bot,
                chat,
                uid,
                RequestTarget::Friend(fid),
                text,
                &state,
                lang,
            )
            .await;
        }
        crate::AwaitMode::KirimTarget => {
            let found = {
                let store = crate::lock_or_recover(&state.social);
                store
                    .find_user(text)
                    .map(|u| (u.id, safe_label(&store, u.id)))
            };
            match found {
                Some((to, label)) => {
                    state.set_awaiting(uid, crate::AwaitMode::KirimAmount(to));
                    let (f, o) = crate::lock_or_recover(&state.social).gift_balances(uid);
                    bot.send_message(
                        chat,
                        tf(
                            lang,
                            "social.kirim_prompt",
                            &[&label, &f.to_string(), &o.to_string()],
                        ),
                    )
                    .reply_markup(cancel_kb(lang))
                    .await?;
                }
                None => {
                    bot.send_message(chat, t(lang, "common.user_not_found"))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                }
            }
        }
        crate::AwaitMode::KirimAmount(to) => {
            let amount: u32 = match text.trim().parse() {
                Ok(n) => n,
                Err(_) => {
                    bot.send_message(chat, t(lang, "social.kirim_invalid"))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                    state.set_awaiting(uid, crate::AwaitMode::KirimAmount(to));
                    return Ok(());
                }
            };
            let res = {
                let mut store = crate::lock_or_recover(&state.social);
                store.transfer_gift_from_user(uid, to, amount, now, lang)
            };
            match res {
                Ok((sender_rem, _)) => {
                    let (label, _) = {
                        let store = crate::lock_or_recover(&state.social);
                        (safe_label(&store, to), store.gift_balances(to))
                    };
                    bot.send_message(
                        chat,
                        tf(
                            lang,
                            "social.kirim_sent",
                            &[&amount.to_string(), &label, &sender_rem.to_string()],
                        ),
                    )
                    .await?;
                    let rlang = state.lang(to);
                    let sender_label = safe_label(&crate::lock_or_recover(&state.social), uid);
                    dm_user(
                        &bot,
                        to,
                        tf(
                            rlang,
                            "social.kirim_received",
                            &[&amount.to_string(), &sender_label],
                        ),
                        None,
                    )
                    .await;
                }
                Err(e) => {
                    bot.send_message(chat, format!("❌ {e}"))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                    state.set_awaiting(uid, crate::AwaitMode::KirimAmount(to));
                }
            }
        }
        crate::AwaitMode::OwnerSendTarget => {
            let found = {
                let store = crate::lock_or_recover(&state.social);
                store
                    .find_user(text)
                    .map(|u| (u.id, safe_label(&store, u.id)))
            };
            match found {
                Some((to, label)) => {
                    state.set_awaiting(uid, crate::AwaitMode::OwnerSendAmount(to));
                    bot.send_message(chat, tf(lang, "social.owner_send_prompt", &[&label]))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                }
                None => {
                    bot.send_message(chat, t(lang, "common.user_not_found"))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                }
            }
        }
        crate::AwaitMode::OwnerSendAmount(to) => {
            let amount: u32 = match text.trim().parse() {
                Ok(n) => n,
                Err(_) => {
                    bot.send_message(chat, t(lang, "social.owner_send_invalid"))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                    state.set_awaiting(uid, crate::AwaitMode::OwnerSendAmount(to));
                    return Ok(());
                }
            };
            let res = {
                let mut store = crate::lock_or_recover(&state.social);
                store.grant_from_owner(to, amount, now, lang)
            };
            match res {
                Ok(_) => {
                    let label = safe_label(&crate::lock_or_recover(&state.social), to);
                    bot.send_message(
                        chat,
                        tf(lang, "social.owner_sent", &[&amount.to_string(), &label]),
                    )
                    .await?;
                    let rlang = state.lang(to);
                    dm_user(
                        &bot,
                        to,
                        tf(rlang, "social.owner_received", &[&amount.to_string()]),
                        None,
                    )
                    .await;
                }
                Err(e) => {
                    bot.send_message(chat, format!("❌ {e}"))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                    state.set_awaiting(uid, crate::AwaitMode::OwnerSendAmount(to));
                }
            }
        }
        crate::AwaitMode::LaporFeature => {
            let feature = social::sanitize_plain_text(text, social::MAX_BUG_FEATURE_CHARS, true);
            if feature.is_empty() {
                bot.send_message(chat, t(lang, "social.lapor_feature_empty"))
                    .reply_markup(cancel_kb(lang))
                    .await?;
                state.set_awaiting(uid, crate::AwaitMode::LaporFeature);
                return Ok(());
            }
            {
                let mut drafts = crate::lock_or_recover(&state.social_drafts);
                drafts.insert(uid, feature.clone());
            }
            state.set_awaiting(uid, crate::AwaitMode::LaporResult);
            bot.send_message(chat, tf(lang, "social.lapor_result_prompt", &[&feature]))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        crate::AwaitMode::LaporResult => {
            let feature = {
                let mut drafts = crate::lock_or_recover(&state.social_drafts);
                drafts.remove(&uid)
            };
            let Some(feature) = feature else {
                bot.send_message(chat, t(lang, "social.lapor_session_ended"))
                    .await?;
                return Ok(());
            };
            let res = {
                let mut store = crate::lock_or_recover(&state.social);
                store.create_bug_report(uid, &feature, text, now, lang)
            };
            match res {
                Ok(rep) => {
                    let label = safe_label(&crate::lock_or_recover(&state.social), uid);
                    bot.send_message(chat, tf(lang, "social.lapor_sent", &[&rep.id.to_string()]))
                        .await?;
                    dm_admins(
                        &bot,
                        &state,
                        tf(
                            lang,
                            "social.lapor_dm",
                            &[
                                &rep.id.to_string(),
                                &label,
                                &uid.to_string(),
                                &social::format_wib_timestamp(rep.created_at),
                                &rep.feature,
                                &rep.result,
                            ],
                        ),
                        None,
                    )
                    .await;
                }
                Err(e) => {
                    bot.send_message(chat, format!("❌ {e}")).await?;
                }
            }
        }
        crate::AwaitMode::OwnerCodeCustom => {
            match social::validate_custom_redeem_code(text, lang) {
                Ok(code) => {
                    let kb = amount_kb(&code, lang);
                    bot.send_message(chat, tf(lang, "social.code_custom_pick", &[&code]))
                        .reply_markup(kb)
                        .await?;
                }
                Err(e) => {
                    bot.send_message(chat, tf(lang, "social.code_custom_invalid", &[&e]))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                    state.set_awaiting(uid, crate::AwaitMode::OwnerCodeCustom);
                }
            }
        }
        crate::AwaitMode::OwnerBlacklistTarget => {
            let found = {
                let store = crate::lock_or_recover(&state.social);
                store
                    .find_user(text)
                    .map(|u| (u.id, safe_label(&store, u.id)))
            };
            match found {
                Some((target, label)) => {
                    let kb = InlineKeyboardMarkup::new(vec![
                        vec![InlineKeyboardButton::callback(
                            t(lang, "social.blacklist_yes"),
                            format!("soc:own:bl:yes:{target}"),
                        )],
                        vec![InlineKeyboardButton::callback(
                            t(lang, "common.cancel"),
                            "soc:own:blacklist",
                        )],
                    ]);
                    bot.send_message(
                        chat,
                        tf(
                            lang,
                            "social.blacklist_confirm",
                            &[&label, &target.to_string()],
                        ),
                    )
                    .reply_markup(kb)
                    .await?;
                }
                None => {
                    bot.send_message(chat, t(lang, "common.user_not_found"))
                        .reply_markup(cancel_kb(lang))
                        .await?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Simpan permintaan kuota + kirim DM ke owner/teman beserta tombol respons.
async fn send_quota_request(
    bot: &Bot,
    chat: ChatId,
    uid: u64,
    target: RequestTarget,
    reason: &str,
    state: &Arc<AppState>,
    lang: Lang,
) {
    let now = social::now_unix();
    let res = {
        let mut store = crate::lock_or_recover(&state.social);
        store.create_quota_request(uid, target, reason, now, lang)
    };
    let req = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = bot.send_message(chat, format!("❌ {e}")).await;
            return;
        }
    };
    let label = safe_label(&crate::lock_or_recover(&state.social), uid);
    let dm_text = tf(
        lang,
        "social.request_dm",
        &[
            &req.id.to_string(),
            &label,
            &uid.to_string(),
            &social::format_wib_timestamp(req.created_at),
            &req.reason,
        ],
    );
    let kb = InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(
            t(lang, "social.req_send5"),
            format!("soc:req:ok:{}:5", req.id),
        ),
        InlineKeyboardButton::callback(
            t(lang, "social.req_send10"),
            format!("soc:req:ok:{}:10", req.id),
        ),
        InlineKeyboardButton::callback(
            t(lang, "social.req_decline"),
            format!("soc:req:no:{}", req.id),
        ),
    ]]);
    let delivered = match target {
        RequestTarget::Owner => {
            dm_admins(bot, state, dm_text, Some(kb)).await;
            true
        }
        RequestTarget::Friend(fid) => dm_user(bot, fid, dm_text, Some(kb)).await,
    };
    if delivered {
        let _ = bot
            .send_message(
                chat,
                tf(lang, "social.request_sent", &[&req.id.to_string()]),
            )
            .await;
    } else {
        let _ = bot
            .send_message(chat, t(lang, "social.request_not_delivered"))
            .await;
    }
}

fn amount_kb(code: &str, lang: Lang) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback("5", format!("soc:own:amt:{code}:5")),
            InlineKeyboardButton::callback("10", format!("soc:own:amt:{code}:10")),
            InlineKeyboardButton::callback("25", format!("soc:own:amt:{code}:25")),
        ],
        vec![
            InlineKeyboardButton::callback("50", format!("soc:own:amt:{code}:50")),
            InlineKeyboardButton::callback("100", format!("soc:own:amt:{code}:100")),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "social.btn_owner"),
            "soc:owner",
        )],
    ])
}

// ---------------------------------------------------------------------------
// Callback sosial (prefix "soc:")
// ---------------------------------------------------------------------------

fn owner_panel_text(lang: Lang, state: &Arc<AppState>) -> String {
    let (users, new_reports, blacklisted) = crate::lock_or_recover(&state.social).summary_counts();
    tf(
        lang,
        "social.owner_panel_text",
        &[
            &users.to_string(),
            &new_reports.to_string(),
            &blacklisted.to_string(),
        ],
    )
}

fn owner_panel_kb(lang: Lang, new_reports: usize) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(t(lang, "social.owner_btn_create_code"), "soc:own:code"),
            InlineKeyboardButton::callback(t(lang, "social.owner_btn_codes"), "soc:own:codes"),
        ],
        vec![
            InlineKeyboardButton::callback(t(lang, "social.owner_btn_send"), "soc:own:send"),
            InlineKeyboardButton::callback(
                tf(
                    lang,
                    "social.owner_btn_reports",
                    &[&new_reports.to_string()],
                ),
                "soc:own:reports",
            ),
        ],
        vec![InlineKeyboardButton::callback(
            t(lang, "social.owner_btn_blacklist"),
            "soc:own:blacklist",
        )],
        vec![InlineKeyboardButton::callback(
            t(lang, "common.back_menu"),
            "menu:main",
        )],
    ])
}

fn reports_list_text(lang: Lang, state: &Arc<AppState>) -> String {
    let store = crate::lock_or_recover(&state.social);
    let list = store.list_bug_reports(10);
    if list.is_empty() {
        return t(lang, "social.reports_empty").to_string();
    }
    let mut out = t(lang, "social.reports_title").to_string();
    for r in list {
        let label = safe_label(&store, r.reporter_id);
        out.push_str(&tf(
            lang,
            "social.report_item",
            &[
                &r.id.to_string(),
                &r.feature,
                report_status_name(lang, r.status),
                &label,
                &social::sanitize_plain_text(&r.result, 200, true),
            ],
        ));
    }
    out
}

fn reports_list_kb(lang: Lang, state: &Arc<AppState>) -> InlineKeyboardMarkup {
    let store = crate::lock_or_recover(&state.social);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = store
        .list_bug_reports(10)
        .iter()
        .map(|r| {
            vec![
                InlineKeyboardButton::callback(
                    tf(lang, "social.report_btn_progress", &[&r.id.to_string()]),
                    format!("soc:rep:{}:1", r.id),
                ),
                InlineKeyboardButton::callback(
                    tf(lang, "social.report_btn_done", &[&r.id.to_string()]),
                    format!("soc:rep:{}:2", r.id),
                ),
            ]
        })
        .collect();
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "social.btn_owner"),
        "soc:owner",
    )]);
    InlineKeyboardMarkup::new(rows)
}

fn codes_list_text(lang: Lang, state: &Arc<AppState>, now: u64) -> String {
    let store = crate::lock_or_recover(&state.social);
    let list = store.list_active_codes(now, 20);
    if list.is_empty() {
        return t(lang, "social.codes_empty").to_string();
    }
    let mut out = t(lang, "social.codes_title").to_string();
    for c in list {
        let used = c.redeemed_by.len();
        let max = c.max_recipients.map_or_else(
            || t(lang, "social.unlimited").to_string(),
            |m| tf(lang, "social.max_recipients", &[&m.to_string()]),
        );
        let exp = c.expires_at.map_or_else(
            || t(lang, "social.unlimited").to_string(),
            social::format_wib_timestamp,
        );
        out.push_str(&tf(
            lang,
            "social.code_item",
            &[
                // v36: daftar hanya menampilkan petunjuk (bukan kode utuh).
                &c.code_hint,
                &c.amount.to_string(),
                &used.to_string(),
                &max,
                &exp,
            ],
        ));
    }
    out
}

fn codes_list_kb(lang: Lang, state: &Arc<AppState>, now: u64) -> InlineKeyboardMarkup {
    let store = crate::lock_or_recover(&state.social);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = store
        .list_active_codes(now, 20)
        .iter()
        .map(|c| {
            // v36: callback membawa 16 hex awal hash (≤64 byte), bukan kode.
            let token: String = c.code.chars().take(16).collect();
            vec![InlineKeyboardButton::callback(
                tf(lang, "social.code_revoke_btn", &[&c.code_hint]),
                format!("soc:own:revoke:{token}"),
            )]
        })
        .collect();
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "social.btn_owner"),
        "soc:owner",
    )]);
    InlineKeyboardMarkup::new(rows)
}

fn blacklist_text(lang: Lang, state: &Arc<AppState>) -> String {
    let store = crate::lock_or_recover(&state.social);
    let list = store.list_blacklisted(20);
    if list.is_empty() {
        return t(lang, "social.blacklist_empty").to_string();
    }
    let mut out = t(lang, "social.blacklist_title").to_string();
    for u in list {
        let label = safe_label(&store, u.id);
        let reason = u
            .blacklist_reason
            .as_deref()
            .map_or_else(String::new, |r| format!(" — {r}"));
        out.push_str(&tf(
            lang,
            "social.blacklist_item",
            &[&label, &u.id.to_string(), &reason],
        ));
    }
    out
}

fn blacklist_kb(lang: Lang, state: &Arc<AppState>) -> InlineKeyboardMarkup {
    let store = crate::lock_or_recover(&state.social);
    let mut rows: Vec<Vec<InlineKeyboardButton>> = store
        .list_blacklisted(20)
        .iter()
        .map(|u| {
            vec![InlineKeyboardButton::callback(
                tf(
                    lang,
                    "social.blacklist_unblock_btn",
                    &[u.username.as_deref().unwrap_or("ID")],
                ),
                format!("soc:own:unbl:{}", u.id),
            )]
        })
        .collect();
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "social.blacklist_add_btn"),
        "soc:own:bl:add",
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        t(lang, "social.btn_owner"),
        "soc:owner",
    )]);
    InlineKeyboardMarkup::new(rows)
}

async fn show_owner_panel(
    bot: &Bot,
    chat: ChatId,
    msg_id: MessageId,
    state: &Arc<AppState>,
    lang: Lang,
) {
    let new_reports = crate::lock_or_recover(&state.social).summary_counts().1;
    edit_or_send_menu(
        bot,
        chat,
        msg_id,
        owner_panel_text(lang, state),
        owner_panel_kb(lang, new_reports),
    )
    .await;
}

pub async fn handle_social_callback(
    bot: Bot,
    q: &CallbackQuery,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    rest: &str,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    let lang = state.lang(uid);
    let is_admin = state.config.is_admin(uid);
    let parts: Vec<&str> = rest.split(':').collect();
    // v31: Member API memakai Panel Anggota — alur lokal v29 hanya untuk Guest.
    // (Kode FT- lama tetap bisa ditukar lokal lewat /redeem FT-...; lihat main.rs.)
    if crate::lock_or_recover(&state.social).is_member(uid)
        && matches!(
            parts.first(),
            Some(&"minta") | Some(&"kirim") | Some(&"redeem") | Some(&"lapor")
        )
    {
        answer_callback_safe(&bot, q.id.clone(), None, false).await;
        edit_or_send_menu(
            &bot,
            chat,
            msg_id,
            t(lang, "member.moved_to_panel").to_string(),
            crate::member_ui::member_redirect_kb(lang),
        )
        .await;
        return Ok(());
    }
    match parts.as_slice() {
        ["minta"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                minta_picker_text(lang),
                minta_picker_kb(lang),
            )
            .await;
        }
        ["minta", "owner"] => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, crate::AwaitMode::MintaReasonOwner);
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "social.minta_reason_owner_full"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        ["minta", "friend"] => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, crate::AwaitMode::MintaFriendTarget);
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "prompt.minta_friend_target"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        ["kirim"] => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, crate::AwaitMode::KirimTarget);
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "prompt.kirim_target"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        ["redeem"] => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, crate::AwaitMode::RedeemCode);
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "prompt.redeem_code"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        ["lapor"] => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, crate::AwaitMode::LaporFeature);
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            bot.send_message(chat, t(lang, "prompt.lapor_feature"))
                .reply_markup(cancel_kb(lang))
                .await?;
        }
        // v31 no. 51: konfirmasi hapus data.
        ["deldata", "yes"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            do_delete_data(&bot, chat, msg_id, uid, state.clone()).await?;
        }
        ["deldata", "no"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                t(lang, "deldata.cancelled").to_string(),
                cancel_kb(lang),
            )
            .await;
        }
        ["exh", "minta"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                minta_picker_text(lang),
                minta_picker_kb(lang),
            )
            .await;
        }
        ["exh", "daftar"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let url =
                crate::tool_handlers::member_dashboard_url(state.config.tiiezhu_api_url.as_deref());
            let mut rows = vec![vec![InlineKeyboardButton::callback(
                t(lang, "common.back_menu"),
                "menu:main",
            )]];
            if let Ok(u) = reqwest::Url::parse(&url) {
                rows.insert(
                    0,
                    vec![InlineKeyboardButton::url(t(lang, "social.daftar_open"), u)],
                );
            }
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                t(lang, "social.daftar_member").to_string(),
                InlineKeyboardMarkup::new(rows),
            )
            .await;
        }
        ["exh", "donasi"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            match &state.config.owner_username {
                Some(username) => {
                    let mut rows = vec![vec![InlineKeyboardButton::callback(
                        t(lang, "common.back_menu"),
                        "menu:main",
                    )]];
                    if let Ok(u) = reqwest::Url::parse(&format!("https://t.me/{username}")) {
                        rows.insert(
                            0,
                            vec![InlineKeyboardButton::url(
                                t(lang, "social.donate_chat_owner"),
                                u,
                            )],
                        );
                    }
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        t(lang, "social.donate_with_username").to_string(),
                        InlineKeyboardMarkup::new(rows),
                    )
                    .await;
                }
                None => {
                    let label = safe_label(&crate::lock_or_recover(&state.social), uid);
                    dm_admins(
                        &bot,
                        &state,
                        tf(lang, "social.donate_dm_admin", &[&label, &uid.to_string()]),
                        None,
                    )
                    .await;
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        t(lang, "social.donate_no_username").to_string(),
                        InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                            t(lang, "common.back_menu"),
                            "menu:main",
                        )]]),
                    )
                    .await;
                }
            }
        }
        ["owner"] | ["own", ..] => {
            if !is_admin {
                answer_callback_safe(
                    &bot,
                    q.id.clone(),
                    Some(t(lang, "common.feature_unavailable")),
                    false,
                )
                .await;
                return Ok(());
            }
            handle_owner_callback(bot, q, chat, msg_id, uid, parts.as_slice(), &state, lang).await;
        }
        ["req", "ok", id, amount] => {
            handle_req_ok(&bot, q, chat, msg_id, uid, id, amount, &state).await;
        }
        ["req", "no", id] => {
            handle_req_no(&bot, q, chat, msg_id, uid, id, &state).await;
        }
        ["rep", id, s] => {
            let status = match *s {
                "1" => social::ReportStatus::Diproses,
                "2" => social::ReportStatus::Selesai,
                _ => {
                    answer_callback_safe(
                        &bot,
                        q.id.clone(),
                        Some(t(lang, "common.invalid_action")),
                        false,
                    )
                    .await;
                    return Ok(());
                }
            };
            if !is_admin {
                answer_callback_safe(
                    &bot,
                    q.id.clone(),
                    Some(t(lang, "common.feature_unavailable")),
                    false,
                )
                .await;
                return Ok(());
            }
            let rid: u64 = id.parse().unwrap_or(0);
            let updated = {
                let mut store = crate::lock_or_recover(&state.social);
                store.update_bug_report_status(rid, status)
            };
            match updated {
                Some(rep) => {
                    answer_callback_safe(
                        &bot,
                        q.id.clone(),
                        Some(t(lang, "social.rep_updated")),
                        false,
                    )
                    .await;
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        reports_list_text(lang, &state),
                        reports_list_kb(lang, &state),
                    )
                    .await;
                    let rlang = state.lang(rep.reporter_id);
                    dm_user(
                        &bot,
                        rep.reporter_id,
                        tf(
                            rlang,
                            "social.rep_status_dm",
                            &[
                                &rep.id.to_string(),
                                &rep.feature,
                                report_status_name(rlang, rep.status),
                            ],
                        ),
                        None,
                    )
                    .await;
                }
                None => {
                    answer_callback_safe(
                        &bot,
                        q.id.clone(),
                        Some(t(lang, "social.rep_not_found")),
                        false,
                    )
                    .await;
                }
            }
        }
        _ => {
            answer_callback_safe(
                &bot,
                q.id.clone(),
                Some(crate::unknown_callback_notice(lang)),
                true,
            )
            .await;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // 8 param: konteks handler + lang (wajib i18n)
async fn handle_owner_callback(
    bot: Bot,
    q: &CallbackQuery,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    parts: &[&str],
    state: &Arc<AppState>,
    lang: Lang,
) {
    let now = social::now_unix();
    match parts {
        ["owner"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            show_owner_panel(&bot, chat, msg_id, state, lang).await;
        }
        ["own", "code"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let kb = InlineKeyboardMarkup::new(vec![
                vec![
                    InlineKeyboardButton::callback(
                        t(lang, "social.owner_code_rand_btn"),
                        "soc:own:code:rand",
                    ),
                    InlineKeyboardButton::callback(
                        t(lang, "social.owner_code_custom_btn"),
                        "soc:own:code:custom",
                    ),
                ],
                vec![InlineKeyboardButton::callback(
                    t(lang, "social.btn_owner"),
                    "soc:owner",
                )],
            ]);
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                t(lang, "social.owner_code_pick").to_string(),
                kb,
            )
            .await;
        }
        ["own", "code", "rand"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let code = state
                .social
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .generate_unique_code(now);
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                tf(lang, "social.owner_code_new_rand", &[&code]),
                amount_kb(&code, lang),
            )
            .await;
        }
        ["own", "code", "custom"] => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, crate::AwaitMode::OwnerCodeCustom);
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let _ = bot
                .send_message(chat, t(lang, "prompt.owner_code_custom"))
                .reply_markup(cancel_kb(lang))
                .await;
        }
        ["own", "amt", code, n] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let kb = InlineKeyboardMarkup::new(vec![
                vec![
                    InlineKeyboardButton::callback(
                        t(lang, "social.exp_no_limit"),
                        format!("soc:own:exp:{code}:{n}:0"),
                    ),
                    InlineKeyboardButton::callback(
                        t(lang, "social.exp_1_day"),
                        format!("soc:own:exp:{code}:{n}:1"),
                    ),
                    InlineKeyboardButton::callback(
                        t(lang, "social.exp_3_days"),
                        format!("soc:own:exp:{code}:{n}:3"),
                    ),
                ],
                vec![
                    InlineKeyboardButton::callback(
                        t(lang, "social.exp_7_days"),
                        format!("soc:own:exp:{code}:{n}:7"),
                    ),
                    InlineKeyboardButton::callback(
                        t(lang, "social.exp_30_days"),
                        format!("soc:own:exp:{code}:{n}:30"),
                    ),
                ],
                vec![InlineKeyboardButton::callback(
                    t(lang, "social.btn_owner"),
                    "soc:owner",
                )],
            ]);
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                tf(lang, "social.owner_code_exp_pick", &[code, n]),
                kb,
            )
            .await;
        }
        ["own", "exp", code, n, d] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let kb = InlineKeyboardMarkup::new(vec![
                vec![
                    InlineKeyboardButton::callback(
                        t(lang, "social.exp_no_limit"),
                        format!("soc:own:lim:{code}:{n}:{d}:0"),
                    ),
                    InlineKeyboardButton::callback(
                        t(lang, "social.lim_1_person"),
                        format!("soc:own:lim:{code}:{n}:{d}:1"),
                    ),
                    InlineKeyboardButton::callback(
                        t(lang, "social.lim_5_people"),
                        format!("soc:own:lim:{code}:{n}:{d}:5"),
                    ),
                ],
                vec![
                    InlineKeyboardButton::callback(
                        t(lang, "social.lim_10_people"),
                        format!("soc:own:lim:{code}:{n}:{d}:10"),
                    ),
                    InlineKeyboardButton::callback(
                        t(lang, "social.lim_50_people"),
                        format!("soc:own:lim:{code}:{n}:{d}:50"),
                    ),
                ],
                vec![InlineKeyboardButton::callback(
                    t(lang, "social.btn_owner"),
                    "soc:owner",
                )],
            ]);
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                tf(lang, "social.owner_code_lim_pick", &[code, n]),
                kb,
            )
            .await;
        }
        ["own", "lim", code, n, d, l] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let amount: u32 = n.parse().unwrap_or(0);
            let days: u64 = d.parse().unwrap_or(0);
            let limit: u32 = l.parse().unwrap_or(0);
            let expires_at = if days == 0 {
                None
            } else {
                Some(now.saturating_add(days.min(3650).saturating_mul(86_400)))
            };
            let max_recipients = if limit == 0 { None } else { Some(limit) };
            let res = {
                let mut store = crate::lock_or_recover(&state.social);
                store.create_redeem_code(code, amount, expires_at, max_recipients, uid, now, lang)
            };
            match res {
                // v36: `plain` = kode asli, ditampilkan SEKALI ke owner.
                // Yang tersimpan hanya hash (`rec.code`).
                Ok((rec, plain)) => {
                    let exp = rec.expires_at.map_or_else(
                        || t(lang, "social.unlimited").to_string(),
                        social::format_wib_timestamp,
                    );
                    let max = rec.max_recipients.map_or_else(
                        || t(lang, "social.unlimited").to_string(),
                        |m| tf(lang, "social.max_people", &[&m.to_string()]),
                    );
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        tf(
                            lang,
                            "social.owner_code_created",
                            &[&plain, &rec.amount.to_string(), &exp, &max],
                        ),
                        InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                            t(lang, "social.btn_owner"),
                            "soc:owner",
                        )]]),
                    )
                    .await;
                }
                Err(e) => {
                    edit_or_send_menu(
                        &bot,
                        chat,
                        msg_id,
                        tf(lang, "social.owner_code_create_failed", &[&e]),
                        InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                            t(lang, "social.btn_owner"),
                            "soc:owner",
                        )]]),
                    )
                    .await;
                }
            }
        }
        ["own", "codes"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                codes_list_text(lang, state, now),
                codes_list_kb(lang, state, now),
            )
            .await;
        }
        ["own", "revoke", code] => {
            let ok = {
                let mut store = crate::lock_or_recover(&state.social);
                store.revoke_redeem_code(code)
            };
            answer_callback_safe(
                &bot,
                q.id.clone(),
                Some(if ok {
                    t(lang, "social.code_revoked")
                } else {
                    t(lang, "social.code_not_found")
                }),
                false,
            )
            .await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                codes_list_text(lang, state, now),
                codes_list_kb(lang, state, now),
            )
            .await;
        }
        ["own", "send"] => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, crate::AwaitMode::OwnerSendTarget);
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let _ = bot
                .send_message(chat, t(lang, "social.owner_send_panel_prompt"))
                .reply_markup(cancel_kb(lang))
                .await;
        }
        ["own", "reports"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                reports_list_text(lang, state),
                reports_list_kb(lang, state),
            )
            .await;
        }
        ["own", "blacklist"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                blacklist_text(lang, state),
                blacklist_kb(lang, state),
            )
            .await;
        }
        ["own", "bl", "add"] => {
            state.clear_awaiting(uid);
            state.set_awaiting(uid, crate::AwaitMode::OwnerBlacklistTarget);
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            let _ = bot
                .send_message(chat, t(lang, "prompt.owner_blacklist_target"))
                .reply_markup(cancel_kb(lang))
                .await;
        }
        ["own", "bl", "yes", id] => {
            let target: u64 = id.parse().unwrap_or(0);
            let res = {
                let mut store = crate::lock_or_recover(&state.social);
                store.set_blacklisted(
                    target,
                    true,
                    Some("Diblokir owner.".to_string()),
                    state.config.is_admin(target),
                    now,
                    lang,
                )
            };
            match res {
                Ok(()) => {
                    answer_callback_safe(
                        &bot,
                        q.id.clone(),
                        Some(t(lang, "social.owner_bl_blocked")),
                        false,
                    )
                    .await;
                }
                Err(e) => {
                    answer_callback_safe(&bot, q.id.clone(), Some(&e), false).await;
                }
            }
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                blacklist_text(lang, state),
                blacklist_kb(lang, state),
            )
            .await;
        }
        ["own", "bl", "no"] => {
            answer_callback_safe(&bot, q.id.clone(), None, false).await;
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                blacklist_text(lang, state),
                blacklist_kb(lang, state),
            )
            .await;
        }
        ["own", "unbl", id] => {
            let target: u64 = id.parse().unwrap_or(0);
            let res = {
                let mut store = crate::lock_or_recover(&state.social);
                store.set_blacklisted(target, false, None, false, now, lang)
            };
            match res {
                Ok(()) => {
                    answer_callback_safe(
                        &bot,
                        q.id.clone(),
                        Some(t(lang, "social.owner_bl_unblocked")),
                        false,
                    )
                    .await;
                }
                Err(e) => {
                    answer_callback_safe(&bot, q.id.clone(), Some(&e), false).await;
                }
            }
            edit_or_send_menu(
                &bot,
                chat,
                msg_id,
                blacklist_text(lang, state),
                blacklist_kb(lang, state),
            )
            .await;
        }
        _ => {
            answer_callback_safe(
                &bot,
                q.id.clone(),
                Some(crate::unknown_callback_notice(lang)),
                true,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_req_ok(
    bot: &Bot,
    q: &CallbackQuery,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    id: &str,
    amount: &str,
    state: &Arc<AppState>,
) {
    let lang = state.lang(uid);
    let now = social::now_unix();
    let req_id: u64 = id.parse().unwrap_or(0);
    let amount: u32 = amount.parse().unwrap_or(0);
    let is_admin = state.config.is_admin(uid);
    let res = {
        let mut store = crate::lock_or_recover(&state.social);
        store.approve_quota_request(req_id, uid, is_admin, amount, now)
    };
    let empty_kb = InlineKeyboardMarkup::new(Vec::<Vec<InlineKeyboardButton>>::new());
    match res {
        Ok(resolved) => {
            let label = safe_label(
                &crate::lock_or_recover(&state.social),
                resolved.request.from_id,
            );
            answer_callback_safe(
                bot,
                q.id.clone(),
                Some(t(lang, "social.req_ok_toast")),
                false,
            )
            .await;
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                tf(
                    lang,
                    "social.req_approved_self",
                    &[&amount.to_string(), &label],
                ),
                empty_kb,
            )
            .await;
            let (f, o) = state
                .social
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .gift_balances(resolved.request.from_id);
            let giver = safe_label(&crate::lock_or_recover(&state.social), uid);
            let rlang = state.lang(resolved.request.from_id);
            dm_user(
                bot,
                resolved.request.from_id,
                tf(
                    rlang,
                    "social.req_approved_dm",
                    &[
                        &resolved.request.id.to_string(),
                        &giver,
                        &amount.to_string(),
                        &f.to_string(),
                        &o.to_string(),
                    ],
                ),
                None,
            )
            .await;
        }
        Err(social::ResolveRequestError::InsufficientBalance { have, need }) => {
            answer_callback_safe(
                bot,
                q.id.clone(),
                Some(&tf(
                    lang,
                    "social.req_insufficient",
                    &[&have.to_string(), &need.to_string()],
                )),
                true,
            )
            .await;
        }
        Err(social::ResolveRequestError::AlreadyResolved) => {
            answer_callback_safe(
                bot,
                q.id.clone(),
                Some(t(lang, "social.req_already")),
                false,
            )
            .await;
        }
        Err(social::ResolveRequestError::Unauthorized) => {
            answer_callback_safe(bot, q.id.clone(), Some(t(lang, "social.req_unauth")), false)
                .await;
        }
        Err(social::ResolveRequestError::NotFound) => {
            answer_callback_safe(
                bot,
                q.id.clone(),
                Some(t(lang, "social.req_not_found")),
                false,
            )
            .await;
        }
        Err(social::ResolveRequestError::InvalidAmount) => {
            answer_callback_safe(
                bot,
                q.id.clone(),
                Some(t(lang, "common.invalid_amount")),
                false,
            )
            .await;
        }
    }
}

async fn handle_req_no(
    bot: &Bot,
    q: &CallbackQuery,
    chat: ChatId,
    msg_id: MessageId,
    uid: u64,
    id: &str,
    state: &Arc<AppState>,
) {
    let lang = state.lang(uid);
    let req_id: u64 = id.parse().unwrap_or(0);
    let is_admin = state.config.is_admin(uid);
    let res = {
        let mut store = crate::lock_or_recover(&state.social);
        store.deny_quota_request(req_id, uid, is_admin)
    };
    let empty_kb = InlineKeyboardMarkup::new(Vec::<Vec<InlineKeyboardButton>>::new());
    match res {
        Ok(req) => {
            let label = safe_label(&crate::lock_or_recover(&state.social), req.from_id);
            answer_callback_safe(
                bot,
                q.id.clone(),
                Some(t(lang, "social.req_no_toast")),
                false,
            )
            .await;
            edit_or_send_menu(
                bot,
                chat,
                msg_id,
                tf(lang, "social.req_denied_self", &[&label]),
                empty_kb,
            )
            .await;
            let rlang = state.lang(req.from_id);
            dm_user(
                bot,
                req.from_id,
                tf(rlang, "social.req_denied_dm", &[&req.id.to_string()]),
                None,
            )
            .await;
        }
        Err(social::ResolveRequestError::AlreadyResolved) => {
            answer_callback_safe(
                bot,
                q.id.clone(),
                Some(t(lang, "social.req_already")),
                false,
            )
            .await;
        }
        Err(social::ResolveRequestError::Unauthorized) => {
            answer_callback_safe(bot, q.id.clone(), Some(t(lang, "social.req_unauth")), false)
                .await;
        }
        _ => {
            answer_callback_safe(
                bot,
                q.id.clone(),
                Some(t(lang, "social.req_not_found")),
                false,
            )
            .await;
        }
    }
}
