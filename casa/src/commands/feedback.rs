//! `wg feedback …` — the operable surface of the meal-feedback loop.
//!
//! The pure logic lives in [`crate::notify::meal_feedback`]; this module wires it
//! to the filesystem and the plan parser so the listener / gateway (and tests)
//! can drive the loop end to end:
//!
//! * `wg feedback ask`     — compose the rate-limited "how was dinner?" line
//!   for tonight's dish (from the plan), and record that the ask went out.
//! * `wg feedback record`  — route a family reply/reaction into a structured
//!   rating and append it to `plans/feedback.jsonl` (the durable memory).
//! * `wg feedback summary` — print the ratings digest the Sunday drafter reads
//!   (`--session` prints the warm one-liner for the personas' session summaries).
//!
//! Every path resolves `plans/` from the project root (the parent of `.wg`), the
//! same root the family commands read from.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{Local, NaiveDate, Utc};

use crate::notify::{family_plan, meal_feedback};

/// The project root that holds `plans/`. The graph dir is `<root>/.wg`, so when
/// `workgraph_dir` is a `.wg`/`.workgraph` subdir we step up to its parent;
/// otherwise we treat it as the root itself. (Mirrors the helper in
/// `commands::telegram` so the two agree on where `plans/` lives.)
/// Refuse to touch household state unless `workgraph_dir` really is a household's graph.
///
/// WHY (finding F3, measured 2026-10-17). `~/.wg` EXISTS on a developer's machine as a
/// user-level config dir — `config.toml`, `usage.log`, `launcher-history.jsonl`. So when
/// `wg feedback record` runs from a cwd outside any household, the dir resolves to that
/// user-level `.wg`, `project_root` steps up to `$HOME`, and the rating is appended to
/// `~/plans/feedback.jsonl` — a phantom household nothing ever reads. The command prints
/// `Recorded: … 😋 loved` and exits 0 while the family's ledger never sees the row.
///
/// That is the shape of R2 all over again (`run_send` printed "Message sent to chat …"
/// and wrote neither pane row nor receipt): a success message that does not correspond to
/// a durable write, in the half of the dinner loop that has never once fired in the wild.
///
/// `graph.jsonl` is the discriminator. A household's graph dir has one; the user-level
/// config dir does not. Measured both ways before this was written.
///
/// No family rating was ever lost to this — the listener runs from the household root, and
/// the only rows found in `~/plans/feedback.jsonl` were from probing it. It is a latent
/// fail-open, closed before it could cost anybody a rating.
fn ensure_household(workgraph_dir: &Path) -> Result<()> {
    if workgraph_dir.join("graph.jsonl").is_file() {
        return Ok(());
    }
    anyhow::bail!(
        "refusing to record household state: {} is not a household's graph (no graph.jsonl).\n\
         This looks like the user-level config dir, not a family's. A rating written here \n\
         would land in {}/plans/ where nothing reads it, and you would be told it worked.\n\
         Run this from the household directory, or point --workgraph-dir at its .wg.",
        workgraph_dir.display(),
        project_root(workgraph_dir).display(),
    )
}

fn project_root(workgraph_dir: &Path) -> PathBuf {
    match workgraph_dir.file_name().and_then(|n| n.to_str()) {
        Some(".wg") | Some(".workgraph") => workgraph_dir
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| workgraph_dir.to_path_buf()),
        _ => workgraph_dir.to_path_buf(),
    }
}

/// Resolve the date to reason about: an explicit `--today YYYY-MM-DD`, else the
/// local calendar day.
fn resolve_today(today: Option<&str>) -> Result<NaiveDate> {
    match today {
        Some(s) => NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
            .with_context(|| format!("--today must be YYYY-MM-DD, got '{s}'")),
        None => Ok(Local::now().date_naive()),
    }
}

/// Tonight's dish from the plan covering `day`, if any.
fn dish_for(root: &Path, day: NaiveDate) -> Option<String> {
    let plans = family_plan::load_plans(root);
    let plan = plans.iter().find(|p| p.covers(day))?;
    plan.meal_on(day).map(|m| m.dish.clone())
}

/// `wg feedback ask` — compose the (rate-limited) evening ask for tonight's
/// dinner and record that it was sent. Prints the family-voice line to stdout so
/// the listener can relay it; on a suppressed ask it prints nothing to send and
/// (in `--json`) reports why.
pub fn run_ask(
    workgraph_dir: &Path,
    dish: Option<&str>,
    today: Option<&str>,
    force: bool,
    dry_run: bool,
    json: bool,
    send: bool,
) -> Result<()> {
    run_ask_with(
        workgraph_dir,
        dish,
        today,
        force,
        dry_run,
        json,
        send,
        &|line: &str| deliver_via_telegram(workgraph_dir, line),
    )
}

/// The real delivery: hand the family-voice line to the configured Telegram bot
/// through `send_family_line`, which uses the SAME resolution `wg telegram send`
/// does — same default bot, same chat, same identity rules — and additionally
/// leaves the trace every other outbound family reply leaves: the conversation-pane
/// row and its receipt.
///
/// It used to call `run_send` directly, which is bare transport. That is why the
/// 2026-10-07 ask was delivered with no pane row and no durable evidence of
/// delivery (audit finding R2). The "Message sent to chat …" line is still printed:
/// an operator running this by hand sees delivery happen.
fn deliver_via_telegram(workgraph_dir: &Path, line: &str) -> Result<()> {
    crate::commands::telegram::send_family_line(workgraph_dir, line)
}

fn run_ask_with(
    workgraph_dir: &Path,
    dish: Option<&str>,
    today: Option<&str>,
    force: bool,
    dry_run: bool,
    json: bool,
    send: bool,
    deliver: &dyn Fn(&str) -> Result<()>,
) -> Result<()> {
    let root = project_root(workgraph_dir);
    let day = resolve_today(today)?;

    // Resolve the dish: explicit override, else tonight's plan meal.
    let dish = match dish {
        Some(d) if !d.trim().is_empty() => Some(d.trim().to_string()),
        _ => dish_for(&root, day),
    };
    let dish_str = dish.clone().unwrap_or_default();
    let none = if dish_str.is_empty() {
        Some("the plan has no dinner tonight")
    } else if meal_feedback::nobody_cooks(&dish_str) {
        Some("nobody cooks tonight")
    } else {
        None
    };
    if let Some(reason) = none.filter(|_| !force) {
        if json {
            println!("{}", serde_json::json!({ "sent": false, "reason": reason }));
        } else {
            println!("(no ask — {reason})");
        }
        return Ok(());
    }

    // The nag gate — unless the operator forces it.
    let ask_log = meal_feedback::ask_log_path_for(&root);
    let asks = meal_feedback::load_asks(&ask_log);
    let now = Utc::now().timestamp_millis();
    // The household's own UTC offset: the gate buckets by CIVIL day, and the dinner cron fires
    // at 01:00 UTC = 21:00 local on purpose. Bucketing by UTC there would split one evening
    // across two days — see meal_feedback::day_bucket.
    let tz_offset_ms = i64::from(Local::now().offset().local_minus_utc()) * 1000;
    let decision = meal_feedback::gate(&asks, now, tz_offset_ms);
    if !force && !decision.should_send() {
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "sent": false,
                    "reason": decision.reason(),
                })
            );
        } else {
            println!("(no ask — {})", decision.reason());
        }
        return Ok(());
    }

    let line = meal_feedback::compose_ask(&dish_str);

    if !dry_run {
        // DELIVER FIRST, RECORD ON SUCCESS. The ask ledger's contract is "an ask
        // went out", and the nag gate keys off it: two recorded-and-unanswered
        // asks put the house into backoff. So a ledger entry for an ask the family
        // never received is not a harmless bookkeeping slip — it manufactures the
        // family's silence, and the house goes quiet for good (KNOWN-GAPS #9:
        // the ask was composed and recorded while nothing was ever sent, which is
        // how 54 days of "two silent asks — backing off" happened). A failed
        // delivery therefore records NOTHING and exits non-zero, leaving the gate
        // free to try again next cycle. `--dry-run` never reaches this block, so
        // composing is always safe.
        if send {
            deliver(&line).context(
                "the ask could not be delivered — it was NOT recorded, so the gate may retry",
            )?;
        }
        let record = meal_feedback::AskRecord {
            ts: now,
            dish: dish_str.clone(),
            responded: false,
        };
        meal_feedback::append_ask(&ask_log, &record)
            .with_context(|| format!("failed to record ask in {}", ask_log.display()))?;
    }

    if json {
        println!(
            "{}",
            serde_json::json!({
                "sent": !dry_run,
                "dish": dish_str,
                "message": line,
                "forced": force,
            })
        );
    } else {
        println!("{line}");
    }
    Ok(())
}

/// `wg feedback record` — route a family reply into a rating and persist it.
/// `--dish` overrides the plan lookup (useful when the reply threads a specific
/// meal). A reply with no legible sentiment is reported and NOT recorded (we
/// never invent a rating).
pub fn run_record(
    workgraph_dir: &Path,
    rater: &str,
    reply: &str,
    dish: Option<&str>,
    today: Option<&str>,
    json: bool,
) -> Result<()> {
    // Fail CLOSED before anything is resolved, written or printed: a phantom household is
    // not an edge case to report afterwards, it is a write that must not happen.
    ensure_household(workgraph_dir)?;
    let root = project_root(workgraph_dir);
    let day = resolve_today(today)?;

    let dish = match dish {
        Some(d) if !d.trim().is_empty() => Some(d.trim().to_string()),
        _ => dish_for(&root, day),
    };
    let dish = match dish {
        Some(d) => d,
        None => {
            anyhow::bail!(
                "could not determine which dish this rates — pass --dish (no plan meal for {day})"
            );
        }
    };

    let parsed = meal_feedback::parse_rating_reply(reply);
    let (verdict, note) = match parsed {
        Some(v) => v,
        None => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "recorded": false, "reason": "no legible rating in reply" })
                );
            } else {
                println!("(no rating recorded — the reply carried no clear thumbs-up/down)");
            }
            return Ok(());
        }
    };

    let rating = meal_feedback::MealRating {
        ts: Utc::now().timestamp_millis(),
        dish: dish.clone(),
        rater: rater.trim().to_string(),
        verdict,
        note: note.clone(),
    };
    let path = meal_feedback::feedback_path_for(&root);
    meal_feedback::append_rating(&path, &rating)
        .with_context(|| format!("failed to record rating in {}", path.display()))?;

    // The family engaged — flip the latest ask to answered so the gate reopens.
    let ask_log = meal_feedback::ask_log_path_for(&root);
    // Only an ask about THIS evening may be marked answered — see ask_a_rating_may_answer.
    // A rating for a night the house never asked about must leave the ledger alone rather than
    // falsify it, which is what the old newest-ts flip did.
    let tz_offset_ms = i64::from(Local::now().offset().local_minus_utc()) * 1000;
    let _ = meal_feedback::mark_ask_answered(&ask_log, &rating.dish, rating.ts, tz_offset_ms);

    if json {
        println!(
            "{}",
            serde_json::json!({
                "recorded": true,
                "dish": dish,
                "rater": rating.rater,
                "verdict": verdict.as_str(),
                "note": note,
            })
        );
    } else {
        println!(
            "Recorded: {} rated \"{}\" {} {}",
            rating.rater,
            dish,
            verdict.emoji(),
            verdict.as_str()
        );
    }
    Ok(())
}

/// `wg feedback summary` — print the ratings digest. Default is the plan briefing
/// (the block the Sunday drafter consumes); `--session` prints the warm one-liner
/// for the personas' session summaries. `--json` returns structured winners/losers.
pub fn run_summary(workgraph_dir: &Path, session: bool, json: bool) -> Result<()> {
    let root = project_root(workgraph_dir);
    let path = meal_feedback::feedback_path_for(&root);
    let ratings = meal_feedback::load_ratings(&path);

    if json {
        let winners: Vec<_> = meal_feedback::winners(&ratings)
            .into_iter()
            .map(|d| serde_json::json!({ "dish": d.dish, "score": d.score, "count": d.count, "notes": d.notes }))
            .collect();
        let losers: Vec<_> = meal_feedback::losers(&ratings)
            .into_iter()
            .map(|d| serde_json::json!({ "dish": d.dish, "score": d.score, "count": d.count, "notes": d.notes }))
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "ratings": ratings.len(),
                "winners": winners,
                "losers": losers,
                "briefing": meal_feedback::render_plan_briefing(&ratings),
                "session_note": meal_feedback::render_session_note(&ratings),
            })
        );
        return Ok(());
    }

    let text = if session {
        meal_feedback::render_session_note(&ratings)
    } else {
        meal_feedback::render_plan_briefing(&ratings)
    };
    if text.is_empty() {
        println!("(no dinner ratings yet)");
    } else {
        print!("{text}");
        if !text.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::telegram;

    /// A week whose Tuesday dinner is the one the family is answering about.
    const PLAN: &str = "\
# Family week · 2026-W29 · Week of Monday July 13 – Sunday July 19

**Week of Monday 2026-07-13 to Sunday 2026-07-19**
**Status:** PUBLISHED

## 1. Dinners (planner → cook)

| Day | Slot | Dinner | Prep |
|-----|------|--------|------|
| Mon 07-13 | Vegetarian | Chickpea curry | ~35 min |
| Tue 07-14 | Fish | Baked salmon | ~30 min |
";

    fn scratch_with_plan() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let plans = dir.path().join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(plans.join("2026-W29-family-plan.md"), PLAN).unwrap();
        // A HOUSEHOLD, not just a directory with a plan in it. `ensure_household` refuses to
        // write household state into a dir that carries no graph, because on a real machine
        // `~/.wg` exists as the USER-level config dir and the fallback used to land ratings in
        // `~/plans/` while printing success (F3). These tests exercise the household path, so
        // the fixture has to be one — a fixture that cannot satisfy the production precondition
        // would only prove the precondition is untestable.
        std::fs::write(dir.path().join("graph.jsonl"), "").unwrap();
        dir
    }

    /// A raw update in the exact wire shape Telegram sends for a reaction. Written out in full
    /// rather than built from a helper, because the SHAPE is half of what this test is about: the
    /// decoder is pinned to the real field names, not to a convenient approximation of them.
    fn reaction_update(message_id: i64, emoji: &str) -> serde_json::Value {
        serde_json::json!({
            "update_id": 900,
            "message_reaction": {
                "chat": { "id": -1001234567890_i64, "type": "group" },
                "message_id": message_id,
                "user": { "id": 42, "username": "theo" },
                "date": 1_752_500_000_i64,
                "new_reaction": [ { "type": "emoji", "emoji": emoji } ]
            }
        })
    }

    /// THE FLIP, end to end and hermetically: a real Telegram reaction — the wire shape the
    /// listener actually receives — through the REAL decoder, into a real rating, and onto the
    /// RIGHT evening of the ask ledger.
    ///
    /// This is the half of the dinner loop that can be proved without a live family. The other
    /// half — one real ask and one real thumb in the real group — is Theo's, and cannot be
    /// simulated here without lying about what was proved.
    /// F3: the fail-open this closes. A cwd that is not a household must not be told its
    /// rating was recorded — on a real machine the fallback resolved to the user-level `~/.wg`
    /// and appended to `~/plans/feedback.jsonl`, printing `Recorded: … 😋 loved` and exiting 0
    /// while the family's ledger never saw the row. Same shape as R2's `run_send`.
    #[test]
    fn a_cwd_that_is_not_a_household_refuses_instead_of_reporting_success() {
        // A plan, but no graph — exactly the user-level config dir's shape.
        let dir = tempfile::tempdir().unwrap();
        let plans = dir.path().join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(plans.join("2026-W29-family-plan.md"), PLAN).unwrap();

        let err = run_record(
            dir.path(),
            "Theo",
            "loved it",
            Some("Baked salmon"),
            Some("2026-07-14"),
            false,
        )
        .expect_err("recording into a non-household must be an ERROR, not a cheerful no-op");
        let msg = err.to_string();
        assert!(
            msg.contains("not a household"),
            "the refusal must say why: {msg}"
        );
        assert!(
            msg.contains("graph.jsonl"),
            "and name the discriminator: {msg}"
        );

        // And it must have written NOTHING — the whole point is that no phantom ledger appears.
        assert!(
            !meal_feedback::feedback_path_for(dir.path()).exists(),
            "a refused record must leave no ratings file behind",
        );
    }

    #[test]
    fn a_thumb_reaction_reaches_a_rating_on_the_right_evening() {
        let dir = scratch_with_plan();
        let root = dir.path();

        // The ledger holds an OLD ask (well out of range) and the one the thumb actually answers.
        // Timestamps are relative to the real clock because `run_record` stamps the rating with
        // `Utc::now()` — the one input a file-level test cannot pin without changing production
        // code to suit the test.
        let now_ms = Utc::now().timestamp_millis();
        let hour_ms = 60 * 60 * 1000;
        let day_ms = 24 * hour_ms;
        let ask_log = meal_feedback::ask_log_path_for(root);
        meal_feedback::append_ask(
            &ask_log,
            &meal_feedback::AskRecord {
                ts: now_ms - 20 * day_ms,
                dish: "Roast chicken".into(),
                responded: false,
            },
        )
        .unwrap();
        meal_feedback::append_ask(
            &ask_log,
            &meal_feedback::AskRecord {
                ts: now_ms - hour_ms,
                dish: "Baked salmon".into(),
                responded: false,
            },
        )
        .unwrap();

        // 1. THE EAR. A reaction carries no text, so the emoji IS the body — and its message_id is
        //    the message reacted TO, which must ride as `reply_to` or the answer cannot be tied to
        //    the ask. Before KNOWN-GAPS #9 was closed this returned None: `allowed_updates` never
        //    subscribed `message_reaction`, and this function had no branch for it.
        let msg = telegram::decode_update(&reaction_update(555, "👍"), "telegram:nora")
            .expect("a thumb on the dinner ask must decode — the ear was the bug");
        assert_eq!(msg.body, "👍", "the emoji is the body");
        assert_eq!(
            msg.reply_to.as_ref().map(|m| m.0.as_str()),
            Some("555"),
            "the reaction's message_id is the ask it answers"
        );
        assert!(!msg.sender_is_bot, "a family member's thumb is not a bot's");
        assert!(
            msg.message_id.is_none(),
            "a reaction is not itself a message"
        );

        // 2. THE FLIP. The decoded body goes through the SAME routing a typed reply takes.
        run_record(root, &msg.sender, &msg.body, None, Some("2026-07-14"), true)
            .expect("recording a legible thumb must not fail");

        // 3. What landed is one rating, for TONIGHT'S dish, and a LIKED one.
        let ratings = meal_feedback::load_ratings(&meal_feedback::feedback_path_for(root));
        assert_eq!(ratings.len(), 1, "exactly one rating — not zero, not two");
        assert_eq!(
            ratings[0].dish, "Baked salmon",
            "the dish came from the plan"
        );
        assert_eq!(
            ratings[0].verdict,
            meal_feedback::Verdict::Liked,
            "👍 is a Liked"
        );

        // 4. AND THE RIGHT EVENING WAS FLIPPED. This is the assertion that makes the rest mean
        //    something: a flip is only correct if it lands on the ask the family actually answered.
        //    The old newest-ts flip marked whatever ask was most recent, which falsifies the ledger
        //    the gate reads — the house would believe it had been answered when it had not.
        let asks = meal_feedback::load_asks(&ask_log);
        assert_eq!(asks.len(), 2);
        assert!(
            asks[1].responded,
            "last night's ask — the one the thumb answered — must flip"
        );
        assert!(
            !asks[0].responded,
            "an ask from 20 days ago must NOT be flipped by tonight's thumb"
        );
    }

    /// A DEGRADED EVENT MUST NOT BECOME ENGAGEMENT — asserted in the only place that matters:
    /// the ledger must be left exactly as it was.
    #[test]
    fn a_reaction_that_is_not_an_answer_never_records_one() {
        // The wire names the new reactions `new_reaction`. A payload that misspells it must decode
        // to NOTHING: a decoder that fuzzily "finds something" would turn a malformed update into
        // family-visible engagement that never happened — which is worse than missing it, because
        // nothing downstream can tell the difference afterwards.
        let wrong_field = serde_json::json!({
            "update_id": 901,
            "message_reaction": {
                "chat": { "id": -1001234567890_i64 },
                "message_id": 555,
                "user": { "id": 42, "username": "theo" },
                "new_reactions": [ { "type": "emoji", "emoji": "👍" } ]
            }
        });
        assert!(
            telegram::decode_update(&wrong_field, "telegram:nora").is_none(),
            "a misnamed field must not decode into a rating"
        );

        // A thumb REMOVED carries no emoji, and an un-thumb is not an answer.
        let removed = serde_json::json!({
            "update_id": 902,
            "message_reaction": {
                "chat": { "id": -1001234567890_i64 },
                "message_id": 555,
                "user": { "id": 42, "username": "theo" },
                "new_reaction": []
            }
        });
        assert!(
            telegram::decode_update(&removed, "telegram:nora").is_none(),
            "an un-thumb must not fake engagement"
        );

        // A non-emoji reaction type is not a sentiment we can read.
        let custom = serde_json::json!({
            "update_id": 903,
            "message_reaction": {
                "chat": { "id": -1001234567890_i64 },
                "message_id": 555,
                "user": { "id": 42, "username": "theo" },
                "new_reaction": [ { "type": "custom_emoji", "custom_emoji_id": "5368324170671202286" } ]
            }
        });
        assert!(telegram::decode_update(&custom, "telegram:nora").is_none());

        // And the ledger is untouched by a rating for a night the house never asked about: the
        // flip must leave it ALONE rather than mark the nearest ask answered.
        let dir = scratch_with_plan();
        let root = dir.path();
        let ask_log = meal_feedback::ask_log_path_for(root);
        meal_feedback::append_ask(
            &ask_log,
            &meal_feedback::AskRecord {
                ts: 1_752_400_000_000,
                dish: "Roast chicken".into(),
                responded: false,
            },
        )
        .unwrap();
        let flipped =
            meal_feedback::mark_ask_answered(&ask_log, "Baked salmon", 1_752_900_000_000, 0)
                .unwrap();
        assert!(!flipped, "no ask about that evening — nothing to flip");
        assert!(
            meal_feedback::load_asks(&ask_log)
                .iter()
                .all(|a| !a.responded),
            "the ledger must be byte-for-byte as it was"
        );
        assert!(
            meal_feedback::load_ratings(&meal_feedback::feedback_path_for(root)).is_empty(),
            "no rating was invented for a night nobody asked about"
        );
    }

    // ── `--send`: the ask must ARRIVE before the ledger says it did ────────────
    // The loop's missing delivery step (2026-10-05). `wg feedback ask` composed and
    // recorded while nothing ever delivered the line to the group, so the family
    // could never answer, two recorded asks made them look silent, and the gate
    // backed off for good — 54 days of "two silent asks in a row — backing off".
    // These pin the fix's contract: DELIVER FIRST, RECORD ON SUCCESS, and the
    // flag changes nothing about the compose-only behavior it extends.

    #[test]
    fn a_failed_delivery_records_no_ask_so_the_gate_may_retry() {
        let dir = scratch_with_plan();
        let root = dir.path();
        let res = run_ask_with(
            root,
            Some("Baked salmon"),
            Some("2026-07-14"),
            true,  // force: prove the send step even when the gate allows
            false, // not a dry run
            false,
            true, // --send
            &|_line| anyhow::bail!("telegram unavailable"),
        );
        assert!(res.is_err(), "a failed delivery must fail the command");
        assert!(
            res.unwrap_err().to_string().contains("NOT recorded"),
            "the error must say the ask was not recorded, so an operator knows the gate is free to retry"
        );
        assert!(
            meal_feedback::load_asks(&meal_feedback::ask_log_path_for(root)).is_empty(),
            "a ledger entry for an ask the family never received would manufacture the family's \
             silence — the exact 54-day death"
        );
    }

    #[test]
    fn a_delivered_ask_is_recorded_exactly_once() {
        let dir = scratch_with_plan();
        let root = dir.path();
        let delivered = std::cell::Cell::new(0);
        run_ask_with(
            root,
            Some("Baked salmon"),
            Some("2026-07-14"),
            true,
            false,
            false,
            true,
            &|line| {
                assert!(
                    line.to_lowercase().contains("baked salmon"),
                    "the delivered line must be the composed ask (dish folded to speech): {line}"
                );
                assert!(
                    line.contains('👍'),
                    "the delivered line must be the family-voice ask, not a bare dish name"
                );
                delivered.set(delivered.get() + 1);
                Ok(())
            },
        )
        .expect("a successful delivery records the ask");
        assert_eq!(delivered.get(), 1, "exactly one delivery");
        let asks = meal_feedback::load_asks(&meal_feedback::ask_log_path_for(root));
        assert_eq!(asks.len(), 1, "exactly one ask recorded");
        assert_eq!(asks[0].dish, "Baked salmon");
        assert!(!asks[0].responded, "a fresh ask starts unanswered");
    }

    #[test]
    fn without_send_the_command_still_records_without_delivering() {
        // The compose-and-record behavior the cron task ran on for months must be
        // untouched: `--send` extends it, it does not replace it.
        let dir = scratch_with_plan();
        let root = dir.path();
        let delivered = std::cell::Cell::new(0);
        run_ask_with(
            root,
            Some("Baked salmon"),
            Some("2026-07-14"),
            true,
            false,
            false,
            false, // no --send
            &|_line| {
                delivered.set(delivered.get() + 1);
                Ok(())
            },
        )
        .expect("compose-and-record is unchanged");
        assert_eq!(delivered.get(), 0, "nothing is delivered without --send");
        assert_eq!(
            meal_feedback::load_asks(&meal_feedback::ask_log_path_for(root)).len(),
            1,
            "the ask is still recorded, as before"
        );
    }

    /// THE ASK MUST SURVIVE ITS OWN DELIVERY GATE, BYTE FOR BYTE.
    ///
    /// `send_family_line` wraps the send with `GuardPolicy::Enforce`, which applies
    /// `enforce_family_voice`. That gate exists to strip jargon and off-roster names from
    /// family-visible copy — but it is a REWRITER, and the one line the whole dinner loop
    /// depends on now passes through it. A silent rewrite here would change what the family
    /// is asked without changing anything that is tested.
    ///
    /// (This also records a correction: the worry was that `Enforce` might let the
    /// anti-fabrication CLAIM policy refuse the ask, the way it produced a false refusal on a
    /// grounded time in flow 42. It cannot — `Enforce` is the family-voice gate, a different
    /// mechanism. The real risk is this one: quiet copy-editing.)
    #[test]
    fn the_composed_ask_survives_the_family_voice_gate_untouched() {
        use crate::notify::grounding::{FamilyVoiceRoster, enforce_family_voice};
        let roster = FamilyVoiceRoster::from_names(
            ["Nora", "Bruno", "Coach Mira", "Otto"],
            ["Household Member"],
        );
        for dish in [
            "Garlicky white beans on toast with chilli and lemon",
            "Cod baked from frozen in tomato, olives and capers, with rice",
            "Sicilian sardines",
            "",
        ] {
            let ask = meal_feedback::compose_ask(dish);
            assert_eq!(
                enforce_family_voice(&ask, &roster),
                ask,
                "the family-voice gate rewrote the dinner ask for dish {dish:?}"
            );
        }
    }

    #[test]
    fn dry_run_with_send_neither_delivers_nor_records() {
        let dir = scratch_with_plan();
        let root = dir.path();
        let delivered = std::cell::Cell::new(0);
        run_ask_with(
            root,
            Some("Baked salmon"),
            Some("2026-07-14"),
            true,
            true, // dry run: compose only
            false,
            true, // even with --send
            &|_line| {
                delivered.set(delivered.get() + 1);
                Ok(())
            },
        )
        .expect("composing is always safe");
        assert_eq!(delivered.get(), 0, "a dry run must never deliver");
        assert!(
            meal_feedback::load_asks(&meal_feedback::ask_log_path_for(root)).is_empty(),
            "a dry run must never record"
        );
    }

    /// THE LISTENER'S HALF, END TO END FROM THE WIRE (KNOWN-GAPS Finding C, closed
    /// 2026-10-06). Both ears — a TYPED 👍 and a TAPPED reaction — decode to a body,
    /// and that body must flow through the same record gate the listener now calls:
    /// a real ask about this evening, answered by the message itself, no operator.
    /// The reaction ear only fires live once the family's bots are group
    /// administrators (Telegram's rule), but the WIRE SHAPE is provable today.
    #[test]
    fn both_ears_feed_the_listener_s_record_gate() {
        let now_ms = Utc::now().timestamp_millis();

        // 1. THE TYPED EAR — the ear the family has TODAY. A real Telegram message
        //    whose text IS the thumb, decoded by the real decoder, recorded by the
        //    listener's gate against tonight's open ask. No operator anywhere.
        let dir_a = scratch_with_plan();
        let root_a = dir_a.path();
        let ask_log_a = meal_feedback::ask_log_path_for(root_a);
        meal_feedback::append_ask(
            &ask_log_a,
            &meal_feedback::AskRecord {
                ts: now_ms - 3_600_000,
                dish: "Baked salmon".into(),
                responded: false,
            },
        )
        .unwrap();
        let typed = serde_json::json!({
            "update_id": 910,
            "message": {
                "message_id": 77,
                "from": { "username": "theo" },
                "chat": { "id": -1001234567890_i64, "type": "supergroup" },
                "date": 1_752_500_000_i64,
                "text": "👍"
            }
        });
        let msg = telegram::decode_update(&typed, "telegram:nora")
            .expect("a typed 👍 must decode — it is the ear the family has TODAY");
        assert_eq!(msg.body, "👍");
        let typed_rating =
            meal_feedback::maybe_record_rating_reply(root_a, "Theo", &msg.body, now_ms, 0)
                .expect("clean append")
                .expect("the typed thumb records itself against tonight's open ask");
        assert_eq!(typed_rating.dish, "Baked salmon");
        assert!(
            meal_feedback::load_asks(&ask_log_a)
                .iter()
                .all(|a| a.responded),
            "the ask the thumb answered is now answered"
        );

        // 2. THE REACTION EAR — the KNOWN-GAPS #9 wire shape (fires live once the
        //    family's bots are group administrators). A FRESH scratch and ask, so
        //    this proves the gate records a tapped thumb on its own merits rather
        //    than leaning on the first ear's leftovers — and cannot pass on the
        //    idempotence gate, which would rightly refuse a second answer to the
        //    same ask.
        let dir_b = scratch_with_plan();
        let root_b = dir_b.path();
        let ask_log_b = meal_feedback::ask_log_path_for(root_b);
        meal_feedback::append_ask(
            &ask_log_b,
            &meal_feedback::AskRecord {
                ts: now_ms - 3_600_000,
                dish: "Chickpea curry".into(),
                responded: false,
            },
        )
        .unwrap();
        let react = telegram::decode_update(&reaction_update(555, "👍"), "telegram:nora")
            .expect("a tapped thumb must decode — the ear for the day the bots are admins");
        assert_eq!(
            react.body, "👍",
            "the emoji IS the body — both ears speak the same body"
        );
        let react_rating =
            meal_feedback::maybe_record_rating_reply(root_b, "Elliot", &react.body, now_ms, 0)
                .expect("clean append")
                .expect("the reaction records itself through the identical gate");
        assert_eq!(react_rating.dish, "Chickpea curry");
        assert_eq!(react_rating.rater, "Elliot");
        assert!(
            meal_feedback::load_asks(&ask_log_b)
                .iter()
                .all(|a| a.responded),
            "the ask the reaction answered is now answered"
        );
    }
}
