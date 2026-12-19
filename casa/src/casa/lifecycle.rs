//! Casa's lifecycle tick: telling the chat a conversational task came from how it went.
//!
//! Extracted from `commands/telegram.rs` as slice 9 of the Casa/upstream split (see
//! docs/UPSTREAM-DIVERGENCE.md). Nineteen items, all ours, needing nothing of upstream's —
//! the largest clean cluster the corrected slice test found.

use crate::casa::remind::parse_naive_now;
use crate::casa::reply_delivery::{
    BorrowedReplySink, FamilyReplyDelivery, GuardPolicy, RecordingSink, ReplyScope,
};
use crate::commands::telegram::load_telegram_config;
use crate::commands::telegram::project_root;
use crate::graph::Task;
use crate::house::{House, again, people, tasks};
use crate::notify::casa_feed::PersonaCatalog;
use crate::notify::lifecycle::{LifecycleEvent, LifecycleFire};
use crate::notify::telegram_standup::NO_EMOJI;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LifecycleDeliverySummary {
    pub(crate) sent: usize,
    undelivered: usize,
    pub(crate) rearmed: usize,
}

/// One exact lifecycle suppressor that must be removed before a notification can
/// be retried, with the recipient whose `DigestStore.seen` entry must be reconciled.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct LifecycleRearmEntry {
    notification_id: String,
    recipient: String,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct LifecycleRearmJournal {
    #[serde(default)]
    pub(crate) entries: Vec<LifecycleRearmEntry>,
}

pub(crate) fn lifecycle_rearm_path(log_path: &Path) -> PathBuf {
    log_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("lifecycle-rearm.json")
}

pub(crate) fn load_lifecycle_rearm_journal(path: &Path) -> Result<LifecycleRearmJournal> {
    let body = match std::fs::read_to_string(path) {
        Ok(body) => body,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LifecycleRearmJournal::default());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let mut journal: LifecycleRearmJournal = serde_json::from_str(&body)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    for entry in &journal.entries {
        if !entry.notification_id.starts_with("lifecycle:") || entry.recipient.trim().is_empty() {
            anyhow::bail!(
                "refusing invalid lifecycle reconciliation entry in {}",
                path.display()
            );
        }
    }
    journal.entries.sort();
    journal.entries.dedup();
    Ok(journal)
}

pub(crate) fn save_lifecycle_rearm_journal(
    path: &Path,
    journal: &LifecycleRearmJournal,
) -> Result<()> {
    let body = serde_json::to_vec_pretty(journal)
        .context("failed to serialize lifecycle reconciliation record")?;
    worksgood::atomic_file::write_atomic(path, body)
        .with_context(|| format!("failed to persist {}", path.display()))
}

pub(crate) fn clear_lifecycle_rearms(path: &Path) -> Result<()> {
    // Atomically replace with an empty journal instead of unlinking. A crash can
    // therefore expose either the complete old set or the complete empty set,
    // never a torn/partly-cleared record.
    save_lifecycle_rearm_journal(path, &LifecycleRearmJournal::default())
}

/// Stage a new exact reconciliation set before either suppressor store changes.
///
/// A non-empty prior journal means startup reconciliation was skipped or failed;
/// overwriting it could lose an older undelivered id, so fail loudly instead.
pub(crate) fn stage_lifecycle_rearms(
    path: &Path,
    mut entries: Vec<LifecycleRearmEntry>,
) -> Result<()> {
    entries.sort();
    entries.dedup();
    if entries.is_empty() {
        return Ok(());
    }
    if !load_lifecycle_rearm_journal(path)?.entries.is_empty() {
        anyhow::bail!(
            "pending lifecycle reconciliation in {}; retry after it succeeds",
            path.display()
        );
    }
    save_lifecycle_rearm_journal(path, &LifecycleRearmJournal { entries })
}

pub(crate) fn apply_lifecycle_rearms(
    entries: &[LifecycleRearmEntry],
    log: &mut crate::notify::reminder::FiredLog,
    store: &mut crate::notify::daily_digest::DigestStore,
) {
    for entry in entries {
        log.rearm(&entry.notification_id);
        store.rearm_lifecycle(&entry.recipient, &entry.notification_id);
    }
}

/// Finish an interrupted two-file update before computing the next tick.
///
/// The journal contains only exact undelivered notification ids and their one
/// pacing recipient. Reapplying removals is idempotent. The record remains until
/// BOTH state files save, so a failure after either save is recoverable on the
/// following process start without broad replay.
pub(crate) fn reconcile_lifecycle_rearms(
    log_path: &Path,
    store_path: &Path,
    log: &mut crate::notify::reminder::FiredLog,
    store: &mut crate::notify::daily_digest::DigestStore,
) -> Result<usize> {
    let journal_path = lifecycle_rearm_path(log_path);
    let journal = load_lifecycle_rearm_journal(&journal_path)?;
    if journal.entries.is_empty() {
        return Ok(0);
    }
    apply_lifecycle_rearms(&journal.entries, log, store);
    log.save(log_path).with_context(|| {
        format!(
            "failed to reconcile lifecycle state in {}",
            log_path.display()
        )
    })?;
    store.save(store_path).with_context(|| {
        format!(
            "failed to reconcile lifecycle pacing state in {}",
            store_path.display()
        )
    })?;
    clear_lifecycle_rearms(&journal_path)?;
    Ok(journal.entries.len())
}

fn rearm_entry(fire: &LifecycleFire) -> LifecycleRearmEntry {
    LifecycleRearmEntry {
        notification_id: crate::notify::lifecycle::notification_id(&fire.task_id, fire.event),
        recipient: fire.origin.requester.clone(),
    }
}

pub(crate) fn lifecycle_result_rearms(
    result: &crate::notify::lifecycle::LifecycleTickResult,
) -> Vec<LifecycleRearmEntry> {
    let fires = result.fired.iter().chain(&result.capped);
    fires.map(rearm_entry).collect()
}

/// Whose work it is, by the name the family knows, and their sign. Often that is not the helper
/// they asked (`asked`); while nobody is known to be at work, the "on it" line names that one,
/// so it is their sign then. A helper whom the household gave no emoji has none here either.
fn lifecycle_workers(
    house: &House,
    personas: &PersonaCatalog,
    task: &Task,
    asked: &str,
) -> (Vec<String>, String) {
    let helper = task.agent.as_deref();
    let helper = helper.and_then(|id| people::somebody(house, id).ok());
    let at_work = helper.and_then(|helper| personas.identity(&helper.name));
    let sign = match &at_work {
        Some((_, emoji)) => emoji.clone(),
        None => personas
            .identity(asked)
            .map(|(_, emoji)| emoji)
            .unwrap_or_default(),
    };
    let sign = if sign == NO_EMOJI {
        String::new()
    } else {
        sign
    };
    (at_work.map(|(name, _)| name).into_iter().collect(), sign)
}

/// The lifecycle report-back's delivery line. The event slug and task id are
/// work-graph identifiers, not household ones — they stay, and they are what an
/// operator actually reads this line for.
pub(crate) fn lifecycle_delivery_line(
    event: &str,
    task_id: &str,
    chat_id: &str,
    bot_id: &str,
    message_id: &str,
    text: &str,
) -> String {
    use crate::notify::telegram::{redact_body, redact_chat_id, redact_message_id};
    format!(
        "lifecycle {} for {} → {} via {} ({}): {}",
        event,
        task_id,
        redact_chat_id(chat_id),
        bot_id,
        redact_message_id(message_id),
        redact_body(text),
    )
}

/// Deliver ONE lifecycle report-back through the same one-path writer the
/// conversation replies use — the fix for docs/20 ("every origin writes to the
/// ledger; Telegram is a mirror") and the "sends must verify delivery" rule.
///
/// 1. **Send + verify** — `sink.send` resolves the origin persona's bot, calls
///    the Telegram API, and returns `Ok(message_id)` ONLY when the API confirmed
///    `ok:true` (see [`TelegramChannel::api_call`]); any other outcome is `Err`.
///    On a transport/API failure it retries **once** before giving up.
/// 2. **Ledger mirror** — on a confirmed send of a GROUP report-back, it appends
///    an `agent` line to the canonical `.casa/group-feed.jsonl` the constellation
///    pane reads, via the SAME [`casa_feed`] writer the conversation replies use.
///    Gated to group origins (the pane is "our end of the family group chat"); a
///    1:1 DM report-back never leaks into the shared pane. A feed-write failure is
///    logged and swallowed so a full disk can't lose the Telegram delivery.
///
/// Exactly-once is the caller's FiredLog (`notification_id` = the source id,
/// recorded before the send): a delivered `(task, event)` is never re-sent, so
/// the line lands in the pane and in Telegram exactly once. Returns `Ok(())` when
/// delivered, `Err` when BOTH attempts failed — the caller re-arms the FiredLog so
/// a later tick retries rather than the human silently never hearing back.
pub(crate) async fn deliver_lifecycle_fire(
    sink: &dyn crate::notify::telegram_conversation::ReplySink,
    delivery: &FamilyReplyDelivery,
    fire: &crate::notify::lifecycle::LifecycleFire,
) -> Result<()> {
    use crate::graph::OriginChannel;
    use crate::notify::telegram_conversation::ReplySink as _;

    // Send AS the origin persona's bot (bot_id when known, else the persona id):
    // the reply leaves via the same voice the human addressed, never a wrong face.
    let bot_id = fire
        .origin
        .bot_id
        .clone()
        .unwrap_or_else(|| fire.origin.persona.clone());
    let scope = if matches!(fire.origin.channel, OriginChannel::TelegramGroup) {
        ReplyScope::Group
    } else {
        ReplyScope::Private
    };
    // "Bruno is on it" is made of names that may be said, but it is also what the check
    // takes off the end of a reply, where it would be an empty promise.
    let guard = match fire.event {
        LifecycleEvent::Started => GuardPolicy::AlreadyGuarded,
        LifecycleEvent::Done | LifecycleEvent::Failed => GuardPolicy::Enforce,
    };
    let sink = delivery.wrap(BorrowedReplySink(sink), scope, guard);

    // DELIVERY VERIFICATION with a single retry. `send` bails on a non-`ok`
    // Telegram response, so `Ok` here means the API accepted the message.
    let mut result = sink.send(&bot_id, &fire.origin.chat_id, &fire.text).await;
    if let Err(first) = &result {
        eprintln!(
            "[{}] lifecycle {} for {} send failed (attempt 1/2), retrying: {}",
            chrono::Utc::now().format("%H:%M:%S"),
            fire.event.slug(),
            fire.task_id,
            crate::notify::telegram::redact_bot_token(&format!("{first:#}")),
        );
        result = sink.send(&bot_id, &fire.origin.chat_id, &fire.text).await;
    }
    let message_id = result?.unwrap_or_default();

    println!(
        "[{}] {}",
        chrono::Utc::now().format("%H:%M:%S"),
        lifecycle_delivery_line(
            fire.event.slug(),
            &fire.task_id,
            &fire.origin.chat_id,
            &bot_id,
            &message_id.to_string(),
            &fire.text,
        ),
    );

    Ok(())
}

/// Deliver one tick's report-backs, then durably re-arm every
/// notification whose transport was not confirmed.
///
/// `lifecycle_tick` records ids before transport so a process crash cannot
/// duplicate a message that Telegram accepted. Once the process is still alive
/// and both attempts have failed, keeping that id would instead turn a transient
/// failure into permanent silence. Remove only the failed id from the fired log
/// and lifecycle pacing set, then persist both before returning so the next tick
/// can try again.
pub(crate) fn deliver_lifecycle_tick_result(
    sink: &dyn crate::notify::telegram_conversation::ReplySink,
    family_delivery: &FamilyReplyDelivery,
    result: &crate::notify::lifecycle::LifecycleTickResult,
    log: &mut crate::notify::reminder::FiredLog,
    log_path: &Path,
    store: &mut crate::notify::daily_digest::DigestStore,
    store_path: &Path,
) -> Result<LifecycleDeliverySummary> {
    let mut summary = LifecycleDeliverySummary::default();
    let mut failed_rearms = Vec::new();
    if result.fired.is_empty() {
        return Ok(summary);
    }

    let rt = tokio::runtime::Runtime::new().context("Failed to create async runtime")?;
    rt.block_on(async {
        for fire in &result.fired {
            match deliver_lifecycle_fire(sink, family_delivery, fire).await {
                Ok(()) => summary.sent += 1,
                Err(e) => {
                    // Both attempts failed — surface it LOUDLY (matching the
                    // web-inbound "make failure visible" rule) so a dropped
                    // report-back can never masquerade as delivered in the log.
                    summary.undelivered += 1;
                    failed_rearms.push(rearm_entry(fire));
                    eprintln!(
                        "[{}] UNDELIVERED lifecycle {} for {} after 2 attempts; re-armed for the next tick: {}",
                        chrono::Utc::now().format("%H:%M:%S"),
                        fire.event.slug(),
                        fire.task_id,
                        crate::notify::telegram::redact_bot_token(&format!("{e:#}")),
                    );
                }
            }
        }
    });

    if !failed_rearms.is_empty() {
        let journal_path = lifecycle_rearm_path(log_path);
        stage_lifecycle_rearms(&journal_path, failed_rearms.clone())?;
        for entry in &failed_rearms {
            if log.rearm(&entry.notification_id) {
                summary.rearmed += 1;
            }
            store.rearm_lifecycle(&entry.recipient, &entry.notification_id);
        }
        log.save(log_path).with_context(|| {
            format!(
                "failed to persist re-armed lifecycle state to {}",
                log_path.display()
            )
        })?;
        store.save(store_path).with_context(|| {
            format!(
                "failed to persist re-armed lifecycle pacing state to {}",
                store_path.display()
            )
        })?;
        clear_lifecycle_rearms(&journal_path)?;
    }
    Ok(summary)
}

/// Persist the record-before-transport state as a recoverable two-file update.
///
/// Nothing has been sent yet, so every result id is safe to re-arm if either
/// state save fails. The exact journal is cleared before transport only after
/// both saves succeed.
pub(crate) fn persist_lifecycle_state_before_transport(
    result: &crate::notify::lifecycle::LifecycleTickResult,
    log: &crate::notify::reminder::FiredLog,
    log_path: &Path,
    store: &crate::notify::daily_digest::DigestStore,
    store_path: &Path,
) -> Result<()> {
    let journal_path = lifecycle_rearm_path(log_path);
    let entries = lifecycle_result_rearms(result);
    stage_lifecycle_rearms(&journal_path, entries.clone())?;
    log.save(log_path).with_context(|| {
        format!(
            "failed to persist lifecycle state to {}",
            log_path.display()
        )
    })?;
    store
        .save(store_path)
        .with_context(|| format!("failed to persist pacing state to {}", store_path.display()))?;
    if !entries.is_empty() {
        clear_lifecycle_rearms(&journal_path)?;
    }
    Ok(())
}

/// Report conversational tasks' progress back to the chats they came from — the
/// `wg telegram lifecycle` seam (see [`crate::cli::TelegramCommands::Lifecycle`]).
///
/// Scans origin-stamped tasks (or the single `task_id`), derives each one's
/// start/done/fail event from live status, renders the family-voice line in the
/// composing persona's voice, and fires it exactly once — paced through the
/// daily-digest choke point (time-critical but capped) and delivered to the
/// origin chat via the origin persona's bot. `--dry-run` prints what would be
/// sent where and touches no state; the real path persists the FiredLog +
/// pacing store FIRST (restart-safe), then sends. A delivery that exhausts its
/// retries is removed from both exactly-once stores and persisted again so the
/// next tick retries it.
pub fn run_lifecycle(
    workgraph_dir: &Path,
    task_id: Option<&str>,
    dry_run: bool,
    now_override: Option<&str>,
    json: bool,
    mock_send: bool,
) -> Result<()> {
    use crate::notify::daily_digest::{DigestPolicy, DigestStore};
    use crate::notify::lifecycle::{self, LifecycleInput};
    use crate::notify::reminder::FiredLog;
    use crate::notify::telegram_conversation::{BotReplySink, ReplySink};

    let root = project_root(workgraph_dir);
    let now = match now_override {
        Some(s) => parse_naive_now(s)
            .with_context(|| format!("invalid --now '{s}', expected YYYY-MM-DDTHH:MM"))?,
        None => chrono::Local::now().naive_local(),
    };

    // Live graph: gather origin-stamped tasks that owe a notification. A missing
    // graph is not an error — there is simply nothing to report yet.
    let graph_path = crate::commands::graph_path(workgraph_dir);
    let graph = if graph_path.exists() {
        worksgood::parser::load_graph(&graph_path).context("failed to load the task graph")?
    } else {
        worksgood::WorkGraph::new()
    };
    let house = House::new(workgraph_dir)?;
    let given_up = again::given_up(&house)?;
    let personas = PersonaCatalog::load(&root).unwrap_or_default();
    let mut inputs: Vec<LifecycleInput> = Vec::new();
    for task in graph.tasks() {
        if let Some(want) = task_id {
            if task.id != want {
                continue;
            }
        }
        let Some(origin) = tasks::asked_in(&graph, task) else {
            continue;
        };
        let (workers, sign) = lifecycle_workers(&house, &personas, task, &origin.persona);
        let event = lifecycle::event_for_request(task, &graph, &given_up);
        let input = LifecycleInput::from_task(task, origin, event, workers);
        inputs.extend(input.map(|input| input.signed(sign)));
    }

    let log_path = FiredLog::path(&root);
    let store_path = DigestStore::path(&root);
    let mut log = FiredLog::load(&log_path);
    let mut store = DigestStore::load(&store_path);
    if !dry_run {
        let reconciled = reconcile_lifecycle_rearms(&log_path, &store_path, &mut log, &mut store)?;
        if reconciled > 0 {
            eprintln!(
                "[{}] reconciled {} undelivered lifecycle notification(s) before tick",
                chrono::Utc::now().format("%H:%M:%S"),
                reconciled,
            );
        }
    }
    let policy = DigestPolicy::default();

    if dry_run {
        // Compute against throwaway copies so a dry run records nothing.
        let mut dry_log = log.clone();
        let mut dry_store = store.clone();
        let result = lifecycle::lifecycle_tick(&inputs, &mut dry_log, &mut dry_store, now, &policy);
        if json {
            let rows: Vec<_> = result
                .fired
                .iter()
                .chain(result.capped.iter())
                .map(|f| {
                    serde_json::json!({
                        "task": f.task_id,
                        "event": f.event.slug(),
                        "chat": f.origin.chat_id,
                        "persona": f.origin.persona,
                        "bot": f.origin.bot_id,
                        "text": f.text,
                        "capped": result.capped.iter().any(|c| c.task_id == f.task_id && c.event == f.event),
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&rows)?);
        } else if result.fired.is_empty() && result.capped.is_empty() {
            println!(
                "Nothing to report at {} (family-local; the telegram.log delivery lines are UTC).",
                now.format("%Y-%m-%d %H:%M")
            );
        } else {
            for f in &result.fired {
                println!("{}", lifecycle::dry_run_line(f));
            }
            for f in &result.capped {
                println!(
                    "[dry-run] (capped → folds into digest) {}",
                    lifecycle::dry_run_line(f)
                );
            }
        }
        return Ok(());
    }

    // Real firing: persist exactly-once + pacing state FIRST, then deliver.
    let result = lifecycle::lifecycle_tick(&inputs, &mut log, &mut store, now, &policy);
    persist_lifecycle_state_before_transport(&result, &log, &log_path, &store, &store_path)?;

    let config = load_telegram_config().unwrap_or_default();
    let family_delivery = FamilyReplyDelivery::load(workgraph_dir, &config);
    // The ONE-PATH writer: lifecycle report-backs leave through the same
    // `ReplySink` the conversation replies use, so a group report-back both
    // reaches Telegram AND lands in the canonical `.casa/group-feed.jsonl` the
    // constellation pane reads — no more sends that bypass the ledger (docs/20).
    // `--mock-send` swaps in a network-free recorder so the cross-surface smoke
    // exercises the real tick + real feed mirror without a live bot.
    let sink: Box<dyn ReplySink> = if mock_send {
        Box::new(RecordingSink::default())
    } else {
        Box::new(BotReplySink::new(config.clone()))
    };
    let delivery_summary = deliver_lifecycle_tick_result(
        sink.as_ref(),
        &family_delivery,
        &result,
        &mut log,
        &log_path,
        &mut store,
        &store_path,
    )?;

    if json {
        println!(
            "{}",
            serde_json::json!({
                "fired": result.fired.len(),
                "sent": delivery_summary.sent,
                "undelivered": delivery_summary.undelivered,
                "capped": result.capped.len(),
            })
        );
    } else if result.fired.is_empty() && result.capped.is_empty() {
        println!(
            "Nothing to report at {} (family-local; the telegram.log delivery lines are UTC).",
            now.format("%Y-%m-%d %H:%M")
        );
    }
    Ok(())
}
