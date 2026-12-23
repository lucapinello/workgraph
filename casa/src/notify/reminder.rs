//! The reminder engine: turns the weekly plan (and ad-hoc asks) from a document
//! into a service that actually **reaches** a human at the right time.
//!
//! # What fires
//!
//! Two sources feed one scheduler:
//!
//! * **Plan reminders** — rows in a plan's `## 3. Calendar` table shaped like a
//!   reminder, e.g. `| Tue 07-14 | 19:30 | ⏰ Reminder: Theo PT check-in | Otto |`.
//!   [`Reminder::from_calendar_event`] recognises the `⏰` / `Reminder:` shape,
//!   pulls out the recipient (first known family member named in the row), the
//!   owning voice (the Source column), the due wall-clock time, and a clean body.
//! * **Ad-hoc reminders** — "Otto remind me Thursday to defrost the trout" typed
//!   in Telegram. [`parse_reminder_intent`] detects the `remind` keyword plus a
//!   time expression and produces the same [`Reminder`] shape, persisted to the
//!   ad-hoc store so a later scheduler tick fires it.
//!
//! # Exactly once, restart-safe
//!
//! Every fired (or deliberately dropped) reminder is written to a persistent
//! [`FiredLog`] (`<root>/.casa/reminders-state.json`) **before** the DM is sent,
//! keyed by the reminder's stable [`Reminder::id`]. A restarted scheduler reads
//! the log and never re-fires an id it has already handled — the same
//! record-before-act discipline the cross-bot dedupe uses, made durable.
//!
//! # Missed while down
//!
//! A reminder whose due time passed while the scheduler was down still fires when
//! it comes back **if it is less than [`FirePolicy::late_max`] (2h) late**, tagged
//! `(late)` for honesty. Anything older is dropped (and logged) rather than
//! firing a stale nag hours after it mattered.
//!
//! Everything here is pure over an injected `now` (a wall-clock [`NaiveDateTime`]
//! in the family's timezone), so the whole fire/exactly-once/restart/late
//! behaviour is unit-testable without a clock, a filesystem, or a live bot.

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::atomic_file::write_atomic;
use crate::notify::family_plan::{CalendarEvent, PlanDoc};
use crate::notify::ownership::OwnerMap;
use crate::notify::plain_apostrophes;

/// The alarm-clock emoji that prefixes a reminder, both in the plan and the DM.
const ALARM: char = '\u{23f0}';

/// Where a reminder originated — a plan calendar row, or an ad-hoc chat ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderSource {
    /// A `⏰ Reminder:` row in a weekly plan's calendar table.
    Plan,
    /// Registered from a Telegram "remind me …" message.
    AdHoc,
}

/// One reminder the engine can fire: who to reach, when, in whose voice, and with
/// what body. Independent of timezone — `due` is wall-clock in the family's local
/// zone and is compared against a `now` supplied in that same zone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reminder {
    /// Stable de-dupe key. Two ticks (or two processes across a restart) that see
    /// the *same* reminder derive the *same* id, so the [`FiredLog`] fires it once.
    pub id: String,
    /// Wall-clock instant the reminder is due (family-local time).
    pub due: NaiveDateTime,
    /// Display name of the human to DM, e.g. `"Theo"`. Empty when the row named
    /// no known member (the caller then falls back to the group).
    pub recipient: String,
    /// The voice/bot that owns and sends the reminder, e.g. `"otto"`.
    pub bot: String,
    /// The clean reminder body (no leading emoji, no `Reminder:` label), e.g.
    /// `"Theo PT check-in (if unanswered)"` or `"Defrost the trout"`.
    pub text: String,
    /// Where it came from.
    pub source: ReminderSource,
}

impl Reminder {
    /// Build a plan reminder from a calendar row, or `None` when the row is not
    /// reminder-shaped (no `⏰` and no `Reminder:` label) or has no usable time.
    ///
    /// `week_code` scopes the derived id to its plan week; `members` is the list
    /// of known family display names used to pick the recipient (first one named
    /// in the row).
    pub fn from_calendar_event(
        week_code: &str,
        ev: &CalendarEvent,
        members: &[String],
        owners: &OwnerMap,
    ) -> Option<Reminder> {
        if !is_reminder_event(&ev.event) {
            return None;
        }
        let due_date = ev.date?;
        let time = parse_clock(&ev.time)?;
        let due = due_date.and_time(time);
        let body = clean_reminder_body(&ev.event);
        let recipient = first_member(&ev.event, members).unwrap_or_default();
        let bot = resolve_plan_source(&ev.source, owners)?;
        // Stable id: week + date + time + a hash of the body, so a re-parse of the
        // same plan yields the same key (exactly-once across restarts) but two
        // different reminder rows never collide.
        let id = format!(
            "plan:{}:{}:{}:{:016x}",
            week_code,
            due_date.format("%Y-%m-%d"),
            ev.time.replace(':', ""),
            hash64(&body),
        );
        Some(Reminder {
            id,
            due,
            recipient,
            bot,
            text: body,
            source: ReminderSource::Plan,
        })
    }

    /// The family-voice DM body for a firing. `late` prepends an honest `(late)`
    /// tag; otherwise it reads exactly like the plan: `⏰ <body>`.
    pub fn message(&self, late: bool) -> String {
        if late {
            format!("{ALARM} (late) {}", self.text)
        } else {
            format!("{ALARM} {}", self.text)
        }
    }
}

/// The reminders in all plans, without those that are long past at `now`. A row counts by its own
/// date: which week's plan it is in does not matter, nor whether there is a plan for this week.
pub fn reminders_from_plans(
    plans: &[PlanDoc],
    members: &[String],
    owners: &OwnerMap,
    now: NaiveDateTime,
) -> Vec<Reminder> {
    plans
        .iter()
        .flat_map(|plan| reminders_from_plan(plan, members, owners))
        .filter(|r| r.due > now - Duration::days(7))
        .collect()
}

/// Collect every reminder-shaped row in a parsed plan into [`Reminder`]s.
pub fn reminders_from_plan(plan: &PlanDoc, members: &[String], owners: &OwnerMap) -> Vec<Reminder> {
    plan.calendar
        .iter()
        .filter_map(|ev| Reminder::from_calendar_event(&plan.week_code, ev, members, owners))
        .collect()
}

/// True when a calendar Event cell is shaped like a reminder: it either carries
/// the `⏰` alarm emoji or an explicit `Reminder:` label.
pub fn is_reminder_event(event: &str) -> bool {
    event.contains(ALARM) || event.to_ascii_lowercase().contains("reminder")
}

/// Strip the leading `⏰` emoji and any `Reminder:` label from a plan event so the
/// DM body reads cleanly. `"⏰ Reminder: Theo PT check-in"` → `"Theo PT check-in"`.
pub(super) fn clean_reminder_body(event: &str) -> String {
    let mut s = event.trim();
    // Drop a leading alarm emoji (and stray whitespace).
    s = s.trim_start_matches(ALARM).trim();
    // Drop a leading "Reminder:" / "reminder -" label, case-insensitively.
    let low = s.to_ascii_lowercase();
    if let Some(rest) = low.strip_prefix("reminder") {
        let cut = s.len() - rest.len();
        let after = s[cut..].trim_start();
        let after = after
            .trim_start_matches(|c: char| c == ':' || c == '-' || c == '\u{2014}')
            .trim();
        s = after;
    }
    s.to_string()
}

/// Resolve a plan Source cell to one stable household persona id.
///
/// Plan authors write display text, which may contain spaces and may change over
/// time. Preserve the first authored reference (before plan annotations such as
/// `/`, `(`, `§`, or `→`) and resolve it through the current household roster.
/// A non-empty unknown or ambiguous reference is rejected rather than guessed
/// from roster order. An empty Source remains empty so delivery may use only the
/// recipient's explicit bot binding.
///
/// `pub(crate)` so the errand engine ([`crate::notify::errand`]) uses the exact
/// same stable-identity rule.
pub(crate) fn resolve_plan_source(source: &str, owners: &OwnerMap) -> Option<String> {
    if source.trim().is_empty() {
        return Some(String::new());
    }
    let reference = source
        .split(['/', '(', '\u{00a7}', '\u{2192}'])
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("");
    owners
        .resolve_unique_persona_ref(reference)
        .map(str::to_string)
}

/// Find the first known member display name that appears in `text`, matched
/// case-insensitively on a word boundary-ish basis.
///
/// `pub(crate)` so the errand engine reuses the identical person-resolution rule
/// to pull the runner out of a `🛒 Market run (Theo)` row.
pub(crate) fn first_member(text: &str, members: &[String]) -> Option<String> {
    let low = text.to_ascii_lowercase();
    members
        .iter()
        .filter(|m| !m.is_empty())
        .find(|m| contains_word(&low, &m.to_ascii_lowercase()))
        .cloned()
}

/// Whole-word-ish containment: `name` occurs in `hay` not flanked by other
/// alphanumerics (so `"theo"` matches `"Theo PT"` but not `"theodore"`).
fn contains_word(hay: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let bytes = hay.as_bytes();
    let mut from = 0;
    while let Some(pos) = hay[from..].find(name) {
        let start = from + pos;
        let end = start + name.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Parse a `HH:MM` (or `H:MM`) clock cell into a [`NaiveTime`]; `None` when empty
/// or unparseable. `pub(crate)` — the errand engine parses the market-run Time
/// cell with the same rule.
pub(crate) fn parse_clock(cell: &str) -> Option<NaiveTime> {
    let c = cell.trim();
    if c.is_empty() {
        return None;
    }
    NaiveTime::parse_from_str(c, "%H:%M")
        .ok()
        .or_else(|| NaiveTime::parse_from_str(c, "%H.%M").ok())
}

/// A `u64` hash of a string, used to keep reminder ids compact and stable.
/// `pub(crate)` so errand ids share the same compact stable-hash scheme.
pub(crate) fn hash64(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

// ---------------------------------------------------------------------------
// Fire policy + decision
// ---------------------------------------------------------------------------

/// The windows that decide whether a due reminder fires on time, fires late, or
/// is dropped as stale.
#[derive(Debug, Clone, Copy)]
pub struct FirePolicy {
    /// A reminder fired within this of its due time is "on time" (no `(late)`
    /// tag) — absorbs the scheduler's tick jitter.
    pub on_time_grace: Duration,
    /// The oldest a missed reminder may be and still fire (tagged `(late)`).
    /// Anything older is dropped.
    pub late_max: Duration,
}

impl Default for FirePolicy {
    fn default() -> Self {
        Self {
            on_time_grace: Duration::minutes(2),
            late_max: Duration::hours(2),
        }
    }
}

/// What a single reminder should do at `now`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireDecision {
    /// Due in the future — leave it alone.
    Pending,
    /// Send it now. `late` is true when it is past `on_time_grace` (fire with the
    /// honest `(late)` tag).
    Fire { late: bool },
    /// Too old (> `late_max`) — consume it silently with a log line, never send.
    Drop,
}

/// Decide what a reminder due at `due` should do at `now` under `policy`.
pub fn decide(due: NaiveDateTime, now: NaiveDateTime, policy: &FirePolicy) -> FireDecision {
    if now < due {
        return FireDecision::Pending;
    }
    let late_by = now - due;
    if late_by <= policy.on_time_grace {
        FireDecision::Fire { late: false }
    } else if late_by <= policy.late_max {
        FireDecision::Fire { late: true }
    } else {
        FireDecision::Drop
    }
}

/// One reminder selected to actually send this tick.
#[derive(Debug, Clone)]
pub struct Firing {
    /// The reminder to send.
    pub reminder: Reminder,
    /// Whether it fires with the `(late)` honesty tag.
    pub late: bool,
}

impl Firing {
    /// The exact DM text to send.
    pub fn message(&self) -> String {
        self.reminder.message(self.late)
    }
}

/// The outcome of one scheduler tick: what to send, and what was dropped as stale
/// (so the caller can log it — "the plan said 19:30, it's now past 22:00, skip").
#[derive(Debug, Clone, Default)]
pub struct TickResult {
    /// Reminders to send now, in due order.
    pub fired: Vec<Firing>,
    /// Reminders dropped as too-late this tick (already recorded consumed).
    pub dropped: Vec<Reminder>,
}

/// Run one scheduler tick over `reminders` at `now`, recording every fired or
/// dropped id into `log` (so a restart never repeats them). Returns what to send.
///
/// The log is mutated **in memory**; the caller persists it with [`FiredLog::save`]
/// *before* actually sending, giving restart-safe exactly-once (record-before-act).
pub fn tick(
    reminders: &[Reminder],
    log: &mut FiredLog,
    now: NaiveDateTime,
    policy: &FirePolicy,
) -> TickResult {
    let mut result = TickResult::default();
    for r in reminders {
        if log.contains(&r.id) {
            continue; // already fired or dropped in an earlier tick / before restart
        }
        match decide(r.due, now, policy) {
            FireDecision::Pending => {}
            FireDecision::Fire { late } => {
                log.record(
                    &r.id,
                    now,
                    if late { Outcome::Late } else { Outcome::OnTime },
                );
                result.fired.push(Firing {
                    reminder: r.clone(),
                    late,
                });
            }
            FireDecision::Drop => {
                log.record(&r.id, now, Outcome::Dropped);
                result.dropped.push(r.clone());
            }
        }
    }
    result.fired.sort_by_key(|f| f.reminder.due);
    result
}

// ---------------------------------------------------------------------------
// Persistent fired-log (exactly-once, restart-safe)
// ---------------------------------------------------------------------------

/// How a reminder id was consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Fired within the on-time grace.
    OnTime,
    /// Fired late (missed-while-down, within the late window).
    Late,
    /// Dropped as stale (older than the late window).
    Dropped,
}

/// One recorded firing/drop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiredEntry {
    /// Wall-clock instant it was handled (ISO, family-local).
    pub at: String,
    /// What happened.
    pub outcome: Outcome,
}

/// The durable "already handled" set — reminder id → outcome. Persisted as JSON
/// so a restarted scheduler never re-fires. This is the exactly-once backbone.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FiredLog {
    #[serde(default)]
    entries: BTreeMap<String, FiredEntry>,
}

impl FiredLog {
    /// Standard on-disk path: `<root>/.casa/reminders-state.json`.
    pub fn path(root: &Path) -> PathBuf {
        root.join(".casa").join("reminders-state.json")
    }

    /// Load the log from `path`, or an empty log when it does not exist / is empty.
    /// A corrupt file yields an empty log rather than erroring — a lost log at
    /// worst re-fires within-window reminders, never crashes the scheduler.
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(s) if !s.trim().is_empty() => serde_json::from_str(&s).unwrap_or_default(),
            _ => Self::default(),
        }
    }

    /// Persist the log atomically to `path` (creating `.casa/` as needed).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string());
        write_atomic(path, json.as_bytes())
    }

    /// Whether this id has already been fired or dropped.
    pub fn contains(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    /// Look up how an id was handled, if at all.
    pub fn outcome(&self, id: &str) -> Option<Outcome> {
        self.entries.get(id).map(|e| e.outcome)
    }

    /// Record an id as handled at `now` with `outcome`. Idempotent — re-recording
    /// keeps the first entry (the true first-fire time).
    pub fn record(&mut self, id: &str, now: NaiveDateTime, outcome: Outcome) {
        self.entries.entry(id.to_string()).or_insert(FiredEntry {
            at: now.format("%Y-%m-%dT%H:%M:%S").to_string(),
            outcome,
        });
    }

    /// Remove one handled id so a delivery that was not confirmed can be
    /// attempted by the next scheduler tick.
    ///
    /// The scheduler records before transport for crash safety. Its caller must
    /// therefore re-arm the exact id when transport exhausts its retries, then
    /// persist this log before returning. Other ids are left untouched.
    pub fn rearm(&mut self, id: &str) -> bool {
        self.entries.remove(id).is_some()
    }

    /// Number of handled ids (for status/tests).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the log is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Ad-hoc reminders: intent parsing + store
// ---------------------------------------------------------------------------

/// A reminder parsed from a chat message, before it is assigned an id and stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdHocIntent {
    /// When it should fire (family-local wall clock).
    pub due: NaiveDateTime,
    /// The clean body, e.g. `"defrost the trout"`.
    pub text: String,
    /// A one-line, family-voice confirmation to send back, e.g.
    /// `"Will do — Thursday morning ✓"`.
    pub confirmation: String,
}

/// Detect a reminder request in a plain chat message and resolve its due time.
///
/// Fires only when the message mentions `remind` **and** carries a time
/// expression this parser understands (a weekday, `today`/`tonight`/`tomorrow`,
/// a part-of-day word, or an explicit clock). `now` anchors relative times.
/// Returns `None` for messages that are not reminder requests.
pub fn parse_reminder_intent(text: &str, now: NaiveDateTime) -> Option<AdHocIntent> {
    let low = text.to_ascii_lowercase();
    // Require reminder-REQUEST grammar, not the bare substring. "…this isn't a
    // reminder request" mentions the noun and asks for nothing; filing it created
    // a row titled "Er request." out of prose that declined a reminder.
    if !is_reminder_request(&low) {
        return None;
    }
    // FAIL CLOSED (date-reminder-fail). Four shapes carry the reminder verb and
    // are emphatically NOT a request to schedule one:
    //   (a) an interrogative after "remind me" — "remind me what was in Monday's
    //       risotto" asks the family memory; it is answered, never filed;
    //   (b) a day already elapsed — "remind me last Monday …" cannot be honoured
    //       by scheduling anything, so the composer asks instead;
    //   (c) a word about cancelling one — neither "cancel the reminder about the dentist"
    //       nor "don't cancel it" must ever create a second reminder;
    //   (d) a NEGATED request — "do not remind me to call the dentist next
    //       Monday" is the opposite of an ask, and filing it is the loudest
    //       possible way to get it wrong.
    if is_reminder_read(&low)
        || names_past_day(&low)
        || negates_creation(&low)
        || again_and_again(&low)
        || about_cancelling(&low).is_some()
    {
        return None;
    }

    // FAIL CLOSED on date SYNTAX the calendar refuses ("Monday, February 30,
    // 2027"). Absent syntax falls through to the weekday rules, as it must; an
    // impossible date must never do so, or the ask lands on a Monday nobody named.
    if scan_civil_date(&low, now.date()) == CivilDateScan::Impossible {
        return None;
    }

    // "Remind me on Friday": of what?
    let of_something = |intent: &AdHocIntent| !intent.text.is_empty();

    // "In 3 days" says when, and is no part of what to do. Behind the "to" it may be just that, if the time
    // was said already: "remind me on Friday at 5 to put the roast in an hour early".
    let to = low.find("remind").unwrap_or(0);
    let to = low[to..].find(" to ").map(|long| to + long);
    let ahead = from_now(&low).filter(|(minutes, said)| {
        let rest = format!("{}{}", &low[..said.start], &low[said.end..]);
        let day_said = resolve_day(&rest, now.date()).2 != DayKind::None;
        let hour_said = resolve_time(&rest, now, now.date()).2;
        let said_already = day_said || (hour_said && minutes.is_some_and(|m| m < A_DAY));
        !(said_already && to.is_some_and(|to| said.start > to))
    });
    let (ahead, text) = match ahead {
        Some((minutes, said)) => {
            let text = format!("{}{}", &text[..said.start], &text[said.end..]);
            let after = Duration::minutes(minutes?);
            if after < Duration::days(1) {
                return Some(AdHocIntent {
                    due: now.with_nanosecond(0)? + after,
                    text: capitalize(what_to_do(&text)),
                    confirmation: format!("Will do — {} \u{2713}", &low[said]),
                })
                .filter(of_something);
            }
            (Some(now.date() + after), text)
        }
        None => (None, text.to_string()),
    };

    let (date, day_label, day_kind) = match ahead {
        Some(date) => (date, None, DayKind::Relative),
        None => resolve_day(&low, now.date()),
    };

    // FAIL CLOSED on a typed date that cannot be honoured as written: one already
    // gone, or one its own weekday word contradicts ("Tuesday, August 3, 2026" —
    // August 3 is a Monday). Which half the family meant is genuinely unknown,
    // and guessing puts the reminder on the wrong day; the composer asks instead.
    if day_kind == DayKind::CivilDate {
        if date < now.date() {
            return None;
        }
        if named_weekday(&low).is_some_and(|wd| wd != date.weekday()) {
            return None;
        }
    }

    let (time, time_label, had_time) = resolve_time(&low, now, date);

    // Require *some* time signal — a day word or an explicit clock — so bare
    // "remind me to call mum" (no when) is left to the normal composer.
    if day_kind == DayKind::None && !had_time {
        return None;
    }

    let due = date.and_time(time);
    // Never file a moment that has already passed. With no day word, roll to
    // tomorrow ("remind me at 7", said at 8pm, means the next 7). With a bare
    // weekday, roll a whole week — "remind me Monday at 8am", said on Monday
    // afternoon, means the UPCOMING Monday, never this morning.
    //
    // An EXPLICIT day never rolls: "next Monday" and "August 3" already point at
    // one specific date, and silently adding a week to a date the family typed
    // out is a worse lie than filing it as asked. A typed date whose CLOCK has
    // already gone is therefore refused outright rather than filed in the past:
    // "call the dentist on Monday, July 27 at 2:00 a.m.", typed at 03:20 that
    // same Monday, names a moment eighty minutes gone, and only the family knows
    // whether they meant tomorrow, next week, or a typo. They are asked.
    let due = if due <= now {
        match day_kind {
            DayKind::None => (date + Duration::days(1)).and_time(time),
            DayKind::BareWeekday => (date + Duration::days(7)).and_time(time),
            // "Today" without a time, said in the afternoon, is a question too.
            DayKind::CivilDate | DayKind::Relative => return None,
            DayKind::NextWeekday => due,
        }
    } else {
        due
    };

    let body = extract_body(&text);
    let confirmation = confirm_line(&day_label, &time_label, due, now);
    Some(AdHocIntent {
        due,
        text: body,
        confirmation,
    })
    .filter(of_something)
}

/// How many minutes from now, and where it says so: "in 20 minutes", "in half an hour", "in two weeks".
/// Without a number when it cannot be read, as in "in an hour and a half" or "in a few days".
fn from_now(low: &str) -> Option<(Option<i64>, Range<usize>)> {
    static IN: LazyLock<Regex> = LazyLock::new(|| {
        let some = r"\bin ((?:[a-z0-9-]+ ){1,4}?)";
        let unit = r"(min(?:ute)?|h(?:ou)?r|day|week|month|year)s?\b( and| or)?";
        Regex::new(&format!("{some}{unit}")).unwrap()
    });
    let said = IN.captures(low)?;
    let long = match &said[2] {
        "min" | "minute" => Some(1),
        "hr" | "hour" => Some(60),
        "day" => Some(A_DAY),
        "week" => Some(7 * A_DAY),
        _ => None,
    };
    let count = match said[1].trim() {
        "half an" => long
            .filter(|_| said[2].starts_with('h'))
            .map(|hour| hour / 2),
        many => how_many(many).zip(long).map(|(count, long)| count * long),
    };
    let clear = count.filter(|minutes| *minutes > 0 && said.get(3).is_none());
    Some((clear, said.get(0).unwrap().range()))
}

const A_DAY: i64 = 24 * 60;

fn how_many(said: &str) -> Option<i64> {
    let words = [
        "no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
    ];
    let word = words.iter().position(|word| *word == said);
    match said {
        "a" | "an" => Some(1),
        "a couple of" => Some(2),
        "fifteen" => Some(15),
        "twenty" => Some(20),
        "thirty" => Some(30),
        _ => word
            .map(|n| n as i64)
            .or_else(|| said.parse().ok().filter(|n| *n < 1000)),
    }
}

/// "Every Monday" is more than one reminder, and one is all that can be written down here.
fn again_and_again(low: &str) -> bool {
    static EVERY: LazyLock<Regex> = LazyLock::new(|| {
        let often = r"(?:\w*day|morning|afternoon|evening|night|week|month|year)s?";
        Regex::new(&format!(
            r"\b(?:every|each) (?:\w+ )?{often}\b|\b(?:daily|weekly)\b"
        ))
        .unwrap()
    });
    EVERY.is_match(low)
}

/// Who a reminder is for: the ones named right behind "remind", by their names in this house. An empty name
/// is everybody at home. `None` is somebody nobody here can write to, such as "the kids".
pub fn for_whom(text: &str, writer: &str, people: &[&str]) -> Option<Vec<String>> {
    let low = text.to_lowercase();
    let (mut rest, named) = match (low.split_once("remind "), low.split_once("reminder for ")) {
        (Some((_, rest)), _) => (rest, true),
        (None, Some((_, rest))) => (rest, false),
        (None, None) => return Some(vec![writer.to_string()]),
    };
    let after = |rest: &'_ str, name: &str| {
        let after = rest.strip_prefix(name)?;
        let ends =
            !after.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '\'' | '\u{2019}'));
        ends.then(|| rest.len() - after.len())
    };
    let everybody = [
        "us",
        "everyone",
        "everybody",
        "all of us",
        "both of us",
        "the family",
    ];
    if everybody.iter().any(|all| after(rest, all).is_some()) {
        return Some(vec![String::new()]);
    }
    let known: Vec<(String, &str)> = [("me".to_string(), writer)]
        .into_iter()
        .chain((people.iter()).map(|name| (plain_apostrophes(name).to_lowercase(), *name)))
        .collect();
    let mut whom = Vec::new();
    while let Some((long, name)) = known
        .iter()
        .find_map(|(said, name)| Some((after(rest, said)?, *name)))
    {
        if !whom.iter().any(|one| one == name) {
            whom.push(name.to_string());
        }
        rest = rest[long..].trim_start_matches([' ', ',', '&']);
        rest = rest.strip_prefix("and ").unwrap_or(rest);
    }
    match (whom.is_empty(), named) {
        (false, _) => Some(whom),
        (true, false) => Some(vec![writer.to_string()]),
        (true, true) => None,
    }
}

/// Turn a parsed intent into a stored [`Reminder`] with a stable ad-hoc id.
pub fn intent_to_reminder(intent: &AdHocIntent, recipient: &str, bot: &str) -> Reminder {
    let id = format!(
        "adhoc:{}:{:016x}",
        intent.due.format("%Y%m%dT%H%M"),
        hash64(&format!("{}|{}|{}", recipient, bot, intent.text)),
    );
    Reminder {
        id,
        due: intent.due,
        recipient: recipient.to_string(),
        bot: bot.to_string(),
        text: intent.text.clone(),
        source: ReminderSource::AdHoc,
    }
}

/// How a reminder that one person set for another ends. [`asked_by`] reads it back.
pub const ASKED_BY_TAIL: &str = " asked me to remind you)";

/// What a reminder says, and who set it for somebody else (nobody: whoever it is for set it).
pub fn asked_by(text: &str) -> (&str, Option<&str>) {
    let found = text
        .strip_suffix(ASKED_BY_TAIL)
        .and_then(|rest| rest.rsplit_once(" ("));
    match found {
        Some((what, who)) if !who.is_empty() => (what, Some(who)),
        _ => (text, None),
    }
}

/// The notes that say a reminder is off, for those it concerned other than `by`, who cancelled
/// it: the person it was for, and the person who set it. They reach them at once and the way
/// the reminder would have, so nobody goes on counting on something that is gone.
///
/// A reminder for everybody (no recipient) is cancelled where everybody reads it and needs none.
pub fn cancelled_notes(cancelled: &Reminder, by: &str, now: NaiveDateTime) -> Vec<Reminder> {
    let (what, set_by) = asked_by(&cancelled.text);
    let by = by.trim();
    let mut notes = Vec::new();
    let mut tell = |whom: &str, text: String| {
        if whom.is_empty() || by.is_empty() || whom == by {
            return;
        }
        let intent = AdHocIntent {
            due: now,
            text,
            confirmation: String::new(),
        };
        notes.push(intent_to_reminder(&intent, whom, &cancelled.bot));
    };
    tell(
        &cancelled.recipient,
        format!("{by} cancelled this reminder: {what}"),
    );
    if let Some(set_by) = set_by.filter(|who| *who != cancelled.recipient) {
        let whose = match cancelled.recipient.as_str() {
            "" => "everybody",
            name if name == by => "them",
            name => name,
        };
        tell(
            set_by,
            format!("{by} cancelled the reminder you set for {whose}: {what}"),
        );
    }
    notes
}

// ---------------------------------------------------------------------------
// Fail-closed guards: a read, a past day, and a cancellation (date-reminder-fail)
// ---------------------------------------------------------------------------

/// Words that turn "remind me …" into a QUESTION about something that already
/// happened or is already known — a read the composer answers, never a write.
const REMIND_INTERROGATIVES: &[&str] = &[
    "what", "whats", "what's", "how", "when", "where", "who", "whom", "whose", "which", "why",
    "whether", "if", "was", "were", "did", "does", "is", "are", "do",
];

/// Fillers between "remind me" and the interrogative ("remind me again what …").
const REMIND_FILLERS: &[&str] = &["again", "please", "quickly", "quick", "once", "briefly"];

/// Grammar that actually REQUESTS a reminder. The bare substring "remind" is
/// not enough: prose mentions the noun ("this isn't a reminder request", "the
/// reminder engine is noisy") without asking for anything, and a substring
/// trigger filed those as rows.
/// The NOUN forms. The verb form is handled separately, because "remind " with
/// its trailing space already covers every person a family names ("remind me",
/// "remind Theo to …", "please remind everyone") while excluding the noun
/// "reminder", where the next letter is an "e", not a space.
pub(crate) const REMINDER_REQUEST_FORMS: &[&str] = &[
    "reminder to ",
    "reminder for ",
    "reminder about ",
    "reminder: ",
    "set a reminder",
    "set me a reminder",
    "set up a reminder",
    "add a reminder",
    "create a reminder",
    "make a reminder",
    "put a reminder",
    "schedule a reminder",
    "new reminder",
];

/// True when `low` (already lowercased) asks for a reminder in one of the shapes
/// a family actually types. See [`REMINDER_REQUEST_FORMS`].
pub(crate) fn is_reminder_request(low: &str) -> bool {
    low.contains("remind ") || REMINDER_REQUEST_FORMS.iter().any(|f| low.contains(f))
}

/// Phrases that NEGATE a reminder request. Distinct from [`CANCEL_VERBS`]: a
/// cancellation needs a target to act on, while a negation only has to stop a
/// creation — "do not remind me at 9am" names nothing to cancel, and without
/// this guard the creation gate happily filed it.
pub(crate) const CREATION_NEGATIONS: &[&str] = &[
    "do not remind",
    "don't remind",
    "dont remind",
    "do not set a reminder",
    "don't set a reminder",
    "dont set a reminder",
    "do not add a reminder",
    "don't add a reminder",
    "dont add a reminder",
    "no need to remind",
    "no need for a reminder",
    "not a reminder",
    "isn't a reminder",
    "isnt a reminder",
    "no reminder needed",
    "without a reminder",
];

/// True when `low` (already lowercased) DECLINES a reminder rather than asking
/// for one. See [`CREATION_NEGATIONS`].
pub(crate) fn negates_creation(low: &str) -> bool {
    // "Forget the reminder" asks for none, and "don't forget to remind me" for one: a helper reads which.
    // "Remind me at 8 so I don't forget the bins" only says why.
    let to_forget = low
        .split_once("remind")
        .is_some_and(|(before, _)| before.contains("forget"));
    to_forget || CREATION_NEGATIONS.iter().any(|n| low.contains(n))
}

/// Verbs that cancel rather than create.
const CANCEL_VERBS: &[&str] = &[
    "stop reminding",
    "don't remind",
    "dont remind",
    "do not remind",
    "no longer need",
    "get rid of",
    "call off",
    "cancel",
    "delete",
    "remove",
    "scrap",
    "undo",
    "unset",
    "drop",
    "clear",
];

/// True when `low` (already lowercased) reads `remind me <interrogative> …` —
/// the memory/read ask that must never be filed as a reminder.
pub fn is_reminder_read(low: &str) -> bool {
    for opener in ["remind me ", "remind us ", "reminder "] {
        let Some(idx) = low.find(opener) else {
            continue;
        };
        let rest = &low[idx + opener.len()..];
        let mut words = rest.split_whitespace().skip_while(|w| {
            REMIND_FILLERS.contains(&w.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
        });
        let Some(first) = words.next() else { continue };
        let first = first.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'');
        if REMIND_INTERROGATIVES.contains(&first) {
            return true;
        }
    }
    false
}

/// True when the text explicitly points at an ELAPSED day ("last Monday",
/// "yesterday", "last night").
fn names_past_day(low: &str) -> bool {
    if contains_word(low, "yesterday") || low.contains("last night") || low.contains("last week") {
        return true;
    }
    for lead in ["last ", "this past ", "past "] {
        let mut start = 0;
        while let Some(pos) = low[start..].find(lead) {
            let i = start + pos + lead.len();
            let next = low[i..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_ascii_alphanumeric());
            if WEEKDAYS.iter().any(|(names, _)| names.contains(&next)) {
                return true;
            }
            start = i;
        }
    }
    false
}

/// A request to CANCEL a pending reminder, parsed from a chat message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRequest {
    /// Fuzzy title fragment ("dentist"); empty when only a day was named.
    pub target: String,
    /// The weekday named, if any.
    pub day: Option<Weekday>,
    /// The day itself where they named that: "tomorrow" is not the same weekday of another week.
    pub date: Option<NaiveDate>,
}

impl CancelRequest {
    /// Whether a reminder on `date` that says `text` can be the one that is meant: every word that
    /// says something is in it, and it is on the day that was named, if one was.
    pub(super) fn can_mean(&self, date: NaiveDate, text: &str) -> bool {
        let on_that_day = match self.date {
            Some(day) => date == day,
            None => self.day.is_none_or(|day| date.weekday() == day),
        };
        if !on_that_day {
            return false;
        }
        let text = plain_apostrophes(text).to_ascii_lowercase();
        let mut words = self
            .target
            .split_whitespace()
            .filter(|w| w.len() > 2)
            .peekable();
        if words.peek().is_none() {
            return self.day.is_some();
        }
        words.all(|w| text.contains(w))
    }
}

/// The word in `low` that is about cancelling a reminder, and where it stands.
fn about_cancelling(low: &str) -> Option<(usize, &'static str)> {
    // "Remind me tomorrow to cancel the gym": that is what they want to be reminded of.
    let to_do = |i: usize| low[..i].contains("remind ") && low[..i].ends_with(" to ");
    CANCEL_VERBS
        .iter()
        .filter_map(|v| low.find(v).map(|i| (i, *v)))
        .filter(|(i, _)| !to_do(*i))
        .min_by_key(|(i, _)| *i)
}

/// Detect "cancel the reminder about the dentist" / "stop reminding me about
/// the bins" / "delete my Friday reminder".
///
/// Returns `None` for anything that is not a reminder cancellation, and also for
/// a cancellation too vague to act on ("cancel my reminders") — the caller then
/// asks rather than guessing which one to drop.
pub fn parse_reminder_cancel(text: &str, today: NaiveDate) -> Option<CancelRequest> {
    let low = text.to_ascii_lowercase();
    if !low.contains("remind") {
        return None;
    }
    let (idx, verb) = about_cancelling(&low)?;
    // "Don't cancel it", "why did you cancel it?": what stands before the verb says that this is no
    // order.
    let before = low[..idx].rsplit([',', '.', ';', '!', '?']).next();
    if before.is_some_and(super::fast_lane::asks_rather_than_tells) {
        return None;
    }
    let tail = &low[idx + verb.len()..];
    let (date, _, kind) = resolve_day(tail, today);
    let day = (kind != DayKind::None).then(|| date.weekday());
    let date = (day.is_some() && kind != DayKind::BareWeekday).then_some(date);
    let target = scrub_cancel_noise(tail);
    if target.is_empty() && day.is_none() {
        return None;
    }
    Some(CancelRequest { target, day, date })
}

/// Strip reminder nouns, days, times and connectors off a cancel tail, leaving the
/// title fragment: "the reminder about the dentist at 9am" → "dentist".
fn scrub_cancel_noise(frag: &str) -> String {
    const NOISE: &[&str] = &[
        "reminder",
        "reminders",
        "remind",
        "reminding",
        "me",
        "us",
        "my",
        "our",
        "the",
        "that",
        "a",
        "an",
        "about",
        "for",
        "to",
        "of",
        "please",
        "any",
        "more",
        "anymore",
        "set",
        "have",
        "we",
        "i",
        "this",
    ];
    frag.split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\''))
        .filter(|w| {
            let bare = w.strip_suffix("'s").unwrap_or(w);
            !w.is_empty() && !NOISE.contains(w) && !is_timeword(bare)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How the day part of a time expression was resolved. The caller needs this to
/// decide whether a due instant that has already passed may be rolled forward:
/// a BARE weekday rolls a whole week, an EXPLICIT date never does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DayKind {
    /// No day word at all — the date defaulted to today.
    None,
    /// "today" / "tonight" / "tomorrow".
    Relative,
    /// A bare weekday name ("Monday") — today counts when today is that weekday.
    BareWeekday,
    /// "next Monday" — the STRICTLY following Monday, never today.
    NextWeekday,
    /// An explicit civil date ("Monday, August 3, 2026", "8/3/2026", "2026-08-03").
    CivilDate,
}

/// Resolve the day part of a time expression. Returns the date, a friendly
/// label (`Some("Thursday")`, `Some("tomorrow")`) when a day word was found
/// (`None` label means "no day word — default to today"), and how it resolved.
///
/// Precedence, most specific first:
///
/// 1. an **explicit civil date** — when the family writes "Monday, August 3,
///    2026" the DATE is what they mean; the weekday word beside it is prose, and
///    resolving it as a weekday is how "August 3" once landed on July 27;
/// 2. `today` / `tonight` / `tomorrow`;
/// 3. `next <weekday>` — the strictly FOLLOWING occurrence, never today;
/// 4. a bare `<weekday>` — the next occurrence on or after today.
fn resolve_day(low: &str, today: NaiveDate) -> (NaiveDate, Option<String>, DayKind) {
    if let Some(found) = find_civil_date(low, today) {
        return (
            found.date,
            Some(long_weekday_name(found.date.weekday()).to_string()),
            DayKind::CivilDate,
        );
    }
    if contains_word(low, "tomorrow") {
        return (
            today + Duration::days(1),
            Some("tomorrow".to_string()),
            DayKind::Relative,
        );
    }
    if contains_word(low, "today") || contains_word(low, "tonight") {
        return (today, Some("today".to_string()), DayKind::Relative);
    }
    if let Some(wd) = names_next_weekday(low) {
        return (
            next_weekday_strict(today, wd),
            Some(long_weekday_name(wd).to_string()),
            DayKind::NextWeekday,
        );
    }
    for (names, wd) in WEEKDAYS {
        if names.iter().any(|n| contains_word(low, n)) {
            let date = next_weekday(today, *wd);
            return (
                date,
                Some(long_weekday_name(*wd).to_string()),
                DayKind::BareWeekday,
            );
        }
    }
    (today, None, DayKind::None)
}

/// Weekday match table: (aliases, chrono weekday).
const WEEKDAYS: &[(&[&str], Weekday)] = &[
    (&["monday", "mon"], Weekday::Mon),
    (&["tuesday", "tue", "tues"], Weekday::Tue),
    (&["wednesday", "wed"], Weekday::Wed),
    (&["thursday", "thu", "thurs"], Weekday::Thu),
    (&["friday", "fri"], Weekday::Fri),
    (&["saturday", "sat"], Weekday::Sat),
    (&["sunday", "sun"], Weekday::Sun),
];

/// The next date ON or after `from` whose weekday is `wd` — a bare weekday
/// always points FORWARD. Today counts when it is that weekday; the caller rolls
/// a whole week on when the resolved *instant* has already passed, so "remind me
/// Monday at 8am" said on Monday afternoon lands next Monday, not this morning.
fn next_weekday(from: NaiveDate, wd: Weekday) -> NaiveDate {
    let delta = (wd.num_days_from_monday() as i64) - (from.weekday().num_days_from_monday() as i64);
    from + Duration::days(delta.rem_euclid(7))
}

/// The STRICTLY following occurrence of `wd` after `from` — today never counts.
///
/// This is what "next Monday" means and what [`next_weekday`] cannot express: its
/// delta is modulo seven, so on a Monday it returns that same Monday. Said at
/// 03:20 on Monday 27 July, "remind me next Monday at 9" meant 3 August; the
/// modulo rule filed it for 09:00 that same morning, five hours later.
pub(crate) fn next_weekday_strict(from: NaiveDate, wd: Weekday) -> NaiveDate {
    let delta = (wd.num_days_from_monday() as i64) - (from.weekday().num_days_from_monday() as i64);
    let ahead = delta.rem_euclid(7);
    from + Duration::days(if ahead == 0 { 7 } else { ahead })
}

/// The weekday of an explicit `next <weekday>` phrase, if the text carries one.
///
/// Only a weekday DIRECTLY introduced by "next" counts, so "next week's Monday
/// plan" (no adjacency) and a bare "Monday" both fall through to the today-or-
/// later rule, which is correct for them.
pub(crate) fn names_next_weekday(low: &str) -> Option<Weekday> {
    let words: Vec<&str> = low
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
        .collect();
    for (i, w) in words.iter().enumerate() {
        if !w.eq_ignore_ascii_case("next") {
            continue;
        }
        let Some(after) = words.get(i + 1) else {
            continue;
        };
        let after = after.to_ascii_lowercase();
        if let Some((_, wd)) = WEEKDAYS
            .iter()
            .find(|(names, _)| names.contains(&after.as_str()))
        {
            return Some(*wd);
        }
    }
    None
}

/// An explicit civil date found in a request, with the byte span it occupied so
/// callers can strip the phrase out of the reminder body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FoundDate {
    /// The resolved calendar date.
    pub date: NaiveDate,
    /// Byte range of the matched phrase within the searched string.
    pub start: usize,
    pub end: usize,
}

/// Month names and their common abbreviations.
const MONTHS: &[(&[&str], u32)] = &[
    (&["january", "jan"], 1),
    (&["february", "feb"], 2),
    (&["march", "mar"], 3),
    (&["april", "apr"], 4),
    (&["may"], 5),
    (&["june", "jun"], 6),
    (&["july", "jul"], 7),
    (&["august", "aug"], 8),
    (&["september", "sept", "sep"], 9),
    (&["october", "oct"], 10),
    (&["november", "nov"], 11),
    (&["december", "dec"], 12),
];

/// What a search for explicit civil-date SYNTAX found — the distinction
/// [`find_civil_date`]'s `Option` cannot carry.
///
/// "February 30, 2027" is unmistakably a typed date; the calendar simply has no
/// such day. Reporting that as "no date here" sent both parsers on to the
/// weekday word beside it, so "call the vet on Monday, February 30, 2027" was
/// filed for the next Monday — a day the family never named. Absent syntax
/// falls through (correct); IMPOSSIBLE syntax fails closed and is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CivilDateScan {
    /// No civil-date syntax in the text at all.
    Absent,
    /// A civil date the calendar has, with its byte span.
    Found(FoundDate),
    /// Date syntax naming a day that does not exist ("February 30", "2027-13-01").
    Impossible,
}

/// One word's worth of date syntax: not a date at all, a real date, or a
/// date-shaped tuple the calendar rejects.
enum Shaped {
    NotADate,
    Date(NaiveDate),
    Impossible,
}

/// Find an explicit civil date in `low` (already lowercased).
///
/// Four shapes, all anchored so ordinary prose cannot be mistaken for a date:
///
/// * `august 3`, `august 3, 2026`, `aug 3rd` — a month NAME with an adjacent
///   day number. The adjacency requirement is what keeps the modal "may" and the
///   verb "march" from reading as months.
/// * `3 august 2026` — the day-first ordering.
/// * `2026-08-03` — ISO, unambiguous, accepted anywhere.
/// * `8/3/2026` — US month/day/year. The two-part `8/3` is accepted ONLY when
///   introduced by "on"/"the", so "add 1/2 cup" stays a quantity, not 2 January.
///
/// With no year, the year is the one that puts the date on or after `today` —
/// "remind me on January 4", said in December, means the January four weeks out,
/// not the one ten months gone.
pub(crate) fn find_civil_date(low: &str, today: NaiveDate) -> Option<FoundDate> {
    match scan_civil_date(low, today) {
        CivilDateScan::Found(found) => Some(found),
        CivilDateScan::Absent | CivilDateScan::Impossible => None,
    }
}

/// [`find_civil_date`], keeping the one distinction the caller must fail closed
/// on: date syntax that names a day the calendar does not have.
pub(crate) fn scan_civil_date(low: &str, today: NaiveDate) -> CivilDateScan {
    // Word spans, so a match can be reported back as a byte range.
    let spans: Vec<(usize, usize, &str)> = low
        .split_whitespace()
        .map(|w| {
            let start = w.as_ptr() as usize - low.as_ptr() as usize;
            (start, start + w.len(), w)
        })
        .collect();

    for (i, (start, end, raw)) in spans.iter().enumerate() {
        let word = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric());

        // ISO 2026-08-03.
        match parse_iso_date(word) {
            Shaped::Date(date) => {
                return CivilDateScan::Found(FoundDate {
                    date,
                    start: *start,
                    end: *end,
                });
            }
            Shaped::Impossible => return CivilDateScan::Impossible,
            Shaped::NotADate => {}
        }

        // Numeric 8/3/2026, or 8/3 when introduced by "on"/"the".
        if word.contains('/') {
            let introduced = i > 0
                && matches!(
                    spans[i - 1]
                        .2
                        .trim_matches(|c: char| !c.is_ascii_alphanumeric()),
                    "on" | "the"
                );
            match parse_slash_date(word, today, introduced) {
                Shaped::Date(date) => {
                    return CivilDateScan::Found(FoundDate {
                        date,
                        start: *start,
                        end: *end,
                    });
                }
                Shaped::Impossible => return CivilDateScan::Impossible,
                Shaped::NotADate => {}
            }
        }

        // Month name + adjacent day number, in either order, with an optional year.
        let Some(month) = month_number(word) else {
            continue;
        };
        // "august 3[, 2026]"
        if let Some(day) = spans.get(i + 1).and_then(|(_, _, w)| day_number(w)) {
            let (year, last) = match spans
                .get(i + 2)
                .and_then(|(_, e, w)| year_number(w).map(|y| (y, *e)))
            {
                Some((y, e)) => (y, e),
                None => (infer_year(month, day, today), spans[i + 1].1),
            };
            // A month name with an adjacent day number IS a typed date, whether
            // or not the calendar has that day (February 30 does not exist).
            return match NaiveDate::from_ymd_opt(year, month, day) {
                Some(date) => CivilDateScan::Found(FoundDate {
                    date,
                    start: *start,
                    end: last,
                }),
                None => CivilDateScan::Impossible,
            };
        }
        // "3 august [2026]"
        if i > 0 {
            if let Some(day) = day_number(spans[i - 1].2) {
                let (year, last) = match spans
                    .get(i + 1)
                    .and_then(|(_, e, w)| year_number(w).map(|y| (y, *e)))
                {
                    Some((y, e)) => (y, e),
                    None => (infer_year(month, day, today), *end),
                };
                return match NaiveDate::from_ymd_opt(year, month, day) {
                    Some(date) => CivilDateScan::Found(FoundDate {
                        date,
                        start: spans[i - 1].0,
                        end: last,
                    }),
                    None => CivilDateScan::Impossible,
                };
            }
        }
    }
    CivilDateScan::Absent
}

/// The month a word names, if it is a month name or a known abbreviation.
fn month_number(word: &str) -> Option<u32> {
    MONTHS
        .iter()
        .find(|(names, _)| names.contains(&word))
        .map(|(_, m)| *m)
}

/// A day-of-month number, tolerating an ordinal suffix and trailing punctuation
/// ("3", "3,", "3rd", "21st").
fn day_number(word: &str) -> Option<u32> {
    let w = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let digits: String = w.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let rest = &w[digits.len()..];
    if !matches!(rest, "" | "st" | "nd" | "rd" | "th") {
        return None;
    }
    let n: u32 = digits.parse().ok()?;
    (1..=31).contains(&n).then_some(n)
}

/// A 4-digit calendar year, tolerating trailing punctuation.
fn year_number(word: &str) -> Option<i32> {
    let w = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if w.len() != 4 || !w.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let y: i32 = w.parse().ok()?;
    (1900..=2200).contains(&y).then_some(y)
}

/// The year that puts `month`/`day` on or after `today`.
///
/// Searches FORWARD for a year that actually has the day: "February 29" typed
/// in 2026 means the leap day in 2028, not a tuple the calendar refuses. For a
/// tuple no year has ("February 30") it hands back next year, and the scan then
/// reports [`CivilDateScan::Impossible`] rather than guessing a weekday.
fn infer_year(month: u32, day: u32, today: NaiveDate) -> i32 {
    (today.year()..=today.year() + 8)
        .find(|y| NaiveDate::from_ymd_opt(*y, month, day).is_some_and(|d| d >= today))
        .unwrap_or(today.year() + 1)
}

/// `2026-08-03`. `Impossible` when the word is ISO-SHAPED but names no real day
/// ("2027-02-30"), so the caller can fail closed instead of reading past it.
fn parse_iso_date(word: &str) -> Shaped {
    let parts: Vec<&str> = word.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 {
        return Shaped::NotADate;
    }
    if !parts
        .iter()
        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        return Shaped::NotADate;
    }
    let (Ok(y), Ok(m), Ok(d)) = (
        parts[0].parse::<i32>(),
        parts[1].parse::<u32>(),
        parts[2].parse::<u32>(),
    ) else {
        return Shaped::NotADate;
    };
    match NaiveDate::from_ymd_opt(y, m, d) {
        Some(date) => Shaped::Date(date),
        None => Shaped::Impossible,
    }
}

/// `8/3/2026`, or `8/3` when `introduced` (directly after "on"/"the"). US
/// month/day ordering — the families this ships to write dates that way.
/// A date-shaped word the calendar refuses ("2/30/2027") is `Impossible`.
fn parse_slash_date(word: &str, today: NaiveDate, introduced: bool) -> Shaped {
    let parts: Vec<&str> = word.split('/').collect();
    if !parts
        .iter()
        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        return Shaped::NotADate;
    }
    let (Some(Ok(month)), Some(Ok(day))) = (
        parts.first().map(|p| p.parse::<u32>()),
        parts.get(1).map(|p| p.parse::<u32>()),
    ) else {
        return Shaped::NotADate;
    };
    let year = match parts.len() {
        2 if introduced => infer_year(month, day, today),
        3 => {
            let raw = parts[2];
            let Ok(year) = raw.parse::<i32>() else {
                return Shaped::NotADate;
            };
            if raw.len() == 2 { 2000 + year } else { year }
        }
        _ => return Shaped::NotADate,
    };
    match NaiveDate::from_ymd_opt(year, month, day) {
        Some(date) => Shaped::Date(date),
        None => Shaped::Impossible,
    }
}

/// The weekday a bare day name in `low` refers to, if any.
fn named_weekday(low: &str) -> Option<Weekday> {
    WEEKDAYS
        .iter()
        .find_map(|(names, wd)| names.iter().any(|n| contains_word(low, n)).then_some(*wd))
}

/// "August 3" — the month/day half of a spelled-out date, for confirmations.
pub(crate) fn month_day(date: NaiveDate) -> String {
    const LONG: &[&str] = &[
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let name = LONG
        .get(date.month0() as usize)
        .copied()
        .unwrap_or_default();
    format!("{} {}", name, date.day())
}

fn long_weekday_name(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

/// Resolve the time part. Returns (time, friendly label, had_explicit_signal).
/// Falls back to a part-of-day default, else 9am. `had` is true when the text
/// carried an explicit clock or part-of-day word (used to require a time signal
/// when there is no day word).
fn resolve_time(
    low: &str,
    now: NaiveDateTime,
    date: NaiveDate,
) -> (NaiveTime, Option<String>, bool) {
    if let Some((t, label)) = parse_explicit_time(low) {
        let (t, label) = which_half_of_the_day(t, label, low, now, date);
        return (t, Some(label), true);
    }
    if contains_word(low, "midnight") {
        return (nt(0, 0), Some("at 12am".to_string()), true);
    }
    // Parts of the day.
    if contains_word(low, "morning") {
        return (nt(9, 0), Some("morning".to_string()), true);
    }
    if contains_word(low, "noon") {
        return (nt(12, 0), Some("noon".to_string()), true);
    }
    if contains_word(low, "afternoon") {
        return (nt(14, 0), Some("afternoon".to_string()), true);
    }
    if contains_word(low, "evening") || contains_word(low, "tonight") {
        return (nt(19, 0), Some("evening".to_string()), true);
    }
    if contains_word(low, "night") {
        return (nt(21, 0), Some("night".to_string()), true);
    }
    // No time signal — default to 9am, and report none.
    (nt(9, 0), None, false)
}

/// Parse an explicit clock like `at 7pm`, `7:30`, `19:30`, `at 8`. Returns the
/// time and a friendly label (`"at 7pm"`).
fn parse_explicit_time(low: &str) -> Option<(NaiveTime, String)> {
    // Scan tokens for something clock-shaped.
    let tokens: Vec<&str> = low
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '?' | '!'))
        .filter(|t| !t.is_empty())
        .collect();
    for (i, tok) in tokens.iter().enumerate() {
        // A token right after "at" is the strongest signal, but we also accept a
        // standalone clock token anywhere.
        let is_after_at = i > 0 && tokens[i - 1] == "at";
        // A meridiem written as its own word — "9:00 a.m.", "7 p.m." — belongs to
        // the clock before it. Without this, "9:00 p.m." parsed as 09:00 and the
        // reminder fired twelve hours early.
        let trailing = tokens.get(i + 1).and_then(|t| meridiem(t));
        if let Some(t) = parse_time_token(&apply_meridiem(tok, trailing)) {
            // Guard bare integers (e.g. "3 eggs"): only accept a lone number when
            // it directly followed "at" or carries its own meridiem.
            let bare_int = !tok.contains(':')
                && !tok.contains("am")
                && !tok.contains("pm")
                && trailing.is_none();
            if bare_int && !is_after_at {
                continue;
            }
            let label = match trailing {
                Some(m) => format!("at {}{}", tok, m),
                None => format!("at {}", tok),
            };
            return Some((t, label));
        }
    }
    None
}

/// `"am"` / `"pm"` when a standalone token is a meridiem in any of the ways a
/// family types it ("am", "a.m.", "A.M.", "pm.").
fn meridiem(tok: &str) -> Option<&'static str> {
    let squashed: String = tok
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_lowercase();
    match squashed.as_str() {
        "am" => Some("am"),
        "pm" => Some("pm"),
        _ => None,
    }
}

/// Glue a detached meridiem onto a clock token so one parser handles both
/// `"7pm"` and `"7 p.m."`.
fn apply_meridiem(tok: &str, m: Option<&str>) -> String {
    match m {
        Some(m) if !tok.ends_with("am") && !tok.ends_with("pm") => format!("{tok}{m}"),
        _ => tok.to_string(),
    }
}

/// Parse one clock token: `7`, `7pm`, `7:30`, `19:30`, `7:30am`.
fn parse_time_token(tok: &str) -> Option<NaiveTime> {
    let mut t = tok.trim();
    let mut pm = false;
    let mut am = false;
    if let Some(stripped) = t.strip_suffix("pm") {
        pm = true;
        t = stripped;
    } else if let Some(stripped) = t.strip_suffix("am") {
        am = true;
        t = stripped;
    }
    let t = t.trim_end_matches('.');
    let (h, m) = if let Some((hh, mm)) = t.split_once(':') {
        (hh.parse::<u32>().ok()?, mm.parse::<u32>().ok()?)
    } else {
        (t.parse::<u32>().ok()?, 0)
    };
    if m > 59 {
        return None;
    }
    let mut hour = h;
    if pm && hour < 12 {
        hour += 12;
    }
    if am && hour == 12 {
        hour = 0;
    }
    if hour > 23 {
        return None;
    }
    // A bare 1..=24 with no am/pm and no colon is only a plausible clock, not e.g.
    // a count — callers gate that separately (see `parse_explicit_time`).
    let _ = (am, pm);
    nt_opt(hour, m)
}

/// A friendly part-of-day word for a wall-clock time, for confirmations.
fn part_of_day(t: NaiveTime) -> &'static str {
    match t.hour() {
        5..=11 => "morning",
        12..=16 => "afternoon",
        17..=20 => "evening",
        _ => "night",
    }
}

fn nt(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).unwrap_or_default()
}
fn nt_opt(h: u32, m: u32) -> Option<NaiveTime> {
    NaiveTime::from_hms_opt(h, m, 0)
}

/// Extract the reminder body from a request. Prefers the text after `to `
/// (`"remind me Thursday to defrost the trout"` → `"defrost the trout"`), else
/// strips the leading `remind [me]` and known time words.
fn extract_body(text: &str) -> String {
    capitalize(&strip_trailing_time(what_to_do(text)))
}

/// What comes behind "remind me", as it was said.
fn what_to_do(text: &str) -> &str {
    let low = text.to_ascii_lowercase();
    let Some(remind) = low.find("remind") else {
        return text.trim();
    };
    // Prefer " to <body>" after the first "remind", and keep a "not" that stands in front of it.
    if let Some(to) = low[remind..].find(" to ") {
        let to = remind + to;
        let not = [" not", " never"]
            .iter()
            .find(|not| low[..to].ends_with(**not));
        let body = text[not.map_or(to + " to ".len(), |not| to - not.len())..].trim();
        if !body.is_empty() {
            return body;
        }
    }
    let rest = remind + "remind".len();
    let noun = low[rest..].starts_with("er"); // "reminder: dentist"
    let rest = if noun { rest + "er".len() } else { rest };
    let rest = text[rest..].trim_start_matches(':').trim();
    let me = rest
        .get(..2)
        .is_some_and(|me| me.eq_ignore_ascii_case("me"));
    if me { rest[2..].trim() } else { rest }
}

/// Whether `w` (already lowercased) is a day, a part of one or a time, or stands in front of it.
fn is_timeword(w: &str) -> bool {
    matches!(
        w,
        "today"
            | "tonight"
            | "tomorrow"
            | "morning"
            | "afternoon"
            | "evening"
            | "night"
            | "noon"
            | "midnight"
            | "at"
            | "on"
            | "next"
    ) || WEEKDAYS.iter().any(|(names, _)| names.contains(&w))
        || meridiem(w).is_some()
        || parse_time_token(w)
            .is_some_and(|_| w.contains(':') || w.ends_with("am") || w.ends_with("pm"))
}

/// Remove trailing/leading day+time words so the body reads cleanly.
fn strip_trailing_time(body: &str) -> String {
    let mut words: Vec<&str> = body.split_whitespace().collect();
    let bare = |w: &str| {
        w.trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase()
    };
    let says_when = |w: &str| {
        let w = bare(w);
        is_timeword(&w)
            // The pieces of a spelled-out date, so "call the dentist on Monday,
            // August 3, 2026 at 9:00 a.m." files as "Call the dentist".
            || month_number(&w).is_some()
            || year_number(&w).is_some()
            || day_number(&w).is_some()
    };
    // "A reminder for Friday: call Theo", but not "for 3 eggs".
    let for_a_time = |words: &[&str]| match words {
        [first, next, ..] if first.eq_ignore_ascii_case("for") => {
            let next = bare(next);
            is_timeword(&next) || month_number(&next).is_some()
        }
        _ => false,
    };
    // Trim from both ends only (keep interior words intact).
    while words.first().is_some_and(|w| says_when(w)) || for_a_time(&words) {
        words.remove(0);
    }
    while words.last().is_some_and(|w| says_when(w)) {
        words.pop();
    }
    words.join(" ")
}

fn capitalize(s: &str) -> String {
    let s = s.trim();
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// There are two "at 7" a day. With "tonight" it is the later one, and also when the earlier one is over
/// or would wake people: "tomorrow at 5". Late in the evening "at 1" is before they go to bed. The answer
/// says which it is, so that a wrong guess can be put right.
fn which_half_of_the_day(
    time: NaiveTime,
    label: String,
    low: &str,
    now: NaiveDateTime,
    date: NaiveDate,
) -> (NaiveTime, String) {
    let said = label.ends_with("am") || label.ends_with("pm") || label.starts_with("at 0");
    if said || !(1..=12).contains(&time.hour()) {
        return (time, label);
    }
    let late = ["afternoon", "evening", "tonight", "night"];
    let late = late.iter().any(|part| contains_word(low, part));
    let later = time + Duration::hours(12);
    let over = |time| date.and_time(time) <= now;
    let both_over = over(time) && over(later);
    let next = (date + Duration::days(both_over.into())).and_time(time);
    let still_up = date == now.date() && next - now < Duration::hours(6);
    let asleep = time.hour() < 6 && !still_up && !contains_word(low, "morning");
    let is_later = late || asleep || (over(time) && !both_over);
    let time = if is_later && later.hour() >= 12 {
        later
    } else {
        time
    };
    let half = if time.hour() < 12 { "am" } else { "pm" };
    (time, format!("{label}{half}"))
}

/// Build the one-line confirmation, e.g. `"Will do — Thursday morning ✓"`.
fn confirm_line(
    day_label: &Option<String>,
    time_label: &Option<String>,
    due: NaiveDateTime,
    now: NaiveDateTime,
) -> String {
    let day = day_label.clone().unwrap_or_else(|| {
        if due.date() == now.date() {
            "today".to_string()
        } else if due.date() == now.date() + Duration::days(1) {
            "tomorrow".to_string()
        } else {
            long_weekday_name(due.weekday()).to_string()
        }
    });
    // A weekday name alone cannot identify a date more than a week out — "Monday"
    // reads as the one a few days from now, which is exactly the confusion
    // "next Monday" was filed under. Name the date when it is that far ahead.
    let day = if (due.date() - now.date()).num_days() > 6 {
        format!("{}, {}", day, month_day(due.date()))
    } else {
        day
    };
    // With no explicit time word, describe the default slot by part-of-day
    // ("Thursday morning") so the confirmation reads like a human wrote it.
    let time_phrase = time_label
        .clone()
        .unwrap_or_else(|| part_of_day(due.time()).to_string());
    let when = match (day.as_str(), time_phrase.as_str()) {
        ("today", "noon") => "today at noon".to_string(),
        ("today", part) if !part.starts_with("at ") => format!("this {part}"),
        _ => format!("{day} {time_phrase}"),
    };
    format!("Will do — {} \u{2713}", when.trim())
}

// ---------------------------------------------------------------------------
// Ad-hoc store (persisted list the scheduler merges with plan reminders)
// ---------------------------------------------------------------------------

/// The persisted list of ad-hoc reminders, at `<root>/.casa/reminders-adhoc.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdHocStore {
    #[serde(default)]
    pub reminders: Vec<Reminder>,
}

impl AdHocStore {
    /// Standard on-disk path.
    pub fn path(root: &Path) -> PathBuf {
        root.join(".casa").join("reminders-adhoc.json")
    }

    /// Load the store, or empty when absent / corrupt.
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(s) if !s.trim().is_empty() => serde_json::from_str(&s).unwrap_or_default(),
            _ => Self::default(),
        }
    }

    /// Persist atomically.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string());
        write_atomic(path, json.as_bytes())
    }

    /// Add a reminder, de-duplicating on id (a repeated identical request is a
    /// no-op rather than a double reminder).
    pub fn add(&mut self, r: Reminder) -> bool {
        if self.reminders.iter().any(|x| x.id == r.id) {
            return false;
        }
        self.reminders.push(r);
        true
    }

    /// The PENDING reminders a cancel request matches, as of `now`
    /// ([`CancelRequest::can_mean`]).
    ///
    /// An already-fired/elapsed reminder is never a match — there is nothing left to
    /// cancel. Returning the matches (rather than removing them) lets the caller ASK
    /// when more than one qualifies.
    pub fn matching(&self, req: &CancelRequest, now: NaiveDateTime) -> Vec<&Reminder> {
        self.reminders
            .iter()
            .filter(|r| r.due > now && req.can_mean(r.due.date(), &r.text))
            .collect()
    }

    /// Cancel the ONE pending reminder a request matches.
    ///
    /// `Ok(Some(r))` removed it; `Ok(None)` matched nothing; `Err(n)` matched `n`
    /// reminders and removed NOTHING — the caller asks which one was meant.
    pub fn cancel(
        &mut self,
        req: &CancelRequest,
        now: NaiveDateTime,
    ) -> Result<Option<Reminder>, usize> {
        let ids: Vec<String> = self
            .matching(req, now)
            .into_iter()
            .map(|r| r.id.clone())
            .collect();
        match ids.len() {
            0 => Ok(None),
            1 => {
                let idx = self
                    .reminders
                    .iter()
                    .position(|r| r.id == ids[0])
                    .expect("matched id is present");
                Ok(Some(self.reminders.remove(idx)))
            }
            n => Err(n),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::family_plan::CalendarEvent;

    fn members() -> Vec<String> {
        vec!["Theo".to_string(), "Clara".to_string()]
    }

    fn owners() -> OwnerMap {
        OwnerMap::casa_default()
    }

    fn owners_from_toml(body: &str) -> OwnerMap {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("household.toml"), body).unwrap();
        OwnerMap::from_household_toml(dir.path()).expect("valid household fixture")
    }

    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
    }

    fn plan_reminder() -> Reminder {
        let ev = CalendarEvent {
            weekday: "Tue".into(),
            date: Some(NaiveDate::from_ymd_opt(2026, 7, 14).unwrap()),
            time: "19:30".into(),
            event: "\u{23f0} Reminder: Theo PT check-in (if unanswered)".into(),
            source: "Otto".into(),
        };
        Reminder::from_calendar_event("2026-W29", &ev, &members(), &owners())
            .expect("reminder-shaped")
    }

    #[test]
    fn parse_plan_reminder_row_extracts_all_fields() {
        let r = plan_reminder();
        assert_eq!(r.due, dt(2026, 7, 14, 19, 30));
        assert_eq!(r.recipient, "Theo");
        assert_eq!(r.bot, "otto");
        assert_eq!(r.text, "Theo PT check-in (if unanswered)");
        assert_eq!(r.source, ReminderSource::Plan);
        assert_eq!(
            r.message(false),
            "\u{23f0} Theo PT check-in (if unanswered)"
        );
    }

    #[test]
    fn non_reminder_calendar_rows_are_ignored() {
        let ev = CalendarEvent {
            weekday: "Mon".into(),
            date: Some(NaiveDate::from_ymd_opt(2026, 7, 13).unwrap()),
            time: "18:30".into(),
            event: "Cook: chickpea & spinach curry".into(),
            source: "Bruno".into(),
        };
        assert!(Reminder::from_calendar_event("2026-W29", &ev, &members(), &owners()).is_none());
    }

    #[test]
    fn plan_reminder_id_is_stable_across_reparse() {
        let a = plan_reminder();
        let b = plan_reminder();
        assert_eq!(a.id, b.id, "same row → same id (exactly-once key)");
    }

    #[test]
    fn fires_on_time_within_grace() {
        let policy = FirePolicy::default();
        let due = dt(2026, 7, 14, 19, 30);
        // Exactly at due, and 1 min after: on time.
        assert_eq!(
            decide(due, due, &policy),
            FireDecision::Fire { late: false }
        );
        assert_eq!(
            decide(due, dt(2026, 7, 14, 19, 31), &policy),
            FireDecision::Fire { late: false }
        );
    }

    #[test]
    fn not_yet_when_due_in_future() {
        let policy = FirePolicy::default();
        let due = dt(2026, 7, 14, 19, 30);
        assert_eq!(
            decide(due, dt(2026, 7, 14, 19, 29), &policy),
            FireDecision::Pending
        );
    }

    #[test]
    fn fires_late_within_two_hours_then_drops() {
        let policy = FirePolicy::default();
        let due = dt(2026, 7, 14, 19, 30);
        // 30 min late → fire (late).
        assert_eq!(
            decide(due, dt(2026, 7, 14, 20, 0), &policy),
            FireDecision::Fire { late: true }
        );
        // Just under 2h late → still fire (late).
        assert_eq!(
            decide(due, dt(2026, 7, 14, 21, 29), &policy),
            FireDecision::Fire { late: true }
        );
        // Over 2h late → drop.
        assert_eq!(
            decide(due, dt(2026, 7, 14, 21, 31), &policy),
            FireDecision::Drop
        );
    }

    #[test]
    fn late_firing_message_carries_honest_tag() {
        let r = plan_reminder();
        assert_eq!(
            r.message(true),
            "\u{23f0} (late) Theo PT check-in (if unanswered)"
        );
    }

    #[test]
    fn tick_fires_exactly_once_even_when_called_twice() {
        let policy = FirePolicy::default();
        let reminders = vec![plan_reminder()];
        let mut log = FiredLog::default();
        let now = dt(2026, 7, 14, 19, 30);

        let first = tick(&reminders, &mut log, now, &policy);
        assert_eq!(first.fired.len(), 1, "fires the first time");
        assert_eq!(log.len(), 1);

        // A later tick (say the scheduler runs again a minute on) must NOT re-fire.
        let second = tick(&reminders, &mut log, dt(2026, 7, 14, 19, 32), &policy);
        assert!(second.fired.is_empty(), "already fired — never twice");
    }

    #[test]
    fn restart_reload_does_not_refire() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = FiredLog::path(root);
        let policy = FirePolicy::default();
        let reminders = vec![plan_reminder()];
        let now = dt(2026, 7, 14, 19, 30);

        // First process: fire, persist BEFORE "sending".
        let mut log = FiredLog::load(&path);
        let res = tick(&reminders, &mut log, now, &policy);
        assert_eq!(res.fired.len(), 1);
        log.save(&path).unwrap();

        // Restart: a brand-new log loaded from disk must remember it fired.
        let mut reloaded = FiredLog::load(&path);
        assert_eq!(reloaded.len(), 1, "state survived the restart");
        let res2 = tick(&reminders, &mut reloaded, dt(2026, 7, 14, 19, 33), &policy);
        assert!(res2.fired.is_empty(), "restart must not re-fire");
    }

    #[test]
    fn missed_while_down_fires_late_on_restart_but_old_ones_drop() {
        let policy = FirePolicy::default();
        // Two reminders both due while the scheduler was down.
        let recent = {
            let mut r = plan_reminder();
            r.id = "recent".into();
            r.due = dt(2026, 7, 14, 19, 30);
            r
        };
        let stale = {
            let mut r = plan_reminder();
            r.id = "stale".into();
            r.due = dt(2026, 7, 14, 12, 0);
            r
        };
        let mut log = FiredLog::default();
        // Scheduler comes back at 20:30: recent is 1h late (fire late), stale is
        // 8.5h late (drop).
        let res = tick(&[recent, stale], &mut log, dt(2026, 7, 14, 20, 30), &policy);
        assert_eq!(res.fired.len(), 1);
        assert!(res.fired[0].late, "missed-recent fires with (late)");
        assert_eq!(res.fired[0].reminder.id, "recent");
        assert_eq!(res.dropped.len(), 1);
        assert_eq!(res.dropped[0].id, "stale");
        // Both are now consumed — a stale drop is also exactly-once (never fires).
        assert_eq!(log.outcome("stale"), Some(Outcome::Dropped));
        assert_eq!(log.outcome("recent"), Some(Outcome::Late));
    }

    #[test]
    fn adhoc_intent_weekday_and_to_body() {
        // Thursday morning default, body after "to".
        let now = dt(2026, 7, 12, 10, 0); // Sunday
        let intent = parse_reminder_intent("Otto remind me Thursday to defrost the trout", now)
            .expect("reminder intent");
        assert_eq!(intent.due.weekday(), Weekday::Thu);
        assert_eq!(intent.due.time(), nt(9, 0), "morning default");
        assert_eq!(intent.text, "Defrost the trout");
        assert_eq!(intent.confirmation, "Will do — Thursday morning \u{2713}");
    }

    #[test]
    fn adhoc_intent_explicit_clock() {
        let now = dt(2026, 7, 12, 10, 0);
        let intent = parse_reminder_intent("remind me tomorrow at 7pm to call the plumber", now)
            .expect("intent");
        assert_eq!(intent.due, dt(2026, 7, 13, 19, 0));
        assert_eq!(intent.text, "Call the plumber");
    }

    #[test]
    fn adhoc_intent_requires_remind_and_time() {
        let now = dt(2026, 7, 12, 10, 0);
        // No "remind": not an intent.
        assert!(parse_reminder_intent("what's for dinner Thursday?", now).is_none());
        // "remind" but no time signal: leave to the normal composer.
        assert!(parse_reminder_intent("remind me to call mum", now).is_none());
    }

    #[test]
    fn what_was_said_is_when_it_comes() {
        let now = dt(2026, 12, 16, 11, 40);
        for (said, due, text, promise) in [
            (
                "remind me in 20 minutes to check the oven",
                dt(2026, 12, 16, 12, 0),
                "Check the oven",
                "in 20 minutes",
            ),
            (
                "remind me to leave in half an hour",
                dt(2026, 12, 16, 12, 10),
                "Leave",
                "in half an hour",
            ),
            (
                "remind me in an hour to call mum",
                dt(2026, 12, 16, 12, 40),
                "Call mum",
                "in an hour",
            ),
            (
                "remind me in 3 days at 9am to call the vet",
                dt(2026, 12, 19, 9, 0),
                "Call the vet",
                "Saturday at 9am",
            ),
            (
                "remind me to call the vet in two weeks",
                dt(2026, 12, 30, 9, 0),
                "Call the vet",
                "Wednesday, December 30 morning",
            ),
            (
                "can you remind me to pay on Friday at 9:30?",
                dt(2026, 12, 18, 9, 30),
                "Pay",
                "Friday at 9:30am",
            ),
            (
                "remind me tonight to water the plants",
                dt(2026, 12, 16, 19, 0),
                "Water the plants",
                "this evening",
            ),
            (
                "remind me at 7 tonight to call mum",
                dt(2026, 12, 16, 19, 0),
                "Call mum",
                "today at 7pm",
            ),
            (
                "remind me at 7 to call mum",
                dt(2026, 12, 16, 19, 0),
                "Call mum",
                "today at 7pm",
            ),
            (
                "remind me at midnight to stop the dryer",
                dt(2026, 12, 17, 0, 0),
                "Stop the dryer",
                "tomorrow at 12am",
            ),
            (
                "remind me to stop the dryer on Friday at midnight",
                dt(2026, 12, 18, 0, 0),
                "Stop the dryer",
                "Friday at 12am",
            ),
            (
                "remind me tomorrow at 7 to leave",
                dt(2026, 12, 17, 7, 0),
                "Leave",
                "tomorrow at 7am",
            ),
            (
                "remind me tomorrow at 5 to call mum",
                dt(2026, 12, 17, 17, 0),
                "Call mum",
                "tomorrow at 5pm",
            ),
            (
                "remind me tomorrow morning at 5 to leave",
                dt(2026, 12, 17, 5, 0),
                "Leave",
                "tomorrow at 5am",
            ),
            (
                "remind me at 07:30 to leave",
                dt(2026, 12, 17, 7, 30),
                "Leave",
                "tomorrow at 07:30",
            ),
            (
                "remind me tomorrow at 9am to put the roast in an hour early",
                dt(2026, 12, 17, 9, 0),
                "Put the roast in an hour early",
                "tomorrow at 9am",
            ),
            (
                "remind me on Friday at 4pm to put the stew in the oven for 2 hours",
                dt(2026, 12, 18, 16, 0),
                "Put the stew in the oven for 2 hours",
                "Friday at 4pm",
            ),
            (
                "remind me in 20 minutes to buy milk for tonight",
                dt(2026, 12, 16, 12, 0),
                "Buy milk for tonight",
                "in 20 minutes",
            ),
            (
                "remind me on Friday to water every plant",
                dt(2026, 12, 18, 9, 0),
                "Water every plant",
                "Friday morning",
            ),
        ] {
            let intent = parse_reminder_intent(said, now).unwrap_or_else(|| panic!("{said}"));
            let got = (intent.due, intent.text.as_str(), intent.confirmation);
            assert_eq!(
                got,
                (due, text, format!("Will do — {promise} \u{2713}")),
                "{said}"
            );
        }
    }

    #[test]
    fn nobody_is_woken_by_a_guess() {
        for (hour, minute, said, day, at) in [
            (18, 0, "remind me at 5 to call mum", 17, 17),
            (23, 30, "remind me at 1 to stop the dryer", 17, 1),
            (2, 0, "remind me at 5 to stop the dryer", 16, 5),
            (11, 0, "remind me at 5 to call mum", 16, 17),
            (23, 30, "remind me tomorrow at 1 to call mum", 17, 13),
            (18, 0, "remind me at 7 to call mum", 16, 19),
            (20, 0, "remind me at 7 to leave", 17, 7),
            (14, 0, "remind me at 2 to call the bank", 17, 14),
        ] {
            let now = dt(2026, 12, 16, hour, minute);
            let intent = parse_reminder_intent(said, now).expect(said);
            assert_eq!(intent.due, dt(2026, 12, day, at, 0), "{said:?} at {now}");
            let half = if at < 12 { "am" } else { "pm" };
            assert!(intent.confirmation.contains(half), "{intent:?}");
        }
    }

    #[test]
    fn it_says_what_was_said() {
        for (said, text) in [
            (
                "remind me tomorrow morning not to eat before the blood test",
                "Not to eat before the blood test",
            ),
            (
                "remind me tonight never to lend him the car",
                "Never to lend him the car",
            ),
            (
                "remind me on Friday to tell Theo not to park there",
                "Tell Theo not to park there",
            ),
            ("reminder: dentist on Friday at 10am", "Dentist"),
            (
                "Reminder: pick up the dry cleaning tomorrow",
                "Pick up the dry cleaning",
            ),
            ("remind erica about the vet tomorrow", "Erica about the vet"),
            ("set a reminder for Friday: call Theo", "Call Theo"),
            (
                "remind me tomorrow to ask what it is for",
                "Ask what it is for",
            ),
        ] {
            let intent = parse_reminder_intent(said, dt(2026, 7, 12, 10, 0)).expect(said);
            assert_eq!(intent.text, text, "{said}");
        }
    }

    #[test]
    fn a_reminder_of_nothing_is_not_set() {
        for said in [
            "remind me on Friday",
            "remind me in 20 minutes",
            "set a reminder for tomorrow",
            "can you set me a reminder for 5pm?",
        ] {
            let intent = parse_reminder_intent(said, dt(2026, 7, 12, 10, 0));
            assert_eq!(intent, None, "{said}: a helper asks of what");
        }
    }

    #[test]
    fn what_one_reminder_cannot_do_is_not_promised() {
        for said in [
            "remind me every Monday to take the bins out",
            "remind me each morning at 8 to take my pills",
            "remind me daily at 8am to take my pills",
            "remind me in an hour and a half to leave",
            "remind me in a few days at 9am to buy flowers",
            "remind me today at 9am to call mum",
            "remind me today to call mum",
        ] {
            let intent = parse_reminder_intent(said, dt(2026, 12, 16, 11, 40));
            assert!(intent.is_none(), "{said}: {intent:?}");
        }
    }

    #[test]
    fn whom_a_reminder_is_for() {
        for (said, names) in [
            ("remind me to call Theo on Friday", "Clara"),
            ("Set a reminder for Friday: call Theo", "Clara"),
            ("Otto, remind Theo to bring the wine on Friday", "Theo"),
            ("set a reminder for Anna Maria on Friday", "Anna Maria"),
            ("remind Theo and me on Friday to pack", "Theo+Clara"),
            ("remind us on Friday to pack", ""),
            ("Remind everyone on Friday to pack", ""),
            ("remind the kids on Friday to pack", "a helper"),
            ("remind Theo's mum on Friday to pack", "a helper"),
            ("remind Theodora on Friday to pack", "a helper"),
        ] {
            let whom = for_whom(said, "Clara", &["Theo", "Clara", "Anna Maria"]);
            let whom = whom.map_or("a helper".to_string(), |whom| whom.join("+"));
            assert_eq!(whom, names, "{said}");
        }
    }

    // ---- date-reminder-fail: the DM path fails closed on three shapes -----

    #[test]
    fn remind_me_what_is_a_read_and_files_nothing() {
        // (a) The live-cert phrase. It asks the family memory; it must not file
        // a reminder titled "was in risotto".
        let now = dt(2026, 7, 12, 10, 0);
        assert!(parse_reminder_intent("Remind me what was in Monday's risotto", now).is_none());
        for msg in [
            "remind me how the oven timer works",
            "remind me when the dentist is on Friday",
            "remind me again what Tuesday's dinner was",
            "otto remind me who is picking up the kids monday",
        ] {
            assert!(
                parse_reminder_intent(msg, now).is_none(),
                "{msg:?} is a read — it must never be filed"
            );
        }
        // A genuine request still registers.
        assert!(parse_reminder_intent("remind me Thursday to defrost the trout", now).is_some());
    }

    #[test]
    fn bare_weekday_resolves_forward_never_into_the_past() {
        // (b) On Monday 2026-07-20 at 08:00, "Monday at 6pm" is TODAY at 18:00 —
        // still ahead. The same ask at 20:00 rolls a full week, never to this
        // morning and never to the week's elapsed Monday.
        let morning = dt(2026, 7, 20, 8, 0);
        let ahead = parse_reminder_intent("remind me Monday at 6pm to move the car", morning)
            .expect("intent");
        assert_eq!(ahead.due, dt(2026, 7, 20, 18, 0));

        let evening = dt(2026, 7, 20, 20, 0);
        let rolled = parse_reminder_intent("remind me Monday at 6pm to move the car", evening)
            .expect("intent");
        assert_eq!(rolled.due, dt(2026, 7, 27, 18, 0));
        assert!(rolled.due > evening, "a reminder is never due in the past");

        // Every weekday, from every day of the week, resolves ahead of now.
        for offset in 0..7 {
            let now = dt(2026, 7, 20, 12, 0) + Duration::days(offset);
            for day in ["monday", "wednesday", "friday", "sunday"] {
                let intent =
                    parse_reminder_intent(&format!("remind me {day} to call the vet"), now)
                        .expect("intent");
                assert!(
                    intent.due.date() >= now.date(),
                    "{day} from {now} resolved backwards to {}",
                    intent.due
                );
            }
        }
    }

    // ---- next-weekday-strict: three phrasings, three DIFFERENT dates ---------

    #[test]
    fn next_weekday_is_strictly_after_today_and_a_bare_one_is_not() {
        // The live-cert C052 probe, at its exact pin: Monday 2026-07-27 at 03:20,
        // with 09:00 still five hours ahead. All three phrasings registered for
        // TODAY; only the last one should have.
        let now = dt(2026, 7, 27, 3, 20);
        assert_eq!(now.weekday(), Weekday::Mon);

        let civil = parse_reminder_intent(
            "Remind me to call the dentist on Monday, August 3, 2026 at 9:00 a.m.",
            now,
        )
        .expect("intent");
        assert_eq!(
            civil.due,
            dt(2026, 8, 3, 9, 0),
            "an explicit date is the date"
        );
        assert_eq!(civil.text, "Call the dentist");

        let next = parse_reminder_intent(
            "Remind me to call the dentist next Monday at 9:00 a.m.",
            now,
        )
        .expect("intent");
        assert_eq!(
            next.due,
            dt(2026, 8, 3, 9, 0),
            "'next Monday' is never today"
        );

        // The distinction: a BARE weekday keeps today-if-the-time-is-ahead.
        let bare = parse_reminder_intent("Remind me to call the dentist Monday at 9:00 a.m.", now)
            .expect("intent");
        assert_eq!(
            bare.due,
            dt(2026, 7, 27, 9, 0),
            "a bare weekday still means today"
        );
        assert!(
            bare.due < next.due,
            "bare and 'next' must not resolve to the same day"
        );
    }

    #[test]
    fn next_weekday_never_lands_on_today_from_any_day_of_the_week() {
        for offset in 0..7 {
            let now = dt(2026, 7, 20, 12, 0) + Duration::days(offset);
            for (word, wd) in [
                ("monday", Weekday::Mon),
                ("wednesday", Weekday::Wed),
                ("friday", Weekday::Fri),
                ("sunday", Weekday::Sun),
            ] {
                let intent = parse_reminder_intent(
                    &format!("remind me next {word} at 9am to call the vet"),
                    now,
                )
                .expect("intent");
                assert_eq!(intent.due.weekday(), wd);
                assert!(
                    intent.due.date() > now.date(),
                    "next {word} from {now} must be strictly later, got {}",
                    intent.due
                );
                assert!(
                    (intent.due.date() - now.date()).num_days() <= 7,
                    "next {word} from {now} skipped an occurrence: {}",
                    intent.due
                );
            }
        }
    }

    #[test]
    fn explicit_civil_dates_parse_in_the_shapes_families_type() {
        let now = dt(2026, 7, 27, 3, 20);
        for (msg, want) in [
            ("remind me on august 3 at 9am to call", dt(2026, 8, 3, 9, 0)),
            (
                "remind me on August 3, 2026 at 9am to call",
                dt(2026, 8, 3, 9, 0),
            ),
            ("remind me aug 3rd at 9am to call", dt(2026, 8, 3, 9, 0)),
            (
                "remind me on 3 August 2026 at 9am to call",
                dt(2026, 8, 3, 9, 0),
            ),
            (
                "remind me on 2026-08-03 at 9am to call",
                dt(2026, 8, 3, 9, 0),
            ),
            ("remind me on 8/3/2026 at 9am to call", dt(2026, 8, 3, 9, 0)),
            ("remind me on 8/3 at 9am to call", dt(2026, 8, 3, 9, 0)),
            // A month/day already past this year rolls to next year, not backwards.
            (
                "remind me on january 4 at 9am to call",
                dt(2027, 1, 4, 9, 0),
            ),
        ] {
            let intent =
                parse_reminder_intent(msg, now).unwrap_or_else(|| panic!("no intent: {msg}"));
            assert_eq!(intent.due, want, "{msg}");
        }
    }

    #[test]
    fn a_quantity_is_not_a_date_and_a_modal_is_not_a_month() {
        let now = dt(2026, 7, 27, 3, 20);
        // "1/2 cup" is a fraction, not 2 January. It has no other day word, so the
        // ask resolves to today's default slot — never to a spurious date.
        let intent =
            parse_reminder_intent("remind me at 9am to buy 1/2 cup of cream", now).expect("intent");
        assert_eq!(intent.due, dt(2026, 7, 27, 9, 0));
        // A bare month word with no adjacent day number is prose, not a date.
        let intent = parse_reminder_intent("remind me at 9am to ask whether we may go", now)
            .expect("intent");
        assert_eq!(intent.due, dt(2026, 7, 27, 9, 0));
    }

    #[test]
    fn a_detached_meridiem_is_read_as_pm_not_am() {
        // "9:00 p.m." split into two tokens and only "9:00" parsed — the reminder
        // was filed twelve hours early.
        let now = dt(2026, 7, 27, 3, 20);
        let intent = parse_reminder_intent("remind me next monday at 9:00 p.m. to call", now)
            .expect("intent");
        assert_eq!(intent.due, dt(2026, 8, 3, 21, 0));
        let am = parse_reminder_intent("remind me next monday at 9:00 a.m. to call", now)
            .expect("intent");
        assert_eq!(am.due, dt(2026, 8, 3, 9, 0));
    }

    #[test]
    fn an_unhonourable_typed_date_asks_instead_of_guessing() {
        let now = dt(2026, 7, 27, 3, 20);
        // A date already gone cannot be scheduled — and must not silently roll a
        // year forward either, which is what "file it anyway" would amount to.
        assert!(
            parse_reminder_intent("remind me on July 4, 2026 at 9am to call", now).is_none(),
            "an elapsed typed date must not be filed"
        );
        // The weekday word and the date disagree: August 3 2026 is a MONDAY.
        assert!(
            parse_reminder_intent("remind me on Tuesday, August 3, 2026 at 9am to call", now)
                .is_none(),
            "a weekday/date disagreement must be asked about, not resolved"
        );
        // The agreeing form still files.
        assert!(
            parse_reminder_intent("remind me on Monday, August 3, 2026 at 9am to call", now)
                .is_some()
        );
    }

    // -----------------------------------------------------------------------
    // The exact-tree audit's negative controls (task weekday-b-audit). Each of
    // these was reproduced against the INSTALLED binary at 2026-07-27T03:20 and
    // came back registered; they are pinned here so they cannot come back.
    // -----------------------------------------------------------------------

    #[test]
    fn a_typed_date_whose_clock_has_already_gone_is_asked_about() {
        // 03:20 on Monday 27 July. "…on Monday, July 27, 2026 at 2:00 a.m." names
        // an instant eighty minutes GONE. The date check alone (`date < today`)
        // let it through and the row was filed in the past.
        let now = dt(2026, 7, 27, 3, 20);
        assert!(
            parse_reminder_intent(
                "remind me to call the dentist on Monday, July 27, 2026 at 2:00 a.m.",
                now
            )
            .is_none(),
            "an elapsed same-day civil instant must not be filed"
        );
        // A typed date with no clock defaults to 09:00 — still ahead at 03:20, so
        // this one files. The refusal is about the INSTANT, not the date.
        let ahead = parse_reminder_intent(
            "remind me to call the dentist on Monday, July 27, 2026",
            now,
        )
        .expect("09:00 today is still ahead at 03:20");
        assert_eq!(ahead.due, dt(2026, 7, 27, 9, 0));
        // …and the same ask, once 09:00 has passed, is refused rather than rolled:
        // silently adding a day or a week to a date the family typed is a guess.
        assert!(
            parse_reminder_intent(
                "remind me to call the dentist on Monday, July 27, 2026",
                dt(2026, 7, 27, 10, 0)
            )
            .is_none(),
            "a typed date whose default slot has passed must be asked about"
        );
    }

    #[test]
    fn an_impossible_typed_date_never_falls_through_to_the_weekday() {
        // February 30 exists in no year. `find_civil_date` returned None for it,
        // which reads identically to "no date here", so the parser resolved the
        // adjacent "Monday" and filed the ask for a day nobody named.
        let now = dt(2026, 7, 27, 3, 20);
        for msg in [
            "remind me to call the vet on Monday, February 30, 2027 at 9:00 a.m.",
            "remind me to call the vet on 2027-02-30 at 9:00 a.m.",
            "remind me to call the vet on 2/30/2027 at 9:00 a.m.",
            "remind me to call the vet on Monday, April 31, 2027 at 9:00 a.m.",
        ] {
            assert!(
                parse_reminder_intent(msg, now).is_none(),
                "{msg:?} named an impossible date and was filed anyway"
            );
        }
        // CONTROL: a leap day is a real date. Typed in 2026 it means 2028, and it
        // must NOT be swept up as impossible.
        let leap = parse_reminder_intent("remind me on February 29 at 9am to call", now)
            .expect("29 February is a real day in 2028");
        assert_eq!(leap.due, dt(2028, 2, 29, 9, 0));
        // CONTROL: absent date syntax still falls through to the weekday rules.
        let bare = parse_reminder_intent("remind me Monday at 9am to call", now).expect("intent");
        assert_eq!(bare.due, dt(2026, 7, 27, 9, 0));
    }

    #[test]
    fn a_dayless_elapsed_clock_rolls_to_tomorrow() {
        // The DM control the fast lane had to be brought level with: no day word,
        // a clock that has passed → the NEXT 2 a.m., never the one just gone.
        let now = dt(2026, 7, 27, 3, 20);
        let intent = parse_reminder_intent("remind me to call the dentist at 2:00 a.m.", now)
            .expect("intent");
        assert_eq!(intent.due, dt(2026, 7, 28, 2, 0));
        // A dayless clock still AHEAD stays today.
        let today = parse_reminder_intent("remind me to call the dentist at 9:00 a.m.", now)
            .expect("intent");
        assert_eq!(today.due, dt(2026, 7, 27, 9, 0));
    }

    #[test]
    fn a_negated_or_unrelated_mention_never_creates_a_reminder() {
        let now = dt(2026, 7, 27, 3, 20);
        for msg in [
            // The cancellation vocabulary carried "don't remind" but not the
            // spelled-out form, so this filed the very reminder it refused.
            "Do not remind me to call the dentist next Monday at 9:00 a.m.",
            "Don't remind me to call the dentist next Monday at 9:00 a.m.",
            "Please do not set a reminder for next Monday at 9:00 a.m.",
            "No need to remind me next Monday at 9:00 a.m.",
            // Prose that merely MENTIONS the noun. The substring trigger filed a
            // row titled "Er request." out of a sentence declining a reminder.
            "Next Monday at 9:00 a.m. is unrelated; this isn't a reminder request.",
            "The reminder engine was noisy on Monday at 9:00 a.m.",
            "That reminder fired twice on Monday at 9:00 a.m.",
        ] {
            assert!(
                parse_reminder_intent(msg, now).is_none(),
                "{msg:?} is not a reminder request and must not be filed"
            );
        }
        // CONTROL: the affirmative form still files, on the right day.
        let ok = parse_reminder_intent(
            "Remind me to call the dentist next Monday at 9:00 a.m.",
            now,
        )
        .expect("intent");
        assert_eq!(ok.due, dt(2026, 8, 3, 9, 0));
        // CONTROL: naming the person is still a request — the grammar gate must
        // not narrow the ask to "remind me".
        let named = parse_reminder_intent(
            "Otto, please remind Theo next Monday at 9:00 a.m. to call the dentist",
            now,
        )
        .expect("naming who to remind is still a reminder request");
        assert_eq!(named.due, dt(2026, 8, 3, 9, 0));
        // CONTROL: an explicit cancellation is still recognised AS a cancellation.
        let cancel = parse_reminder_cancel("Do not remind me about the dentist", now.date())
            .expect("cancel");
        assert_eq!(cancel.target, "dentist");
    }

    #[test]
    fn a_bare_weekday_whose_clock_has_passed_rolls_a_week() {
        // The audit's second control: same Monday, but now PAST 09:00.
        let now = dt(2026, 7, 27, 9, 30);
        let intent = parse_reminder_intent("remind me Monday at 9am to call the dentist", now)
            .expect("intent");
        assert_eq!(intent.due, dt(2026, 8, 3, 9, 0));
    }

    #[test]
    fn a_date_more_than_a_week_out_is_named_in_the_confirmation() {
        // "Will do — Monday at 9:00 ✓" for a date eight days away reads as the
        // Monday three days from now. Name it.
        let now = dt(2026, 7, 27, 3, 20);
        let intent = parse_reminder_intent("remind me next monday at 9am to call the dentist", now)
            .expect("intent");
        assert_eq!(
            intent.confirmation,
            "Will do — Monday, August 3 at 9am \u{2713}"
        );
        // Inside the week, the short form is unchanged.
        let near = parse_reminder_intent(
            "Otto remind me Thursday to defrost the trout",
            dt(2026, 7, 12, 10, 0),
        )
        .expect("intent");
        assert_eq!(near.confirmation, "Will do — Thursday morning \u{2713}");
    }

    #[test]
    fn an_elapsed_day_is_never_scheduled() {
        let now = dt(2026, 7, 22, 10, 0);
        for msg in [
            "remind me last Monday to take the bins out",
            "remind me yesterday to call the plumber",
        ] {
            assert!(
                parse_reminder_intent(msg, now).is_none(),
                "{msg:?} must not schedule anything"
            );
        }
    }

    #[test]
    fn cancel_phrases_never_create_a_second_reminder() {
        // (c) The cancel shapes, none of which may register anything.
        let now = dt(2026, 7, 12, 10, 0);
        for msg in [
            "cancel the reminder about the dentist",
            "delete the reminder to defrost the trout on Thursday",
            "remove my Friday reminder",
            "stop reminding me about the bins tomorrow",
        ] {
            assert!(
                parse_reminder_intent(msg, now).is_none(),
                "{msg:?} created a reminder instead of cancelling one"
            );
            assert!(
                parse_reminder_cancel(msg, now.date()).is_some(),
                "{msg:?} should parse as a cancellation"
            );
        }
        // Too vague to act on → no request at all, so the caller asks.
        assert!(parse_reminder_cancel("cancel my reminders", now.date()).is_none());
        // Not about reminders at all.
        assert!(parse_reminder_cancel("cancel Thursday's dinner", now.date()).is_none());
    }

    #[test]
    fn who_says_not_to_cancel_it_or_asks_about_that_keeps_it() {
        let now = dt(2026, 7, 30, 17, 30);
        for msg in [
            "don't cancel the reminder about the dentist tomorrow",
            "please don't delete my Friday reminder",
            "you didn't cancel the reminder about the dentist tomorrow",
            "why did you cancel tomorrow's reminder about the bins?",
            "can I still cancel tomorrow's reminder about the bins?",
        ] {
            assert_eq!(parse_reminder_cancel(msg, now.date()), None, "{msg:?}");
            assert_eq!(parse_reminder_intent(msg, now), None, "{msg:?}");
        }
        for msg in [
            "could you please cancel the reminder about the dentist",
            "I don't need it any more, cancel the reminder about the dentist",
        ] {
            let wish = parse_reminder_cancel(msg, now.date()).expect(msg);
            assert_eq!(wish.target, "dentist", "{msg:?}");
        }
    }

    #[test]
    fn to_forget_neither_cancels_a_reminder_nor_sets_one() {
        let now = dt(2026, 7, 12, 10, 0);
        for msg in [
            "don't forget to remind me about the dentist on Thursday",
            "forget the reminder about the dentist Thursday morning",
        ] {
            assert_eq!(parse_reminder_cancel(msg, now.date()), None, "{msg:?}");
            assert_eq!(parse_reminder_intent(msg, now), None, "{msg:?}");
        }
        for (msg, text) in [
            (
                "remind me on Thursday at 9 to call the dentist so I don't forget",
                "Call the dentist so I don't forget",
            ),
            (
                "remind me at 9pm to take my pills, I always forget to",
                "Take my pills, I always forget to",
            ),
            (
                "remind me at 8pm so I don't forget the bins",
                "So I don't forget the bins",
            ),
            (
                "remind me tonight not to forget my keys",
                "Not to forget my keys",
            ),
        ] {
            assert_eq!(parse_reminder_cancel(msg, now.date()), None, "{msg:?}");
            let intent = parse_reminder_intent(msg, now).expect(msg);
            assert_eq!(intent.text, text, "{msg:?}");
        }
    }

    #[test]
    fn a_day_in_it_says_which_one_and_a_time_is_no_part_of_its_name() {
        let now = dt(2026, 7, 30, 17, 30); // a Thursday
        for (msg, target, day) in [
            ("cancel tomorrow's reminder", "", Some(Weekday::Fri)),
            ("cancel my reminder for tomorrow", "", Some(Weekday::Fri)),
            (
                "cancel tonight's reminder about the bins",
                "bins",
                Some(Weekday::Thu),
            ),
            ("delete Monday's reminder", "", Some(Weekday::Mon)),
            ("cancel this Friday's reminder", "", Some(Weekday::Fri)),
            (
                "cancel the reminder to call the vet at 9am",
                "call vet",
                None,
            ),
            (
                "do not remind me to call the vet next Monday at 9:00 a.m.",
                "call vet",
                Some(Weekday::Mon),
            ),
        ] {
            let request = parse_reminder_cancel(msg, now.date()).expect(msg);
            assert_eq!((request.target.as_str(), request.day), (target, day));
        }
    }

    #[test]
    fn tomorrow_is_not_the_same_day_next_week() {
        let now = dt(2026, 7, 30, 17, 30); // a Thursday
        let mut store = AdHocStore::default();
        for (text, due) in [
            ("Call the vet", dt(2026, 8, 7, 9, 0)),
            ("Pay the rent", dt(2026, 8, 3, 9, 0)),
        ] {
            let (text, confirmation) = (text.to_string(), String::new());
            let intent = AdHocIntent {
                due,
                text,
                confirmation,
            };
            store.add(intent_to_reminder(&intent, "Theo", "otto"));
        }
        for (said, gone) in [
            ("cancel tomorrow's reminder", None),
            ("cancel tonight's reminder about the vet", None),
            ("cancel Monday's reminder", Some("Pay the rent")),
            ("cancel my Friday reminder", Some("Call the vet")),
        ] {
            let wish = parse_reminder_cancel(said, now.date()).expect(said);
            let found = store.cancel(&wish, now).expect("no more than one");
            assert_eq!(found.map(|r| r.text).as_deref(), gone, "{said}");
        }
    }

    #[test]
    fn to_cancel_something_can_be_what_the_reminder_is_about() {
        let now = dt(2026, 7, 30, 17, 30);
        for (msg, text) in [
            (
                "remind me tomorrow at 9 to cancel the gym",
                "Cancel the gym",
            ),
            ("remind me to clear up tomorrow", "Clear up"),
        ] {
            assert_eq!(parse_reminder_cancel(msg, now.date()), None, "{msg:?}");
            let intent = parse_reminder_intent(msg, now).expect(msg);
            assert_eq!(intent.text, text, "{msg:?}");
        }
        for msg in [
            "my reminder for tomorrow at 9, please delete it",
            "the reminder about the bins tomorrow, cancel it",
            "you don't have to remind me tomorrow at 9, cancel that one",
            "I want to cancel the reminder about the bins tomorrow",
        ] {
            assert_eq!(parse_reminder_intent(msg, now), None, "{msg:?}");
        }
    }

    #[test]
    fn cancel_drops_the_one_matching_pending_reminder() {
        let now = dt(2026, 7, 12, 10, 0);
        let mut store = AdHocStore::default();
        for (text, due) in [
            ("Book the dentist", dt(2026, 7, 16, 9, 0)),
            ("Defrost the trout", dt(2026, 7, 17, 17, 0)),
            ("Pay the deposit", dt(2026, 7, 10, 9, 0)), // already elapsed
        ] {
            store.add(Reminder {
                id: format!("adhoc:{}", text),
                due,
                recipient: "Theo".into(),
                bot: "otto".into(),
                text: text.into(),
                source: ReminderSource::AdHoc,
            });
        }

        let req =
            parse_reminder_cancel("cancel the reminder about the dentist", now.date()).unwrap();
        let gone = store
            .cancel(&req, now)
            .expect("unambiguous")
            .expect("a hit");
        assert_eq!(gone.text, "Book the dentist");
        assert_eq!(store.reminders.len(), 2);

        // An elapsed reminder has nothing left to cancel.
        let elapsed =
            parse_reminder_cancel("cancel the reminder about the deposit", now.date()).unwrap();
        assert_eq!(store.cancel(&elapsed, now), Ok(None));

        // A day-only cancel picks the reminder on that day.
        let friday = parse_reminder_cancel("delete my Friday reminder", now.date()).unwrap();
        assert_eq!(
            store
                .cancel(&friday, now)
                .expect("unambiguous")
                .expect("a hit")
                .text,
            "Defrost the trout"
        );
    }

    /// What a phone wrote is on file with its own apostrophe, and so may be a name in the household.
    #[test]
    fn another_apostrophe_is_no_other_word() {
        let now = dt(2026, 7, 12, 10, 0);
        let intent = parse_reminder_intent("remind me on Thursday to get Mom\u{2019}s pills", now);
        let mut store = AdHocStore::default();
        store.add(intent_to_reminder(&intent.unwrap(), "Theo", "otto"));
        let req =
            parse_reminder_cancel("cancel the reminder about mom's pills", now.date()).unwrap();
        let gone = store.cancel(&req, now).unwrap().expect("a hit");
        assert_eq!(gone.text, "Get Mom\u{2019}s pills");

        let whom = for_whom(
            "remind D'Arcy on Friday to pack",
            "Clara",
            &["D\u{2019}Arcy"],
        );
        assert_eq!(whom, Some(vec!["D\u{2019}Arcy".to_string()]));
    }

    #[test]
    fn an_ambiguous_cancel_removes_nothing() {
        let now = dt(2026, 7, 12, 10, 0);
        let mut store = AdHocStore::default();
        for (id, text) in [
            ("a", "Call the dentist about Ada"),
            ("b", "Call the dentist back"),
        ] {
            store.add(Reminder {
                id: id.into(),
                due: dt(2026, 7, 16, 9, 0),
                recipient: "Theo".into(),
                bot: "otto".into(),
                text: text.into(),
                source: ReminderSource::AdHoc,
            });
        }
        let req =
            parse_reminder_cancel("cancel the reminder about the dentist", now.date()).unwrap();
        assert_eq!(store.cancel(&req, now), Err(2));
        assert_eq!(
            store.reminders.len(),
            2,
            "nothing may be dropped on a guess"
        );
    }

    #[test]
    fn adhoc_intent_becomes_stored_reminder() {
        let now = dt(2026, 7, 12, 10, 0);
        let intent =
            parse_reminder_intent("remind me tomorrow morning to water the plants", now).unwrap();
        let r = intent_to_reminder(&intent, "Theo", "otto");
        assert_eq!(r.recipient, "Theo");
        assert_eq!(r.bot, "otto");
        assert_eq!(r.source, ReminderSource::AdHoc);
        assert!(r.id.starts_with("adhoc:"));
        assert_eq!(r.due, dt(2026, 7, 13, 9, 0));
    }

    #[test]
    fn adhoc_store_dedupes_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = AdHocStore::path(dir.path());
        let now = dt(2026, 7, 12, 10, 0);
        let intent =
            parse_reminder_intent("remind me tomorrow morning to water the plants", now).unwrap();
        let r = intent_to_reminder(&intent, "Theo", "otto");

        let mut store = AdHocStore::load(&path);
        assert!(store.add(r.clone()));
        assert!(!store.add(r.clone()), "same id → no duplicate");
        store.save(&path).unwrap();

        let reloaded = AdHocStore::load(&path);
        assert_eq!(reloaded.reminders.len(), 1);
        assert_eq!(reloaded.reminders[0].text, "Water the plants");
    }

    #[test]
    fn multiword_source_resolves_unique_stable_owner() {
        let owners = owners_from_toml(
            r#"
[[agent]]
id = "coordination-anchor-7"
name = "Harbor Keeper"
domains = ["coordination", "calendar"]

[[agent]]
id = "meal-anchor-4"
name = "Pantry Lantern"
domains = ["meals"]
"#,
        );
        let plan = PlanDoc::parse(
            "2026-W31",
            r#"
**Week of Monday 2026-07-27 → Sunday 2026-08-02**

## 1. Dinners (Mon 07-27 → Sun 08-02)
| Day | Slot | Dish | Prep |
|---|---|---|---|
| Mon 07-27 | Vegetarian | Summer pasta | ~20 min |

## 3. Calendar
| Day | Time | Event | Source |
|---|---|---|---|
| Tue 07-28 | 19:30 | ⏰ Reminder: Theo PT check-in | Harbor Keeper (§4) |
"#,
        );
        assert_eq!(
            plan.meals.len(),
            1,
            "the fixture must exercise the production `## 1. Dinners (…)` shape",
        );
        let reminders = reminders_from_plan(&plan, &members(), &owners);
        let reminder = reminders
            .first()
            .expect("live-shaped reminder row resolves");
        assert_eq!(
            reminder.bot, "coordination-anchor-7",
            "the complete authored display name must resolve to its stable id",
        );
    }

    #[test]
    fn ambiguous_or_unknown_nonempty_source_fails_closed() {
        let owners = owners_from_toml(
            r#"
[[agent]]
id = "coordination-anchor-a"
name = "Shared Lantern"
domains = ["coordination"]

[[agent]]
id = "coordination-anchor-b"
name = "Shared Lantern"
domains = ["calendar"]
"#,
        );
        assert_eq!(resolve_plan_source("Shared Lantern", &owners), None);
        assert_eq!(resolve_plan_source("Unknown Lantern", &owners), None);
        assert_eq!(resolve_plan_source("", &owners), Some(String::new()));
    }
}
