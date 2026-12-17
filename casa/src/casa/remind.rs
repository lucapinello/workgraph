//! Casa's reminder tick — `wg telegram remind` (task reminder-engine).
//!
//! Extracted from `commands/telegram.rs` as the third slice of the Casa/upstream split
//! (see docs/UPSTREAM-DIVERGENCE.md). That file is upstream's: 869 lines at our fork
//! point, of which we deleted 677 and added 15,349. Nothing in this tick is a `wg`
//! concern — it reads the reminders the family set, decides which are due, and delivers
//! each on the surface its recipient uses. None of the four items moved here exist
//! upstream at all, at the fork point or on `gwwg/main` today.
//!
//! Borrows from `commands::telegram`, which it does not own: `load_telegram_config`
//! (upstream's) and `project_root`, both already shared; plus `resolve_dm_target`, a
//! Casa DM-routing helper this slice had to expose. That last one is a TEMPORARY seam —
//! it has one caller and two tests still in that file, and it follows them out when the
//! DM path is extracted. It is called out here so the exposure is a recorded debt
//! rather than something a later reader has to infer.

use crate::engine_ext::BindingLookup;
use anyhow::{Context, Result};
use std::path::Path;

use crate::casa::digest::resolve_dm_target;
use crate::casa::reply_delivery::{FamilyReplyDelivery, ReplyScope};
use crate::commands::telegram::{load_telegram_config, project_root, speak_for_the_house};
use crate::notify::family_plan;
use crate::notify::ownership;
use crate::notify::telegram::TelegramConfig;
use crate::notify::telegram_group::bot_for;
use crate::notify::telegram_photo::shopping_now;

/// Parse a `YYYY-MM-DDTHH:MM` (or space-separated) local wall-clock instant.
pub(crate) fn parse_naive_now(s: &str) -> Option<chrono::NaiveDateTime> {
    let s = s.trim();
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S"))
        .ok()
}

/// The chat for a reminder, and the bot that says it.
///
/// It goes to the person it is for, in private. One that names nobody is for everybody, so it goes to
/// the family's group. `helper` is whose line in the plan it is; without one, it comes from the
/// person's own bot.
fn where_to(
    workgraph_dir: &Path,
    config: &TelegramConfig,
    bindings: &worksgood::agency::TelegramBindingMap,
    owner_map: &ownership::OwnerMap,
    recipient: &str,
    helper: &str,
) -> Result<(ReplyScope, String, String)> {
    let speaks = Some(helper).filter(|helper| !helper.is_empty());
    let speaks = speaks.and_then(|helper| bot_for(helper, config, owner_map));
    let bot = speaks.as_ref().map_or(helper, |bot| bot.bot_id.as_str());
    if recipient.is_empty() {
        let persona = Some(bot).filter(|bot| !bot.is_empty());
        let (bot_id, _, chat) = speak_for_the_house(workgraph_dir, config, None, persona)?;
        return Ok((ReplyScope::Group, chat, bot_id));
    }
    let (chat, bot_id, _) = resolve_dm_target(config, bindings, recipient, bot)
        .with_context(|| format!("nobody can write to {recipient} on Telegram"))?;
    Ok((ReplyScope::Private, chat, bot_id))
}

/// Fire due errand nudges as part of the `wg telegram remind` tick.
///
/// Builds errands from the current-week plan, ticks them (exactly-once + drop-if-
/// stale via a dedicated `.casa/errand-fired.json` log), renders each from **live**
/// shopping state fetched *now* (`GET /shopping.json`), routes every firing through
/// the daily-digest pacing layer — time-critical, so under the daily standalone cap
/// it DMs the runner standalone (via the errand's owning bot, e.g. Otto), and over
/// the cap it folds into the morning digest — and returns how many were sent.
///
/// A note that could not be written or sent is not used up: the next tick tries
/// again, until it is too late for it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fire_errands(
    workgraph_dir: &Path,
    root: &Path,
    now: chrono::NaiveDateTime,
    current: Option<&crate::notify::family_plan::PlanDoc>,
    members: &[String],
    owner_map: &ownership::OwnerMap,
    bindings: &worksgood::agency::TelegramBindingMap,
    config: &TelegramConfig,
    dry_run: bool,
) -> Result<usize> {
    use crate::notify::daily_digest::{DigestPolicy, DigestStore, Offer};
    use crate::notify::errand;
    use crate::notify::reminder::{FirePolicy, FiredLog};

    let plan = match current {
        Some(p) => p,
        None => return Ok(0),
    };
    let errands = errand::errands_from_plan(plan, members, owner_map, errand::resolve_lead());
    if errands.is_empty() {
        return Ok(0);
    }

    // Which errands are due now? Own FiredLog namespace so it never collides with
    // the reminder log (ids are `errand:…` vs `⏰` reminder ids anyway).
    let log_path = root.join(".casa").join("errand-fired.json");
    let mut work_log = FiredLog::load(&log_path);
    let firings = errand::errand_tick(&errands, &mut work_log, now, &FirePolicy::default());
    if firings.is_empty() {
        return Ok(0);
    }

    let rt = tokio::runtime::Runtime::new().context("Failed to create async runtime")?;

    // Live shopping state, fetched AT FIRE TIME: the body must never render from stale/empty state.
    let shopping = shopping_now().context("the shopping list could not be read")?;

    if dry_run {
        for f in &firings {
            let body = errand::route_errand_nudge(
                f,
                &shopping,
                &mut DigestStore::default(),
                now,
                &DigestPolicy::new(),
            )
            .0;
            let who = if f.errand.recipient.is_empty() {
                "(group)".to_string()
            } else {
                f.errand.recipient.clone()
            };
            println!(
                "WOULD ERRAND-NUDGE {} via {}: {}",
                who,
                f.errand.bot,
                body.replace('\n', " · "),
            );
        }
        return Ok(0);
    }

    // Real firing: persist the fired-log FIRST (restart-safe exactly-once), then pace + send.
    work_log
        .save(&log_path)
        .with_context(|| format!("failed to persist errand state to {}", log_path.display()))?;

    let digest_path = DigestStore::path(root);
    let mut digest = DigestStore::load(&digest_path);
    let policy = DigestPolicy::new();

    let mut sent = 0usize;
    let mut unsent = vec![];
    let delivery = FamilyReplyDelivery::load(workgraph_dir, config);
    rt.block_on(async {
        for f in &firings {
            let to = &f.errand.recipient;
            let before = digest.clone();
            // How often one person is written to on a day is limited. The group has no such count.
            let offer = if to.is_empty() {
                Offer::SendNow(f.errand.render(&shopping))
            } else {
                errand::route_errand_nudge(f, &shopping, &mut digest, now, &policy).1
            };
            let at = chrono::Utc::now().format("%H:%M:%S");
            let text = match offer {
                Offer::SendNow(text) => text,
                Offer::Queued { overflow } => {
                    println!(
                        "[{at}] errand for {to} folded into the morning digest (overflow={overflow})"
                    );
                    continue;
                }
                Offer::Pending | Offer::Duplicate => continue,
            };
            let helper = &f.errand.bot;
            match deliver(workgraph_dir, &delivery, config, bindings, owner_map, to, helper, &text).await {
                Ok(bot) => {
                    sent += 1;
                    let left = shopping.remaining_count();
                    println!(
                        "[{at}] errand-nudged {} via {bot} ({left} still needed)",
                        named(to)
                    );
                }
                Err(e) => {
                    digest = before;
                    work_log.rearm(&f.errand.id);
                    unsent.push(format!("{:?}: {e:#}", f.errand.label));
                }
            }
        }
    });

    // Persist the pacing state (standalone counter + any queued overflow) after the tick.
    if let Err(e) = digest.save(&digest_path) {
        eprintln!(
            "[{}] warning: failed to persist digest pacing state: {e:#}",
            chrono::Utc::now().format("%H:%M:%S"),
        );
    }
    if !unsent.is_empty() {
        work_log
            .save(&log_path)
            .with_context(|| format!("failed to persist errand state to {}", log_path.display()))?;
        anyhow::bail!("{}", unsent.join("; "));
    }
    Ok(sent)
}

/// Send one line to whom it is for, and say which bot did.
#[allow(clippy::too_many_arguments)]
async fn deliver(
    workgraph_dir: &Path,
    delivery: &FamilyReplyDelivery,
    config: &TelegramConfig,
    bindings: &worksgood::agency::TelegramBindingMap,
    owner_map: &ownership::OwnerMap,
    recipient: &str,
    helper: &str,
    text: &str,
) -> Result<String> {
    let (scope, chat, bot) = where_to(
        workgraph_dir,
        config,
        bindings,
        owner_map,
        recipient,
        helper,
    )?;
    delivery.send(scope, &bot, &chat, text).await?;
    Ok(bot)
}

/// How the log calls whoever got it.
fn named(recipient: &str) -> &str {
    if recipient.is_empty() {
        "the family"
    } else {
        recipient
    }
}

/// `wg telegram remind` — the reminder engine's CLI seam.
///
/// Gathers the current plan's reminder rows plus the ad-hoc store, then either
/// lists them (`--list`), shows what would fire at `--now` (`--dry-run`),
/// registers a new ad-hoc reminder (`--add`), READS one back for one family
/// member (`--ask "…" --as <member>`), or — with no flag — fires the due ones for
/// real, DMing each recipient via their bound bot and recording each in the
/// persistent fired-log first so it fires exactly once.
#[allow(clippy::too_many_arguments)]
pub fn run_remind(
    workgraph_dir: &Path,
    list: bool,
    dry_run: bool,
    add: Option<&str>,
    recipient: Option<&str>,
    ask: Option<&str>,
    asker: Option<&str>,
    now_override: Option<&str>,
    json: bool,
) -> Result<()> {
    use crate::notify::reminder::{self, AdHocStore, FirePolicy, FiredLog};
    use worksgood::agency::TelegramBindingMap;

    let root = project_root(workgraph_dir);
    let owner_map = ownership::OwnerMap::load(&root);
    let coordination_owner = owner_map
        .owner_for_domain(ownership::Domain::Coordination)
        .unwrap_or_default()
        .to_string();
    let now = match now_override {
        Some(s) => parse_naive_now(s)
            .with_context(|| format!("invalid --now '{s}', expected YYYY-MM-DDTHH:MM"))?,
        None => chrono::Local::now().naive_local(),
    };

    // Known family members (recipients we can name/DM), from the agency bindings.
    let agency_dir = workgraph_dir.join("agency");
    let bindings = TelegramBindingMap::load(&agency_dir).unwrap_or_default();
    let members: Vec<String> = bindings
        .bindings
        .iter()
        .map(|b| b.name.clone())
        .filter(|n| !n.is_empty())
        .collect();

    // --ask: READ a reminder back for ONE family member (task
    // reminder-readback-lane). The same merge `--list` shows, filtered to the
    // person asking, rendered as the single deterministic line the family sees on
    // chat. Every date comes off disk, so a question that asserts the wrong date
    // is corrected rather than echoed. Nothing is written, nothing is sent.
    if let Some(question) = ask {
        use crate::notify::reminder_readback;

        let requester = asker.map(|s| s.trim()).unwrap_or_default();
        if requester.is_empty() {
            anyhow::bail!(
                "--ask needs --as <family member>: the answer is scoped to one person's own \
                 reminders, so there is no safe answer without knowing who is asking"
            );
        }
        let query = match reminder_readback::parse_readback(question) {
            Some(q) => q,
            None => {
                let msg = "That didn't look like a question about a reminder — try \
                           \"when is my dentist reminder?\".";
                if json {
                    println!(
                        "{}",
                        serde_json::json!({ "answered": false, "reason": msg })
                    );
                } else {
                    println!("{msg}");
                }
                return Ok(());
            }
        };
        let all = reminder_readback::load_all(&root, &members, &owner_map, now);
        let visible = reminder_readback::visible_to(&all, requester).len();
        let answer = reminder_readback::answer(&all, &query, requester, now);
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "answered": true,
                    "lane": "reminder-read",
                    "requester": requester,
                    "question": question,
                    "answer": answer,
                    "visible": visible,
                    "known": all.len(),
                    "now": now.format("%Y-%m-%dT%H:%M").to_string(),
                })
            );
        } else {
            println!("{answer}");
        }
        return Ok(());
    }

    // --add: register an ad-hoc reminder and print the confirmation.
    if let Some(request) = add {
        let intent = match reminder::parse_reminder_intent(request, now) {
            Some(i) => i,
            None => {
                let msg = "That didn't look like a reminder — try \"remind me Thursday to …\".";
                if json {
                    println!(
                        "{}",
                        serde_json::json!({ "registered": false, "reason": msg })
                    );
                } else {
                    println!("{msg}");
                }
                return Ok(());
            }
        };
        // Recipient: explicit, else the first known member, else "you".
        let who = recipient
            .map(|s| s.to_string())
            .or_else(|| members.first().cloned())
            .unwrap_or_else(|| "you".to_string());
        let bot = bindings
            .find_by_name_ci(&who)
            .and_then(|b| b.bot_id.clone())
            .unwrap_or_else(|| coordination_owner.clone());
        let rem = reminder::intent_to_reminder(&intent, &who, &bot);

        let path = AdHocStore::path(&root);
        let mut store = AdHocStore::load(&path);
        let added = store.add(rem.clone());
        store
            .save(&path)
            .with_context(|| format!("failed to persist ad-hoc reminder to {}", path.display()))?;
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "registered": added,
                    "confirmation": intent.confirmation,
                    "recipient": who,
                    "due": rem.due.format("%Y-%m-%dT%H:%M").to_string(),
                    "text": rem.text,
                })
            );
        } else {
            println!("{}", intent.confirmation);
        }
        return Ok(());
    }

    // Gather the reminder set: the plans' rows + ad-hoc store.
    let plans = family_plan::load_plans(&root);
    let this_week = family_plan::plan_for(&plans, now.date());
    let mut reminders = reminder::reminders_from_plans(&plans, &members, &owner_map, now);
    let store = AdHocStore::load(&AdHocStore::path(&root));
    reminders.extend(store.reminders.iter().cloned());
    reminders.sort_by_key(|r| r.due);

    let log_path = FiredLog::path(&root);
    let log = FiredLog::load(&log_path);
    let policy = FirePolicy::default();

    // --list: every reminder with its state, no firing.
    if list {
        if json {
            let rows: Vec<_> = reminders
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "id": r.id,
                        "due": r.due.format("%Y-%m-%dT%H:%M").to_string(),
                        "recipient": r.recipient,
                        "bot": r.bot,
                        "text": r.text,
                        "source": format!("{:?}", r.source),
                        "state": log.outcome(&r.id).map(|o| format!("{o:?}")).unwrap_or_else(|| "pending".to_string()),
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&rows)?);
        } else if reminders.is_empty() {
            println!("No reminders in the plans or ad-hoc store.");
        } else {
            println!("Reminders ({} total):", reminders.len());
            for r in &reminders {
                let state = match log.outcome(&r.id) {
                    Some(o) => format!("{o:?}").to_lowercase(),
                    None => "pending".to_string(),
                };
                let who = if r.recipient.is_empty() {
                    "(group)".to_string()
                } else {
                    r.recipient.clone()
                };
                println!(
                    "  [{}] {} → {}  ⏰ {}  ({})",
                    state,
                    r.due.format("%a %m-%d %H:%M"),
                    who,
                    r.text,
                    r.bot,
                );
            }
        }
        return Ok(());
    }

    // Decide firings at `now`. We always tick over a clone; `--dry-run` simply
    // never persists it (nor sends), while the real path saves it BEFORE sending.
    let mut work_log = log.clone();
    let result = reminder::tick(&reminders, &mut work_log, now, &policy);

    if dry_run {
        if json {
            let fired: Vec<_> = result
                .fired
                .iter()
                .map(|f| {
                    serde_json::json!({
                        "recipient": f.reminder.recipient,
                        "bot": f.reminder.bot,
                        "late": f.late,
                        "message": f.message(),
                    })
                })
                .collect();
            let dropped: Vec<_> = result
                .dropped
                .iter()
                .map(|r| serde_json::json!({ "id": r.id, "text": r.text }))
                .collect();
            println!(
                "{}",
                serde_json::json!({ "would_fire": fired, "would_drop": dropped })
            );
        } else if result.fired.is_empty() && result.dropped.is_empty() {
            println!("Nothing due at {}.", now.format("%Y-%m-%d %H:%M"));
        } else {
            for f in &result.fired {
                let who = if f.reminder.recipient.is_empty() {
                    "(group)".to_string()
                } else {
                    f.reminder.recipient.clone()
                };
                println!(
                    "WOULD SEND to {} via {}: {}",
                    who,
                    f.reminder.bot,
                    f.message()
                );
            }
            for r in &result.dropped {
                println!("WOULD DROP (too late): ⏰ {}", r.text);
            }
        }
        // Show errands that WOULD nudge too (renders from live shopping state).
        if !json {
            let config = load_telegram_config().unwrap_or_default();
            if let Err(e) = fire_errands(
                workgraph_dir,
                &root,
                now,
                this_week,
                &members,
                &owner_map,
                &bindings,
                &config,
                true,
            ) {
                eprintln!("errand dry-run skipped: {e:#}");
            }
        }
        return Ok(());
    }

    // Real firing: persist state FIRST (restart-safe exactly-once), then DM.
    work_log
        .save(&log_path)
        .with_context(|| format!("failed to persist reminder state to {}", log_path.display()))?;
    for r in &result.dropped {
        eprintln!(
            "[{}] reminder dropped as stale (>2h late): {}",
            chrono::Utc::now().format("%H:%M:%S"),
            r.text,
        );
    }
    let config = load_telegram_config().unwrap_or_default();
    let delivery = FamilyReplyDelivery::load(workgraph_dir, &config);
    let mut sent = 0usize;
    let mut unsent = vec![];
    if !result.fired.is_empty() {
        let rt = tokio::runtime::Runtime::new().context("Failed to create async runtime")?;
        rt.block_on(async {
            for f in &result.fired {
                let (rem, text) = (&f.reminder, f.message());
                let at = chrono::Utc::now().format("%H:%M:%S");
                match deliver(
                    workgraph_dir,
                    &delivery,
                    &config,
                    &bindings,
                    &owner_map,
                    &rem.recipient,
                    &rem.bot,
                    &text,
                )
                .await
                {
                    Ok(bot) => {
                        sent += 1;
                        println!(
                            "[{at}] reminded {} via {bot}: {text}",
                            named(&rem.recipient)
                        );
                    }
                    Err(e) => {
                        // It is still to be done. The next tick tries again, until it is too late.
                        work_log.rearm(&rem.id);
                        unsent.push(format!("{:?}: {e:#}", rem.text));
                    }
                }
            }
        });
    }
    if !unsent.is_empty() {
        work_log.save(&log_path).with_context(|| {
            format!("failed to persist reminder state to {}", log_path.display())
        })?;
    }

    // Errands ride the same tick: rendered from live shopping state, paced through
    // the daily-digest layer, and DM'd standalone via the configured owning bot.
    let errand_sent = fire_errands(
        workgraph_dir,
        &root,
        now,
        this_week,
        &members,
        &owner_map,
        &bindings,
        &config,
        false,
    )
    .unwrap_or_else(|e| {
        unsent.push(format!("{e:#}"));
        0
    });
    if !unsent.is_empty() {
        anyhow::bail!("could not be sent: {}", unsent.join("; "));
    }

    if result.fired.is_empty() && errand_sent == 0 && !json {
        println!("Nothing due at {}.", now.format("%Y-%m-%d %H:%M"));
    }
    if json {
        println!(
            "{}",
            serde_json::json!({ "fired": result.fired.len(), "sent": sent, "errands_sent": errand_sent })
        );
    }
    Ok(())
}
