//! Antre banyak link (v31 no. 44): tempel 2–5 link sekaligus, bot mengunduh
//! satu per satu lewat jalur job normal — kuota harian, waterfall hadiah,
//! cooldown 10 detik, dan pembatalan tetap berlaku per link.
//!
//! Antrean jalan di task background sendiri; pesan `/cancel` membatalkan job
//! yang sedang berjalan sekaligus menghentikan antrean.

use std::sync::Arc;
use std::time::Duration;

use teloxide::prelude::*;
use teloxide::types::ChatId;

use crate::i18n::{t, tf, Lang};
use crate::omniget::CancellationToken;
use crate::{run_job, AppState, DlReq, JobCtx, JobGuard, JobGuardBlock};

/// Maksimal menunggu giliran per link sebelum antrean berhenti (10 menit).
const QUEUE_WAIT_PER_LINK_SECS: u64 = 600;
/// Jeda polling saat ada job aktif manual di luar antrean.
const QUEUE_ACTIVE_POLL_SECS: u64 = 5;

/// Teks status antrean (murni, bisa dites tanpa Telegram).
pub fn queue_started_text(lang: Lang, total: usize) -> String {
    tf(lang, "queue.started", &[&total.to_string()])
}

pub fn queue_progress_text(lang: Lang, index: usize, total: usize, url: &str) -> String {
    tf(
        lang,
        "queue.progress",
        &[&index.to_string(), &total.to_string(), url],
    )
}

pub fn queue_done_text(lang: Lang, done: usize, total: usize) -> String {
    tf(lang, "queue.done", &[&done.to_string(), &total.to_string()])
}

enum SlotOutcome {
    Started((u64, CancellationToken)),
    QuotaExhausted(u32),
    Timeout,
}

/// Terima 2–5 link dari satu pesan dan proses di background, satu per satu.
/// Dipanggil dari `on_message` (cabang teks tanpa awaiting) — langsung return,
/// antrean jalan di task sendiri.
pub async fn enqueue_links(
    bot: Bot,
    chat: ChatId,
    uid: u64,
    urls: Vec<String>,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    tokio::spawn(run_link_queue(bot, chat, uid, urls, state));
    Ok(())
}

async fn run_link_queue(bot: Bot, chat: ChatId, uid: u64, urls: Vec<String>, state: Arc<AppState>) {
    let lang = state.lang(uid);
    let total = urls.len();
    let Ok(status_msg) = bot
        .send_message(chat, queue_started_text(lang, total))
        .await
    else {
        return;
    };
    let mut done = 0usize;
    for (i, url) in urls.iter().enumerate() {
        let _ = bot
            .edit_message_text(
                chat,
                status_msg.id,
                queue_progress_text(lang, i + 1, total, url),
            )
            .await;
        // Minta slot job; cooldown/job aktif ditunggu tanpa spam
        // (`try_add_job` terstruktur — tidak mengirim pesan sendiri).
        let mut waited: u64 = 0;
        let slot = loop {
            match state.try_add_job(uid, url.clone()) {
                Ok(pair) => break SlotOutcome::Started(pair),
                Err(JobGuardBlock::DailyQuota { limit }) => {
                    break SlotOutcome::QuotaExhausted(limit);
                }
                Err(JobGuardBlock::Cooldown { remaining_secs }) => {
                    let wait = remaining_secs.saturating_add(1);
                    if waited + wait > QUEUE_WAIT_PER_LINK_SECS {
                        break SlotOutcome::Timeout;
                    }
                    waited += wait;
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                Err(JobGuardBlock::ActiveJobLimit) => {
                    if waited + QUEUE_ACTIVE_POLL_SECS > QUEUE_WAIT_PER_LINK_SECS {
                        break SlotOutcome::Timeout;
                    }
                    waited += QUEUE_ACTIVE_POLL_SECS;
                    tokio::time::sleep(Duration::from_secs(QUEUE_ACTIVE_POLL_SECS)).await;
                }
            }
        };
        let (job_id, cancel) = match slot {
            SlotOutcome::Started(pair) => pair,
            SlotOutcome::QuotaExhausted(limit) => {
                let is_member = crate::lock_or_recover(&state.social).is_member(uid);
                let _ = bot
                    .send_message(
                        chat,
                        crate::social_ui::exhausted_text(lang, limit, is_member),
                    )
                    .reply_markup(crate::social_ui::exhausted_kb(lang, is_member))
                    .await;
                return;
            }
            SlotOutcome::Timeout => {
                let _ = bot
                    .send_message(chat, t(lang, "queue.stopped_timeout"))
                    .await;
                return;
            }
        };
        let guard = JobGuard::new(state.clone(), uid, job_id);
        let mode = t(lang, "job.mode_auto");
        let Ok(job_msg) = bot
            .send_message(chat, tf(lang, "job.waiting", &[&job_id.to_string(), mode]))
            .await
        else {
            drop(guard);
            return;
        };
        let ctx = JobCtx {
            bot: bot.clone(),
            chat,
            msg_id: job_msg.id,
            uid,
            job_id,
            state: state.clone(),
        };
        let _guard = guard;
        // v70 audit: validasi ulang SSRF tepat sebelum jalan (antrean bisa
        // menunggu lama; DNS bisa berubah / rebinding).
        if let Err(e) = crate::ssrf::validate_public_url(url).await {
            let _ = bot
                .send_message(chat, format!("⚠️ {}", crate::errsafe::safe_err(&e)))
                .await;
            continue;
        }
        run_job(
            &ctx,
            url,
            DlReq {
                quality: None,
                audio_only: false,
            },
            cancel.clone(),
        )
        .await;
        // `/cancel` pada job yang sedang berjalan menghentikan antrean juga.
        if cancel.is_cancelled() {
            let _ = bot
                .send_message(chat, t(lang, "queue.stopped_cancelled"))
                .await;
            return;
        }
        done += 1;
    }
    let _ = bot
        .edit_message_text(chat, status_msg.id, queue_done_text(lang, done, total))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;

    #[test]
    fn queue_texts_mention_counts_and_url() {
        for lang in [Lang::Id, Lang::En] {
            let s = queue_started_text(lang, 3);
            assert!(s.contains('3'), "{s}");
            let p = queue_progress_text(lang, 2, 3, "https://example.com/a");
            assert!(p.contains("2/3"), "{p}");
            assert!(p.contains("https://example.com/a"), "{p}");
            let d = queue_done_text(lang, 3, 3);
            assert!(d.contains("3"), "{d}");
        }
    }
}
